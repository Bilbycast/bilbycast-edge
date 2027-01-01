# BilbyCast Edge Configuration Guide

Complete reference for the bilbycast-edge JSON configuration file. This guide covers every field, validation rule, and common configuration patterns.

---

## Table of Contents

- [Configuration File Basics](#configuration-file-basics)
- [Full Annotated Example](#full-annotated-example)
- [Top-Level Structure (AppConfig)](#top-level-structure-appconfig)
- [Server Configuration](#server-configuration)
- [TLS Configuration](#tls-configuration)
- [Auth Configuration](#auth-configuration)
- [Monitor Configuration](#monitor-configuration)
- [NMOS Registration Configuration](#nmos-registration-configuration)
- [Manager Configuration](#manager-configuration)
- [Resource Limits](#resource-limits)
- [Structured JSON Logging](#structured-json-logging-logging)
- [Node Tuning](#node-tuning)
- [Tunnel Configuration](#tunnel-configuration)
- [Flow Configuration](#flow-configuration)
- [Per-NIC Interface Binding](#per-nic-interface-binding)
- [Input Types](#input-types)
  - [RTP Input](#rtp-input)
  - [UDP Input](#udp-input)
  - [Source-Specific Multicast (SSM) vs Any-Source Multicast (ASM)](#source-specific-multicast-ssm-vs-any-source-multicast-asm)
  - [RIST Input](#rist-input)
  - [SRT Input](#srt-input)
  - [RTMP Input](#rtmp-input)
  - [RTSP Input](#rtsp-input)
  - [WebRTC/WHIP Input](#webrtcwhip-input)
  - [WHEP Input](#whep-input)
  - [Media Player Input](#media-player-input)
  - [TestPattern Input](#testpattern-input)
  - [Bonded Input](#bonded-input)
  - [Mosaic Input (multiviewer wall)](#mosaic-input-multiviewer-wall-multiviewer-feature)
  - [SDI Input (Blackmagic DeckLink)](#sdi-input-blackmagic-decklink)
  - [MXL Inputs](#mxl-inputs-mxl_video--mxl_audio--mxl_anc)
- [Output Types](#output-types)
  - [RTP Output](#rtp-output)
  - [UDP Output](#udp-output)
  - [RIST Output](#rist-output)
  - [SRT Output](#srt-output)
  - [RTMP Output](#rtmp-output)
  - [HLS Output](#hls-output)
  - [CMAF / CMAF-LL Output](#cmaf--cmaf-ll-output)
  - [WebRTC Output](#webrtc-output)
  - [The `audio_encode` block](#the-audio_encode-block-phase-b)
  - [Display Output (HDMI / DisplayPort + ALSA)](#display-output-hdmi--displayport--alsa)
  - [Bonded Output](#bonded-output)
  - [SDI Output (Blackmagic DeckLink playout)](#sdi-output-blackmagic-decklink-playout)
  - [MXL Outputs](#mxl-outputs-mxl_video--mxl_audio--mxl_anc)
- [**SMPTE ST 2110** audio + ANC](#smpte-st-2110) — see the dedicated section
  near the end of this guide and the deep-dive in
  [`audio-gateway.md`](audio-gateway.md). Covers ST 2110-30/-31 audio,
  ST 2110-40 ANC, the per-output `transcode` block (sample rate / bit
  depth / channel routing), the `rtp_audio` no-PTP variant, and SMPTE
  302M LPCM-in-MPEG-TS over SRT / UDP / RTP-MP2T (`transport_mode:
  "audio_302m"`).
- **Transcoding (`audio_encode` + `video_encode`)** — see
  [`transcoding.md`](transcoding.md) for the per-output support matrix,
  the licence-gated `video-encoder-*` Cargo features (x264, x265,
  NVENC), Linux build instructions, and the running list of Phase 4
  deferred items. Note `video_encode.scan` (`auto` | `progressive` |
  `interlaced`, unset = `auto`): on a TS output's re-encode, `auto`
  field-codes an interlaced source in its own field order when the output
  is unscaled and the backend can (libx264 codes MBAFF; h264_nvenc /
  h264_qsv code field pictures, where the GPU supports field encoding —
  many Intel GPUs do not, and `auto` then stays progressive) — set
  `progressive` for the frame-coded output every earlier release
  produced. An input's
  `video_encode` (the ingress transcoder) keeps `auto` progressive, since
  its output also feeds browser-facing passthrough outputs; set
  `interlaced` there to field-code. Capability `video-encode-scan`; see
  [`transcoding.md` — Scan](transcoding.md#scan-interlaced-sources). A
  re-encode also signals the source's sample aspect ratio now (only one
  the source signals — an SDI / ST 2110 capture carries none, and none is
  invented), keeping the display aspect ratio when scaling, and follows a
  change mid-stream on libx264.
- **Multi-path bonding (`bonded` input / output type)** — see
  [`bonding.md`](bonding.md) for the full config schema (paths, scheduler,
  per-transport options for UDP / QUIC / RIST), worked edge-to-edge
  examples, stats / Prometheus reference, and tuning guidance. This is
  the Peplink-class aggregation path for N heterogeneous links; protocol-
  native bonding (SRT socket groups, RIST 2022-7) remains the right
  choice for homogeneous two-leg setups.
- **Multiviewer mosaic (`mosaic` input type)** — see
  [`multiviewer.md`](multiviewer.md) for the canvas/tile model, tile
  liveness badges, telemetry counters and `mosaic_*` events. Behind the
  off-by-default `multiviewer` Cargo feature, which also **requires** a
  `video-encoder-*` feature at runtime; all three published release
  artefacts carry both. Config schema:
  [Mosaic Input](#mosaic-input-multiviewer-wall-multiviewer-feature).
- [Flow Assembly (PID bus)](#flow-assembly-pid-bus--spts--mpts-from-n-inputs)
- [MPTS → SPTS filtering](#mpts--spts-filtering)
- [TS output PID remapping (`pid_map`)](#ts-output-pid-remapping-pid_map)
- [Per-program PID pinning (`pid_overrides`)](#per-program-pid-pinning-pid_overrides)
- [SMPTE 2022-1 FEC Configuration](#smpte-2022-1-fec-configuration)
- [SMPTE 2022-7 SRT Redundancy](#smpte-2022-7-srt-redundancy)
- [Native libsrt SRT Bonding (Socket Groups)](#native-libsrt-srt-bonding-socket-groups)
- [SRT Connection Modes](#srt-connection-modes)
- [CLI Argument Overrides](#cli-argument-overrides)
- [Config Persistence Behavior](#config-persistence-behavior)
- [Common Configuration Scenarios](#common-configuration-scenarios)
- [SMPTE ST 2110](#smpte-st-2110)
- [Content Analysis (in-depth)](#content-analysis-in-depth)
- [Replay (recording + playback)](#replay-recording--playback)
- [Capacity & resource budget](#capacity--resource-budget)

---

## Configuration File Basics

bilbycast-edge reads its configuration from two JSON files:

- **`config.json`** — Operational configuration (specified by `--config`, default: `./config.json`). Contains server settings, flow definitions (including user-configured parameters like SRT passphrases, RTSP credentials, RTMP stream keys, bearer tokens, HLS auth tokens), and tunnel routing.
- **`secrets.json`** — Infrastructure credentials (auto-derived: same directory as `config.json`). Contains manager auth secrets, tunnel encryption keys, API auth config (JWT secret, client credentials), TLS cert/key paths. Written with `0600` permissions on Unix.

If neither file exists at startup, an empty default configuration is used. Both files are loaded and merged into a single in-memory config, then validated at startup. Changes made through the API or manager commands are automatically persisted — flow configs and operational fields to `config.json`, infrastructure secrets to `secrets.json` — using atomic writes (write to temp file, then rename).

**Migration**: If upgrading from a version that used a single `config.json` with secrets, the node automatically splits them on first startup.

---

## Full Annotated Example

```json
{
  "version": 2,
  "device_name": "Studio-A Encoder",
  "setup_enabled": true,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080,
    "tls": {
      "cert_path": "/etc/bilbycast/cert.pem",
      "key_path": "/etc/bilbycast/key.pem"
    },
    "auth": {
      "enabled": true,
      "jwt_secret": "a-cryptographically-random-string-of-at-least-32-characters",
      "token_lifetime_secs": 3600,
      "public_metrics": true,
      "token_rate_limit_per_minute": 10,
      "clients": [
        {
          "client_id": "admin",
          "client_secret": "admin-secret-here",
          "role": "admin"
        },
        {
          "client_id": "grafana",
          "client_secret": "grafana-secret-here",
          "role": "monitor"
        }
      ]
    }
  },
  "monitor": {
    "listen_addr": "0.0.0.0",
    "listen_port": 9090
  },
  "inputs": [
    {
      "id": "rtp-in",
      "name": "Main RTP Input",
      "type": "rtp",
      "bind_addr": "239.1.1.1:5000",
      "interface_addr": "192.168.1.100",
      "fec_decode": {
        "columns": 8,
        "rows": 8
      },
      "allowed_sources": ["10.0.0.1", "10.0.0.2"],
      "allowed_payload_types": [33],
      "max_bitrate_mbps": 100.0,
      "tr07_mode": true
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "rtp-local",
      "name": "Local Playout",
      "dest_addr": "192.168.1.50:5004",
      "interface_addr": "192.168.1.100",
      "fec_encode": {
        "columns": 8,
        "rows": 8
      },
      "dscp": 46
    },
    {
      "type": "srt",
      "id": "srt-remote",
      "name": "Remote Site via SRT",
      "mode": "caller",
      "local_addr": "0.0.0.0:0",
      "remote_addr": "203.0.113.10:9000",
      "latency_ms": 500,
      "passphrase": "my-encryption-passphrase",
      "aes_key_len": 32
    },
    {
      "type": "rtmp",
      "id": "twitch-out",
      "name": "Twitch Stream",
      "dest_url": "rtmp://live.twitch.tv/app",
      "stream_key": "live_123456789_abcdefghijklmnop",
      "reconnect_delay_secs": 5,
      "max_reconnect_attempts": 10
    }
  ],
  "flows": [
    {
      "id": "main-feed",
      "name": "Main Program Feed",
      "enabled": true,
      "input_ids": ["rtp-in"],
      "output_ids": ["rtp-local", "srt-remote", "twitch-out"]
    }
  ]
}
```

> **`"listen_addr": "0.0.0.0"` above is a deliberate widening, not the default.**
> A config the edge generates for itself binds **loopback only** — see
> [Server Configuration](#server-configuration). This example exposes the API on
> every interface, which is why it also enables `server.tls` and `server.auth`.
> Do not copy the `server` block without the other two.

---

## Top-Level Structure (AppConfig)

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `version` | integer | Yes | - | Schema version. Must be `2`. |
| `node_id` | string | No | Auto-generated | Persistent UUID v4 identifying this edge node. Auto-generated on first startup and saved to config. Used as the NMOS IS-04 Node ID. |
| `device_name` | string | No | `null` | Optional human-readable label for this edge node (e.g. "Studio-A Encoder"). Max 256 characters. |
| `setup_enabled` | boolean | No | `true` | When true, the browser-based setup wizard is accessible at `/setup`. Automatically flipped to `false` (and persisted to disk) after the node completes its first successful registration with a manager. Operators can also flip it manually. |
| `server` | object | Yes | - | API server configuration. |
| `monitor` | object | No | `null` | Web monitoring dashboard configuration. |
| `manager` | object | No | `null` | Manager WebSocket connection configuration. See [Manager Configuration](#manager-configuration). |
| `tuning` | object | No | `null` | Node-wide tuning defaults. See [Node Tuning](#node-tuning). |
| `inputs` | array | No | `[]` | Top-level input definitions. Each is an `InputDefinition` with `id`, `name`, and flattened protocol-specific fields (enum-tagged by `type`). See [Input Types](#input-types). Inputs exist independently and are referenced by flows via `input_ids`. |
| `outputs` | array | No | `[]` | Top-level output definitions. Each is an `OutputConfig` with `id`, `name`, and protocol-specific fields (enum-tagged by `type`). See [Output Types](#output-types). Outputs exist independently and are referenced by flows via `output_ids`. |
| `flows` | array | No | `[]` | List of flow configurations. Each flow references one or more inputs (one active at a time) and zero or more outputs by ID. See [Flow Configuration](#flow-configuration). |
| `tunnels` | array | No | `[]` | List of IP tunnel configurations. See [Tunnel Configuration](#tunnel-configuration). |
| `nmos_registration` | object | No | `null` | Optional NMOS IS-04 registration-client configuration. When enabled, the edge POSTs its IS-04 resources to an external NMOS registry. See [NMOS Registration Configuration](#nmos-registration-configuration). |
| `setup_token` | string | No | Auto-generated | One-shot bearer token gating `/setup` against non-loopback callers. Minted on first boot while `setup_enabled` is true, cleared on the first successful manager registration. Persisted **encrypted in `secrets.json`, never in `config.json`** — do not hand-author it. Re-print it with `--print-setup-token`. |
| `resource_limits` | object | No | `null` | System resource monitoring thresholds (CPU, RAM). See [Resource Limits](#resource-limits). |
| `logging` | object | No | `null` | Structured-JSON log shipper for SIEM / NMS pickup. See [Structured JSON Logging](#structured-json-logging-logging). |
| `flow_groups` | array | No | `[]` | SMPTE ST 2110 essence bundles — several flows that share PTP timing and NMOS activation. See [Flow groups](#flow-groups-essence-bundles). |
| `bond_uplinks` | array | No | `[]` | Per-NIC hard ceilings for the shared-leg capacity broker. Only needed on a metered link whose capacity the broker cannot infer; listing an uplink is **not** what enables the broker. See [`bonding.md`](bonding.md). |
| `shared_leg_broker` | boolean | No | unset → **on** | Explicit on/off for the shared-leg capacity broker. Unset means enabled. `false` reverts to uncoordinated per-bond contention. See [`bonding.md`](bonding.md). |
| `upgrades` | object | No | `null` | Manager-driven binary upgrades. Off unless `enabled`. See [`upgrade.md`](upgrade.md). |
| `cellular_uplinks` | array | No | `[]` | Read-only cellular telemetry sources (RutOS routers; ModemManager modems are auto-detected and need no entry). See [`cellular.md`](cellular.md). |
| `starlink_uplinks` | array | No | `[]` | Read-only Starlink dish telemetry sources. See [`starlink.md`](starlink.md). |

---

## Server Configuration

The `server` object controls the API server listener.

```json
{
  "server": {
    "listen_addr": "127.0.0.1",
    "listen_addrs": ["127.0.0.1", "[::1]"],
    "listen_port": 8080,
    "tls": { ... },
    "auth": { ... }
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `listen_addr` | string | Yes | `"127.0.0.1"` | Legacy single-address bind. **Ignored on bind whenever `listen_addrs` is set.** Kept for backward compatibility with pre-dual-stack configs. |
| `listen_addrs` | array of strings | No | `["127.0.0.1", "[::1]"]` | Dual-stack listener addresses — one listener bound per entry, e.g. `["0.0.0.0", "[::]"]`. IPv6 entries get `IPV6_V6ONLY=1` so they coexist with an IPv4 listener on the same port. When set and non-empty it **wins over `listen_addr`**; unset falls back to `[listen_addr]`. CLI override: `--bind-addrs 0.0.0.0,[::]`. |
| `listen_port` | integer | Yes | `8080` | TCP port for the API server. Shared by every entry in `listen_addrs`. |
| `tls` | object | No | `null` | TLS configuration for HTTPS (`tls` feature enabled by default). |
| `auth` | object | No | `null` | OAuth 2.0 / JWT authentication configuration. When absent or `enabled: false`, all endpoints are open. |
| `nmos_browser_control` | array of strings | No | `null` | Browser origins permitted to drive **NMOS connection management** (IS-05 `PATCH .../staged` and `.../activate`, IS-08 `POST /map/*`) from a web page. Absent or empty — the default — refuses every browser-issued NMOS state change, because NMOS writes are unauthenticated by specification and a foreign page could otherwise re-point a live sender persistently. Entries are exact scheme + authority, no path, no wildcard (`["https://nmos-js.example.tv"]`); at most 16, `http` or `https` only. Native controllers (Sony, Riedel, Lawo, the AMWA testing tool) send no `Origin` and are unaffected either way. Read once when the router is built at node start, so a pushed change lands on the next restart. See [`nmos.md`](nmos.md#browser-hosted-controllers-servernmos_browser_control). |

**A fresh node listens on loopback only.** `ServerConfig::default()` — what you
get when no `config.json` exists yet — binds `127.0.0.1` and `[::1]`, not
`0.0.0.0`. That is defence in depth, not an oversight: the local HTTP API and
the setup wizard ship with auth disabled, and the edge's control plane is the
**outbound** manager WebSocket, which needs no inbound listener at all. To reach
the API from the LAN, set `server.listen_addrs` (or pass
`--bind-addrs 0.0.0.0,[::]`) and enable `server.auth` at the same time.

The listeners are bound once, at start: a change to `listen_addr`,
`listen_addrs`, `listen_port` or `tls` lands on the next restart. What the node
advertises for its API to NMOS controllers (IS-04 `/self`, its registry
registration, its mDNS record) follows the listeners as bound — a wildcard bind
names the host's interface addresses, and `https` when `tls` is set — not
`listen_addr` while `listen_addrs` overrides it. See
[`nmos.md`](nmos.md#where-the-node-says-its-api-is).

---

## TLS Configuration

Optional sub-object of `server`. The `tls` feature is enabled by default.

```json
{
  "tls": {
    "cert_path": "/etc/bilbycast/cert.pem",
    "key_path": "/etc/bilbycast/key.pem"
  }
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `cert_path` | string | Yes | Path to PEM-encoded TLS certificate file (or fullchain). Cannot be empty. |
| `key_path` | string | Yes | Path to PEM-encoded TLS private key file. Cannot be empty. Its PEM label must match its encoding (`PRIVATE KEY` for PKCS#8, `RSA PRIVATE KEY` for PKCS#1, `EC PRIVATE KEY` for SEC1), or the edge stops at startup — see [api-security.md](api-security.md#tlshttps-setup). |

If TLS is configured but the binary was built without the `tls` feature, a warning is logged and the server starts without TLS.

---

## Auth Configuration

Optional sub-object of `server`. See the [Security Guide](api-security.md) for detailed usage.

```json
{
  "auth": {
    "enabled": true,
    "jwt_secret": "at-least-32-characters-of-random-data",
    "token_lifetime_secs": 3600,
    "public_metrics": true,
    "token_rate_limit_per_minute": 10,
    "clients": [
      {
        "client_id": "admin",
        "client_secret": "strong-secret",
        "role": "admin"
      }
    ]
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `enabled` | boolean | Yes | - | Master switch. When `false`, all endpoints are open. |
| `jwt_secret` | string | Yes (if enabled) | - | HMAC-SHA256 signing secret. Must be >= 32 characters. |
| `token_lifetime_secs` | integer | No | `3600` | JWT token lifetime in seconds. |
| `public_metrics` | boolean | No | `true` | Whether `/metrics` and `/health` are accessible without auth. |
| `nmos_require_auth` | boolean (optional) | No | *unset* → `true` when `enabled: true`, else `false` | Overrides the default. When unset and `enabled: true`, NMOS IS-04/IS-05/IS-08 require JWT Bearer auth. Set to `false` to explicitly leave NMOS public even when auth is enabled (a `SECURITY:` warning is logged). |
| `token_rate_limit_per_minute` | integer | No | `10` | Max OAuth token requests per minute per IP. Set to `0` to disable. |
| `clients` | array | Yes (if enabled) | - | Registered OAuth clients. At least one required. |

**Client fields:**

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `client_id` | string | Yes | Unique client identifier. Cannot be empty. |
| `client_secret` | string | Yes | Client authentication secret. Cannot be empty. |
| `role` | string | Yes | Must be `"admin"` or `"monitor"`. |

---

## Monitor Configuration

Optional top-level object. When present, bilbycast-edge starts a second HTTP server serving a self-contained HTML monitoring dashboard.

```json
{
  "monitor": {
    "listen_addr": "0.0.0.0",
    "listen_port": 9090
  }
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `listen_addr` | string | Yes | IP address for the dashboard server. Legacy single-address field — **ignored on bind when `listen_addrs` is set.** |
| `listen_addrs` | array of strings | No | Dual-stack listener addresses for the dashboard, one listener per entry. Same semantics as [`server.listen_addrs`](#server-configuration), including `IPV6_V6ONLY=1` on v6 entries. `MonitorConfig` has no built-in default, so unset means "fall back to `[listen_addr]`". |
| `listen_port` | integer | Yes | TCP port for the dashboard. Must differ from `server.listen_port` if the same `listen_addr` is used. |

**Validation:** The monitor address must differ from the API server address (same IP + same port is rejected).

---

## NMOS Registration Configuration

Optional top-level object. When `enabled`, the edge spawns a background task
that POSTs its IS-04 resources (node + device + sources + flows + senders +
receivers) to an external NMOS registry and heartbeats the node so
registry-driven controllers (Celebrum, Riedel MediorNet Control, Lawo VSM,
EVS Cerebrum, …) discover the edge automatically. Full behavioural reference:
[`docs/nmos.md`](nmos.md) ("Registration Client").

```json
{
  "nmos_registration": {
    "enabled": true,
    "registry_url": "https://registry.example.com:8235",
    "api_version": "v1.3",
    "heartbeat_interval_secs": 5,
    "request_timeout_secs": 10,
    "bearer_token": "optional-static-bearer-token"
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `enabled` | boolean | No | `false` | Set to `true` to spawn the registration client. |
| `registry_url` | string | Yes (if enabled) | - | Base URL of the NMOS registry. **Do not** include `/x-nmos/...` — the path is appended internally. `http://` and `https://` are both accepted; max 2048 chars. |
| `api_version` | string | No | `"v1.3"` | IS-04 registration API version. Only `v1.3` is supported. |
| `heartbeat_interval_secs` | integer | No | `5` | 1–60 s. AMWA recommends 5 s; the registry treats nodes as expired after roughly 12 s of missed heartbeats. |
| `request_timeout_secs` | integer | No | `10` | 1–30 s. Request timeout for registration / heartbeat / delete. |
| `bearer_token` | string | No | `null` | Optional static `Authorization: Bearer …` value attached to every registry request. **Stored in `secrets.json`** (envelope-encrypted) and stripped before sending the config to the manager. Max 4096 chars. |

**Validation rules:** `registry_url` must start with `http://` or `https://`
and must not contain `/x-nmos`; `api_version` must equal `"v1.3"`;
`heartbeat_interval_secs` ∈ `[1, 60]`; `request_timeout_secs` ∈ `[1, 30]`.

**Disabled blocks are still validated**, so re-enabling at runtime via the
manager UI does not surface a deferred error.

---

## Manager Configuration

Optional connection to a bilbycast-manager instance for centralized monitoring and remote control. All communication uses an outbound WebSocket connection from the edge to the manager — no inbound connections are required, making this work behind NAT and firewalls.

```json
{
  "manager": {
    "enabled": true,
    "urls": ["wss://manager-host:8443/ws/node"],
    "accept_self_signed_cert": false,
    "cert_fingerprint": "ab:cd:ef:01:23:45:67:89:..."
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `enabled` | boolean | No | `false` | Enable the manager connection. |
| `urls` | array of string | Yes (if enabled) | - | 1–16 manager WebSocket URLs, each `wss://` (TLS required), at most 2048 characters, no duplicates. A single-manager deployment uses a one-element array; there is no scalar `url`. The edge dials `urls[0]` first and moves to the next entry after every close or failure. |
| `accept_self_signed_cert` | boolean | No | `false` | Accept self-signed TLS certificates from the manager. **Dev/testing only** — disables all TLS validation. Requires `BILBYCAST_ALLOW_INSECURE=1` environment variable as a safety guard. |
| `cert_fingerprint` | string | No | `null` | SHA-256 fingerprint of the manager's TLS certificate for certificate pinning. Format: hex with colons, e.g. `"ab:cd:ef:01:23:..."`. When set, connections to servers presenting a different certificate are rejected, even if the certificate is CA-signed. Protects against compromised CAs. The server's fingerprint is logged on first connection. |
| `registration_token` | string | No | `null` | One-time registration token from the manager. Used on first connection only. After successful registration, the token is cleared and replaced by `node_id` + `node_secret`. **Stored in `secrets.json`.** |
| `node_id` | string | No | `null` | Persistent node ID assigned by the manager during registration. Saved automatically, to `config.json` and beside `node_secret` in `secrets.json`. |
| `node_secret` | string | No | `null` | Persistent node secret assigned by the manager during registration. **Stored in `secrets.json`** (encrypted at rest). |

### Registration Flow

1. Create a node in the manager UI — you receive a one-time registration token.
2. Provide the token via the setup wizard (`http://<edge-ip>:8080/setup`) or in `secrets.json`.
3. Start the edge. It connects to the manager, sends the token, and receives `node_id` + `node_secret`.
4. Credentials are saved automatically: `secrets.json` first and on its own, holding `node_secret` and the `node_id` it was issued for, then `config.json`, holding `node_id`. A restart reads the pair from `secrets.json`, so a `config.json` that could not be rewritten (a full disk fails the bigger file alone) does not lock the node out, and the setup wizard the registration closed stays closed: a `config.json` that does not hold the node ID `secrets.json` names predates the registration, so its `setup_enabled: true` is not read (it used to reopen `/setup` on the registered node for good). One registration cannot be told apart this way — one the manager answers with the node ID `config.json` already holds, a token regenerated for the same node — and after it the wizard reopens until `setup_enabled` is set back to `false`. A `secrets.json` that cannot be written raises a Warning `manager_credentials_not_saved` (`during: registration`): the node stays connected on the issued credentials and the next config save that succeeds writes them, but a restart before then presents the spent token.
5. The registration token is cleared. Future connections use `node_id` + `node_secret` — from the very next reconnect, however the registering session ended.
6. If the connection drops, the edge dials again after a flat 5 s, moving to the next entry in `urls`. The delay never grows.

### Connection resilience

The link is built so that no stall on the manager's side, and no credential change, can leave a node offline until it is restarted (bilbycast-edge#180). Every end of a connection is logged with its cause, and every failure raises a cause-specific "Manager connection lost: …" event (a clean close raises none) — see [events-and-alarms.md](events-and-alarms.md#manager-connection-manager).

- **Dial: 30 s, in stages.** DNS lookup, TCP connect and TLS + WebSocket upgrade share one 30 s deadline, and a timeout names the stage that was still running. When the manager's name resolves to several addresses they are raced Happy-Eyeballs style (families interleaved, the next attempt started 250 ms after the previous one or as soon as it fails), so an address that silently drops SYNs — a broken IPv6 path to a dual-stack manager, a dead A record — cannot hold the dial; the journal names the addresses that did not connect first. A dial that succeeds but takes over 5 s is logged as a warning.
- **Handshake: 10 s + 10 s, 60 s overall.** Writing the auth frame and waiting for the reply each have 10 s, and the whole attempt — dial included — must have an auth reply within 60 s. That backstop is disarmed the moment the reply is in hand, so it can never cancel the saving of credentials the manager has just issued.
- **Silence: learned from the manager's pings.** The manager pings every node on its `ws_keepalive_interval_secs` (1–300 s). The edge drops a session that has heard nothing at all for `max(90 s, 4 × the median of the last 8 ping intervals)`, each interval counted as at most 300 s — so 90 s at the default 15 s keepalive, 20 minutes at 300 s. The check is unarmed until the session's first ping, so a manager that predates the keepalive is never dropped for being quiet. Frames are read beside the session's own writes, so an edge busy pushing thumbnails over a slow uplink still hears every ping.
- **Writes: 300 s each.** A single write to the manager that has not completed in five minutes means the manager has stopped reading, and ends the session. This needs no pings, so it also covers the start of every session and a manager that never pings.
- **Credentials carry across reconnects.** A registration, a `rotate_secret`, and which secret the manager accepted after a rotation all take effect from the next attempt, however the session that learned them ended. The edge saves a rotated secret **before** acknowledging it (a secret it cannot write to `secrets.json`, the file a restart reads it from, is refused), and because it cannot know whether the manager stored it, it keeps the secrets issued since the last one the manager accepted — at most four besides the one it presents, inside the manager's five-refusals lockout — falling back to the next on each refusal and saving whichever the manager accepts.

### Validation Rules

- `urls` must hold 1–16 entries, each starting with `wss://` (plaintext `ws://` is rejected), at most 2048 characters, with no duplicates.
- `registration_token` max 4096 characters.
- `accept_self_signed_cert: true` loads, but every connection attempt is refused unless `BILBYCAST_ALLOW_INSECURE=1` is set.

---

## Resource Limits

Optional top-level `resource_limits` block. When set, the edge
samples CPU and RAM usage on a periodic tick and emits Warning /
Critical events under category `system_resources` when thresholds
are exceeded. Optionally gates new flow creation when resources
are critical.

```json
{
  "version": 2,
  "resource_limits": {
    "cpu_warning_percent": 80,
    "cpu_critical_percent": 95,
    "ram_warning_percent": 80,
    "ram_critical_percent": 95,
    "critical_action": "alarm",
    "grace_period_secs": 10
  },
  "inputs": [],
  "outputs": [],
  "flows": []
}
```

| Field | Default | Notes |
|-------|---------|-------|
| `cpu_warning_percent` | `80` | CPU usage warning threshold. Range `[0, 100]`. |
| `cpu_critical_percent` | `95` | CPU usage critical threshold. |
| `ram_warning_percent` | `80` | RAM usage warning threshold. Range `[0, 100]`. |
| `ram_critical_percent` | `95` | RAM usage critical threshold. |
| `critical_action` | `"alarm"` | Behaviour on critical state. `"alarm"` — events only, flows continue. `"gate_flows"` — additionally reject new flow creation while any metric is critical. |
| `grace_period_secs` | `10` | Seconds the metric must continuously exceed the threshold before the event fires (debounce). |

Omit the block to disable system-resource alarms entirely. The
edge's resource-budget probe (advertised on
`HealthPayload.resource_budget`) is independent — that's a
one-shot hardware-capability snapshot at startup, not a runtime
metric. Both surfaces feed the manager UI's per-node Resources
card; this block is the operator-tunable side, the budget probe
is the static side.

Events emitted (category `system_resources`):
`system_resources_cpu_warning`, `system_resources_cpu_critical`,
`system_resources_ram_warning`, `system_resources_ram_critical`,
`system_resources_recovered`. With `critical_action: "gate_flows"`,
new-flow rejections additionally surface as a save-time error on
the manager UI.

---

## Structured JSON Logging (`logging`)

Optional top-level `logging` block. When a `json_target` is configured, **every
operational event the edge emits** — the same events that ride the manager
WebSocket `event` channel and are catalogued in
[`events-and-alarms.md`](events-and-alarms.md) — is additionally written as one
JSON line to the chosen sink. This is how a Splunk / Skyline DataMiner / Loki /
generic syslog stack picks the edge up without polling the manager. It is
purely additive: the manager push and the Prometheus `/metrics` surface are
unaffected.

```json
{
  "logging": {
    "json_target": {
      "kind": "file",
      "path": "/var/log/bilbycast/events.jsonl",
      "format": "splunk",
      "max_size_mb": 64,
      "max_backups": 5
    }
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `json_target` | object | No | `null` | The sink. Absent disables the shipper. |
| `json_target.kind` | string | Yes | - | Selects the variant: `"stdout"`, `"file"` or `"syslog"`. |
| `json_target.format` | string | No | `"raw"` | Envelope shape, on all three variants. `"raw"` — generic single-line JSON. `"splunk"` — wraps the envelope in a top-level `{"event": ...}` object so a Splunk HTTP Event Collector forwarder ingests the same line. `"dataminer"` — Skyline DataMiner field renames (`error_code` → `parameter_id`). |
| `json_target.path` | string | `file` only | - | Absolute path to the active log file. 1–4096 characters, no NUL bytes. The edge creates the parent directory **best-effort** when the shipper starts (`observability::log_shipper`), then opens the file create/append — so a fresh `"/tmp/events.jsonl"` needs no `mkdir -p`. Startup fails with `opening log_shipper file at <path>` only if the open itself fails, which on a running host means a permissions problem (the service user cannot write there), not a missing directory. |
| `json_target.max_size_mb` | integer | No | `64` | `file` only. Rotate when the active file exceeds this size. Range 1–4096. Backups are `<path>.1` (most recent) … `<path>.N`. |
| `json_target.max_backups` | integer | No | `5` | `file` only. Rotated backups retained; the oldest beyond this is dropped. Range 0–100. `0` truncates on rotate and keeps no backups. |
| `json_target.addr` | string | `syslog` only | - | Syslog destination as `host:port`, e.g. `"127.0.0.1:514"`. RFC 5424 over **UDP**, fire-and-forget — a black-holed collector never blocks the edge. |

**Validation** rejects an empty or over-long `path`, a `path` containing a NUL
byte, a `max_size_mb` outside 1–4096, a `max_backups` above 100, and a syslog
`addr` that does not parse as a socket address. `stdout` takes no further
fields — use it in a container where the runtime already forwards stdout.

**Over the manager, an `update_config` push that omits `logging` preserves what
the node already holds** (same treatment as `monitor`, `upgrades`,
`resource_limits`, `nmos_registration` and `tuning`), so a push from a manager
that does not manage this block cannot silently switch a SIEM feed off.

---

## Node Tuning

Optional top-level `tuning` block holding node-wide defaults. Every
field here but `heap_trim_secs` was previously reachable **only** through an
environment variable, which meant the manager could neither show nor set it, an
operator had to edit a systemd unit and restart per node, and nothing
was audited. They are ordinary config fields now, so they arrive over
the same validated `UpdateConfig` path as everything else.

Every field is optional; in a hand-edited `config.json`, omitting one (or
omitting the whole block) uses the built-in default.

**Over the manager that last sentence inverts, and the difference bites.** An
`UpdateConfig` push that omits `tuning` entirely does **not** reset the block —
it *preserves* whatever the node already holds. That is deliberate:
`tuning.ingress_dejitter_ms` both enables and sizes the ingress de-jitter
buffer, so treating an absent key as "clear it" would let any unrelated push —
a device rename, a visual deploy, a config restore, a reconcile retry —
silently switch a live buffer off on every raw UDP/RTP input on the node.
**Clearing the block therefore needs an explicit `"tuning": {}`**, which
deserialises to all-`None` and resolves to the built-in defaults. The manager's
Tuning tab always sends the key rather than omitting it — starting from the
block the node holds, rewriting only the six fields it models and carrying
every other key (`heap_trim_secs` today) across untouched — so an all-blank
Save clears exactly those six and never resets a field the tab does not show.
The same preserve-when-absent rule covers
`monitor`, `upgrades`, `resource_limits`, `logging`, `nmos_registration` and
`device_name`.

```json
{
  "version": 2,
  "tuning": {
    "ingress_dejitter_ms": 80,       // node default de-jitter setpoint (UDP/RTP)
    "ingress_residence_ms": 320,     // hard-shed cap for that buffer
    "probe_session_limits": true,    // startup HW session-capacity probe
    "probe_4k": false,               // skip the second-tier 4K pass
    "media_player_controller": true, // media-player operator transport control
    "media_player_pcr_deadlines": true, // PCR-anchored TS playout pacing
    "heap_trim_secs": 60             // malloc_trim cadence, 0 = off (glibc builds)
  },
  "inputs": [],
  "outputs": [],
  "flows": []
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `ingress_dejitter_ms` | integer | No | `null` — no node-wide de-jitter | Node-wide default ingress de-jitter setpoint, in ms of content. Range 20–2000. Applies to raw **UDP and RTP** inputs that do not carry their own `ingress_dejitter_ms`, and it both **switches the buffer on** and sets its depth — so setting it here de-jitters every such input on the node. Left unset, and with no per-input value either, those inputs run ingress **passthrough**: the built-in 60 ms is a setpoint applied only once some layer has enabled the buffer, never an enable in its own right. It does **not** apply to SRT (TSBPD de-jitters at the transport layer), RTSP, RTMP or `bonded` inputs, which run ingress passthrough by design. |
| `ingress_residence_ms` | integer | No | `max(4 × setpoint, 250)` ms | Node-wide default hard-shed residence cap for that buffer. A packet older than this is shed rather than released late, which is what bounds ingress latency when a burst or a source-rate offset exceeds the servo's ±5 % authority. Range `ingress_dejitter_ms + 40` .. `5000`; node-wide the floor is checked against `tuning.ingress_dejitter_ms`, or the built-in 60 ms when that is unset. A per-input `ingress_residence_ms` overrides it. |
| `probe_session_limits` | boolean | No | `true` | Run the startup hardware encoder/decoder session-capacity probe. `false` trades the manager's "sessions used **of** max" denominator for a faster boot, and disables **both** tiers. See [Capacity & resource budget](#capacity--resource-budget). |
| `probe_4k` | boolean | No | `true` | Run the second-tier 4K session-capacity probe. Ignored when `probe_session_limits` is `false` — that disables both tiers. |
| `media_player_controller` | boolean | No | `true` | Node-wide default for the media-player operator-control (transition) path — the state machine the manager's **Next** button drives. `false` selects the legacy sequential playout loop **and** withdraws the `media-player-control-v1` capability, so Next disappears from every media-player flow on the node rather than being offered and refused. A per-input `operator_control` always wins. |
| `media_player_pcr_deadlines` | boolean | No | `true` | Node-wide default for PCR-anchored TS playout pacing. `false` selects the legacy byte-rate estimate, whose error integrates without bound on variable-bitrate assets. A per-input `pcr_deadlines` always wins. |
| `heap_trim_secs` | integer | No | `60` | How often, in seconds, the process hands the glibc allocator's free pages back to the kernel with `malloc_trim(0)`, run on a blocking thread rather than a runtime worker. `0` switches the trimmer off; otherwise the range is `10`..`3600` (validation refuses anything else). Each pass takes every arena's lock in turn, so a contribution node whose PCR gates leave no room for a recurring sweep can lengthen or disable it here. Read **once at node start**, so a pushed change lands at the node's next restart — and unlike the two probe switches the push raises **no** `tuning_requires_restart` warning for it. glibc builds only (all three published artefacts are `*-linux-gnu` targets): a musl or macOS build validates the value and otherwise ignores it, because those allocators return pages on free. Unlike every other field here it never had an environment variable, and the manager's Tuning tab does not yet show it: set it in `config.json` or through the raw JSON editor under **Node Configuration** on the manager's node page — the Tuning tab carries it across a Save untouched. |

**When a pushed change lands.** The two probe switches and
`heap_trim_secs` are read once at node start, so an edit to any of the
three takes effect at the node's next restart. For the probe switches
the push says so — it raises a Warning `tuning_requires_restart` event
whose `details.fields` names `tuning.probe_session_limits` and
`tuning.probe_4k`, rather than leaving the operator to infer it from an
unchanged Resources card. **No such warning is raised for
`heap_trim_secs`**: the event's field list is fixed to the two probe
switches and the push-time diff does not compare `heap_trim_secs` at
all, so a pushed change to it is accepted and saved while the running
trimmer keeps the interval it booted with, silently, until the next
restart. The two ingress knobs and the two media-player knobs are
re-installed on the push and re-read on every input spawn, so a flow
restart or a hot input swap picks them up; an input already running
keeps the values it spawned with. No restart warning is raised for
those four, because none is needed.

**Per-input overrides.** UDP and RTP inputs carry their own
`ingress_dejitter_ms` and `ingress_residence_ms` (see
[RTP Input](#rtp-input)), and `media_player` inputs carry
`operator_control` and `pcr_deadlines`, so one input can be tuned
without moving the node default. Precedence, highest first: **per-input field → `tuning`
→ the legacy environment variable, where one is still read → the
built-in default.**

The environment variable sits **below** the config field deliberately.
Env-above-config would reintroduce exactly the trap this block exists
to close: an operator sets the field in the UI, sees it saved, and it
never applies because a unit file outranks it. Setting one of the
legacy variables raises a Warning `deprecated_env_var` event once at
startup (category `config`, with `details.env_var` / `.replacement` /
`.status`) and logs to the journal, so a stale unit file is visible on
the manager's Events page rather than silently steering the node.

| Config field | Legacy environment variable | Status |
|---|---|---|
| `tuning.ingress_dejitter_ms` | `BILBYCAST_INGRESS_BUFFER_MS` | **Removed** — it never had any effect, in any release: the node-wide setpoint was only consulted after the per-input setpoint had already answered, so no value it held could change behaviour. Still reported at startup so a unit file that sets it cannot state an intent that isn't being applied. |
| `tuning.ingress_residence_ms` | `BILBYCAST_INGRESS_RESIDENCE_MS` | Deprecated — still read for one release, below the config field. |
| `tuning.probe_session_limits` | `BILBYCAST_PROBE_SESSION_LIMITS` | Deprecated — still read for one release, below the config field. |
| `tuning.probe_4k` | `BILBYCAST_PROBE_4K` | Deprecated — still read for one release, below the config field. |
| `tuning.media_player_controller` | `BILBYCAST_MEDIA_PLAYER_CONTROLLER` | Deprecated — still read for one release, below the config field. |
| `tuning.media_player_pcr_deadlines` | `BILBYCAST_MEDIA_PLAYER_PCR_DEADLINES` | Deprecated — still read for one release, below the config field. |
| `tuning.heap_trim_secs` | *(none)* | Never an environment variable — it arrived as a config field, which is where a behaviour knob belongs. **Not yet on the Tuning tab** — set it in `config.json` or the manager's raw JSON config editor; the tab carries it across a Save untouched. |
| *(none — deliberately)* | `BILBYCAST_MEDIA_PLAYER_INCREMENTAL_MP4` | **Removed.** The bounded incremental MP4/MOV reader is unconditional in release builds. This selected the whole-file demux, which holds an entire asset resident — the out-of-memory the bounded reader was written to fix. A control whose "off" position is a known OOM does not belong on an operator's screen, so unlike its two siblings it was not given a config field; it survives in debug builds only. |

**Manager UI.** Manager → node → **Configure** → **Tuning**. The tab is
gated on the `node_tuning` capability advertised on
`HealthPayload.capabilities` — an edge without the bit accepts the
block and ignores it, which looks exactly like success.

The **Media Player** section of that tab is gated separately, on
`media_player_tuning`. Those two fields landed after `node_tuning`
shipped, so an edge from that release advertises `node_tuning`, accepts
them and ignores them — the very accept-and-ignore failure `node_tuning`
exists to prevent, recreated one release later by reusing the bit. The
rest of the tab still renders on such an edge.

---

## Tunnel Configuration

IP tunnels create encrypted point-to-point links between edge nodes, either through a bilbycast-relay server (for NAT traversal) or directly via QUIC (when one edge has a public IP).

### Relay Mode

Both edges connect outbound to a bilbycast-relay server. The relay pairs them by tunnel UUID and forwards traffic. End-to-end encryption ensures the relay cannot read payloads.

`relay_addrs` is an ordered list: index 0 is the primary, and an optional second entry is the backup. When the primary becomes unreachable, the edge automatically fails over to the backup; when the primary recovers, for both edges, the tunnel goes back to it (see [Redundant Relay Failover](#redundant-relay-failover)).

```json
{
  "tunnels": [
    {
      "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
      "name": "Stadium to Studio",
      "protocol": "udp",
      "mode": "relay",
      "direction": "egress",
      "local_addr": "0.0.0.0:9000",
      "relay_addrs": [
        "relay-primary.example.com:4433",
        "relay-backup.example.com:4433"
      ],
      "tunnel_encryption_key": "0123456789abcdef...",
      "tunnel_bind_secret": "fedcba9876543210..."
    }
  ]
}
```

The legacy single-field `"relay_addr": "host:port"` form is still accepted on load and migrated into `relay_addrs[0]` automatically, but new configs should use `relay_addrs`.

### Direct Mode

One edge has a public IP. Direct QUIC connection between edges — no relay needed.

```json
{
  "tunnels": [
    {
      "id": "b2c3d4e5-f6a7-8901-bcde-f12345678901",
      "name": "Direct Link",
      "protocol": "tcp",
      "mode": "direct",
      "direction": "ingress",
      "local_addr": "127.0.0.1:9000",
      "direct_listen_addr": "0.0.0.0:4433",
      "tunnel_psk": "abcdef0123456789..."
    }
  ]
}
```

### Tunnel Fields

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `id` | string | Yes | - | Unique tunnel identifier. Must be a valid UUID. Both edges in a tunnel pair must use the same ID. |
| `name` | string | Yes | - | Human-readable name. |
| `enabled` | boolean | No | `true` | Whether the tunnel is active. |
| `protocol` | string | Yes | - | `"tcp"` (reliable, ordered — QUIC streams) or `"udp"` (unreliable — QUIC datagrams, best for SRT and media). |
| `transport` | string | No | `"quic"` | Outer carrier. `"quic"` (default): TCP rides QUIC streams, UDP rides QUIC datagrams. `"udp"`: native plain-UDP carrier (no QUIC) for native SRT/RIST over relay/direct — avoids QUIC overhead + a second congestion controller. Only valid with `protocol = "udp"`. See [Native SRT/RIST over relay](#native-srtrist-over-relay). |
| `mode` | string | Yes | - | `"relay"` (via relay server) or `"direct"` (QUIC peer-to-peer). |
| `direction` | string | Yes | - | `"ingress"` (receives tunnel traffic, forwards to `local_addr`) or `"egress"` (listens on `local_addr`, sends into tunnel). |
| `local_addr` | string | Yes | - | For **egress**: listen address for local traffic to tunnel (e.g. `"0.0.0.0:9000"`). For **ingress**: forward destination for received traffic (e.g. `"127.0.0.1:9000"`). |
| `relay_addrs` | string[] | Relay mode | `[]` | Ordered list of relay server addresses (e.g. `["relay1:4433", "relay2:4433"]`): QUIC, or the relay's native UDP listener with `transport: "udp"`. Index 0 is the primary; a second entry enables automatic primary↔backup failover on either carrier ([QUIC](#redundant-relay-failover), [native UDP](#native-udp-tunnels-and-relayed-bond-legs)). Max 2 entries. Required for relay mode. |
| `relay_addr` | string | No | `null` | **Legacy.** Single relay address. Accepted on load for backward compatibility and migrated into `relay_addrs[0]`. Prefer `relay_addrs` in new configs. |
| `max_rtt_failback_increase_ms` | integer | No | `50` | A tunnel that is up on its backup does not fail back to a primary whose measured RTT exceeds the backup's by more than this many ms. Prevents flapping back to a degraded primary. It is asked of this edge only, and one edge that does not fail back keeps the other on the backup. The QUIC carrier measures the RTT on its connections; a native-UDP tunnel (`transport: "udp"`) times its Registers to each relay, and compares the medians of the last five once each relay has answered three (until then the gate passes). A QUIC tunnel that waits on its backup goes to such a primary only if the peer is there and has not come to the backup 16 s later; a native one that is up on its backup lets go of such a primary for a minute, and opens it again at once if the backup loses the peer, so that a pair that has to meet there can. A tunnel that starts takes its primary whatever the RTT. A relayed bond leg has no such field and takes the default, 50 ms. Maximum 5000. |
| `tunnel_encryption_key` | string | Relay mode | `null` | End-to-end ChaCha20-Poly1305 encryption key. Hex-encoded, exactly 64 chars (32 bytes). Required for relay mode. Both edges must share the same key. **Stored in `secrets.json`.** |
| `tunnel_bind_secret` | string | No | `null` | HMAC-SHA256 bind authentication secret. Hex-encoded, exactly 64 chars. Proves authorization to bind on the relay. **Stored in `secrets.json`.** |
| `peer_addr` | string | Direct egress | `null` | Remote peer QUIC address (e.g. `"203.0.113.50:4433"`). Required for direct mode, egress direction. |
| `direct_listen_addr` | string | Direct ingress | `null` | QUIC listen address (e.g. `"0.0.0.0:4433"`). Required for direct mode, ingress direction. |
| `tunnel_psk` | string | Direct mode | `null` | Pre-shared key for direct mode HMAC-SHA256 authentication. Any string up to 256 characters (no hex check; the manager mints 64 hex characters). Both edges must share the same PSK. Required to start a direct tunnel: `POST /api/v1/tunnels` and the manager's `create_tunnel` refuse a direct tunnel without one, unless it replaces a tunnel of the same `id` that holds one — a create keeps each of the replaced tunnel's secrets (this PSK, `tunnel_encryption_key`, `tunnel_bind_secret`, `tls_cert_pem`, `tls_key_pem`) that it leaves out, as `GET /api/v1/config` does, or sends `null`. **Stored in `secrets.json`.** |
| `tls_cert_pem` | string | No | Auto-generated | TLS certificate PEM for direct mode listener. Auto-generated if absent. **Stored in `secrets.json`.** |
| `tls_key_pem` | string | No | Auto-generated | TLS private key PEM for direct mode listener. **Stored in `secrets.json`.** |
| `interface` | string | No | `null` | **Per-tunnel uplink pin** (1–15 chars, e.g. `"wwan0"`). Only on `transport = "udp"`. Pins the socket to a NIC via `SO_BINDTODEVICE`, falling back to the unprivileged `IP_UNICAST_IF` hint when the edge lacks `CAP_NET_RAW` (the normal case). See [Per-tunnel uplink pinning](#per-tunnel-uplink-pinning). |
| `source` | string | No | `null` | Source address (`ip` or `ip/prefix`) the tunnel's UDP socket binds to. Pins the egress source IP; in gateway mode it also keys the policy rule. Only on `transport = "udp"`. |
| `gateway` | string | No | `null` | **Gateway-mode** next-hop the tunnel egresses through (single-NIC / dumb-switch topology). The edge programs a `from <source> → default via <gateway>` policy route via netlink (`CAP_NET_ADMIN`). Requires `source` + `interface`. Only on `transport = "udp"`. See [`bonding-gateway-routing.md`](bonding-gateway-routing.md). |

### Tunnel Validation Rules

- `id` must be a valid UUID.
- `relay_addrs` (or legacy `relay_addr`) required when `mode` is `"relay"`; at least one, at most two entries; each 1–256 chars; duplicates rejected.
- `tunnel_encryption_key` required for relay mode; must be exactly 64 hex characters.
- `tunnel_bind_secret` must be exactly 64 hex characters if present.
- `peer_addr` required for direct mode egress.
- `direct_listen_addr` required for direct mode ingress.
- `tunnel_psk` is at most 256 characters. A direct tunnel needs one to start; the create routes (`POST /api/v1/tunnels`, `create_tunnel`) and a `PUT /api/v1/config` that adds or changes a direct tunnel refuse it without one, after a create has kept the secrets of the tunnel it replaces. Load does not, so a node whose config holds such a tunnel still starts (and the tunnel does not).
- `transport = "udp"` requires `protocol = "udp"`.
- `interface` / `source` / `gateway` only accepted on `transport = "udp"`, and never on a direct **ingress** (listener) tunnel. `interface` is 1–15 chars; gateway-mode requires `source` + `interface`, and `gateway` must be a valid IP inside the `source` subnet (same address family).
- All address fields must be valid socket addresses.

### Native SRT/RIST over relay

Setting `transport: "udp"` (with `protocol: "udp"`) carries one SRT or RIST stream over a **native plain-UDP** tunnel rather than QUIC. Both edges still dial the relay outbound (so both ends can be behind NAT), and the relay forwards the datagrams verbatim — no QUIC framing, no second congestion controller fighting the inner SRT/RIST ARQ, which owns recovery end-to-end.

RIST uses an even RTP port plus the next odd RTCP port, so a native-RIST service is provisioned as a **pair** of single-port plain-UDP tunnels (one per port) so RTCP/NACK retransmission traverses correctly. The manager creates the pair automatically.

**One forwarder for the tunnel's life.** A relay tunnel's loopback forwarder starts once and rides every move between relays, every new socket and every refused datagram, so the local SRT/RIST endpoint sees one source address throughout (see [Native-UDP tunnels and relayed bond legs](#native-udp-tunnels-and-relayed-bond-legs)). Up to v0.117.0 a refused datagram, as while a relay restarts, ended the forwarder and moved the tunnel to its other relay, and each move bound a new loopback port, which an SRT listener took for another caller. A local port that is still taken after three more tries a second apart stops the tunnel with a Critical `port_conflict` (`"transport": "udp"` in its details), as on every other tunnel kind; up to v0.117.0 such a tunnel retried quietly every second, for ever. The three tries are for the tunnel itself: any change to a tunnel's config replaces it, and its old forwarder lets go of the port only when its task next runs, which on a busy edge can be just after the new one first tries to bind it.

**Socket buffers.** Every socket a tunnel carries datagrams on — the one facing the relay or the peer, the direct-mode listener, the QUIC endpoints, and the loopback bridge — asks the kernel for 32 MiB of send and receive buffer. The kernel grants at most `net.core.rmem_max` / `net.core.wmem_max`, and the edge logs `SO_RCVBUF clamped by the kernel … Raise net.core.rmem_max` once when it is lower. `packaging/90-bilbycast-edge.conf` raises `net.core.rmem_max` and `net.core.wmem_max` to 64 MiB, so a packaged install is covered; on a host installed some other way, set them (see [installation](installation.md)). Before edge#165 the relay-facing socket asked for nothing and ran at `net.core.rmem_default` (~208 KB), where a receiving edge lost 20–25 % of an 8.5 Mbit/s SRT feed that SRT then retransmitted, with no counter showing it. Such loss is now counted on a native-UDP tunnel (relay or direct): `kernel_rx_drops` in the tunnel's stats ([metrics](metrics.md)) is what the kernel dropped on the carrier socket before the edge read it, and a Warning `tunnel_kernel_rx_drops` event is raised when it moves ([events](events-and-alarms.md)). A relayed bond leg's socket is sized the same way but not sampled: its loss shows as leg loss in the bond's own path stats.

### Per-tunnel uplink pinning

On the plain-UDP carrier a tunnel can be pinned to a specific uplink so several tunnels on one box each egress out their own NIC (5G vs Starlink vs ISP) — the same mechanism a bonded UDP leg uses:

- **Interface mode** — set `interface` (e.g. `"wwan0"`). The socket pins to that NIC via `SO_BINDTODEVICE`, falling back to the unprivileged `IP_UNICAST_IF` egress hint when the edge has no `CAP_NET_RAW` (so it works without the capability). Add `source` to also pin the egress source IP.
- **Gateway mode** — for a single-NIC / dumb-switch topology, set `source` + `interface` + `gateway`; the edge programs a `from <source> → default via <gateway>` policy route (needs `CAP_NET_ADMIN`). See [`bonding-gateway-routing.md`](bonding-gateway-routing.md).

The pin is honoured for relay mode (both directions) and direct **egress**; a direct ingress (listener) tunnel uses the host default route and rejects the fields. This is also the foundation for [relayed bond legs](bonding.md#relayed-and-nic-pinned-legs): each relayed leg is its own native-UDP tunnel, loopback-bridged to the bond leg.

### Redundant Relay Failover

When `relay_addrs` contains a second entry, the edge provides automatic primary↔backup failover. On the QUIC carrier:

- **Detection.** The QUIC transport uses a 5 s keep-alive interval and a 25 s max-idle timeout, so a dead relay is detected after ~25 s of silence. This tolerates typical Starlink satellite handovers and mobile cell-handoffs without flapping.
- **Failover.** Once the primary is detected down, the edge reconnects and walks to the next relay in `relay_addrs`. Each reconnect attempt is bounded to 6 s so a dead primary cannot stall the loop behind the transport timeout. Expected end-to-end failover budget is **~30–40 s** on WAN links (both edges detect independently; the slower side sets total latency).
- **A relay that stops.** A relay after v0.21.0 that is stopped (`systemctl stop` or `restart`, SIGTERM or SIGINT) closes every edge's connection itself, with the application close code `CLOSE_SHUTTING_DOWN` (2, `tunnel/protocol.rs`). An edge after v0.118.0 that reads it connects to the other relay at once, without the 1 s reconnect wait: the tunnel is up there as soon as its peer is, which a peer of the same release is at the same moment, and comes back to the primary by the failback below. With one relay there is nowhere else to go, and it dials that relay again after the usual 1 s: a relay that is stopping refuses new connections until it has drained the ones it closed (a few round trips, 2 s at most), so dialling it sooner gains nothing. For 15 s after the close the edge takes that relay refusing it for its restart rather than a failure: a refused connection raises nothing, a refused bind raises one Warning `Tunnel bind refused by a relay that has just restarted` instead of the Critical `Tunnel bind rejected by relay`, and the relay is dialled again a second after each refusal instead of after the doubling wait. A relay with `require_bind_auth: true` holds bind tokens in memory only, so after a restart it has none until the manager has sent it each tunnel's authorization again, once the relay's link to the manager is up (a manager after v0.93.0 sends sixteen at a time, an older one sends them one at a time). A relay after v0.21.0 with a manager holds the bind of a tunnel it has no tokens for meanwhile, rather than refuse it, and answers it when the authorization comes: the tunnel is up within a round trip of it, with no refusal, on every edge release. It holds binds from its start until 30 s after it authenticates with the manager (60 s after the start if it has not), and a connection's first bind for 12 s at least, so it refuses such a bind only after these 15 s, or at once when it has no room to hold it (4096 binds on the relay, 16 on a connection and `max_connections_per_ip` from one address; the relay raises a Warning `Tunnel bind not held for its tokens: no room`). That, and a strict relay with no manager, which refuses every bind, is what the Warning here is left for. A refusal after the 15 s, or from a relay that did not say it stops, is the Critical it always was. A close with any other code, which is every close from a relay up to v0.21.0 (killed by SIGTERM with its connections open, so its edges learned at their 25 s idle timeout), is reconnected to the relay the tunnel was on after 1 s, as before. So is the QUIC stateless reset with which a relay after v0.21.0 that was killed (SIGKILL, the OOM killer, a crash) and started again with its node secret ends each edge's connection at the edge's next packet, where its edges used to wait out their 25 s idle timeout: the edge connects to the relay it was on again after 1 s, even with two relays, and opens no 15 s window, so a refusal after a reset is the Critical. On a strict relay with a manager its bind is held there as after a stop. The `Tunnel disconnected from relay` event says which, in `relay_stopping`. Both edges of a two-relay tunnel should be after v0.118.0 for this: while only one is, a restart of a relay after v0.21.0 that the tunnel is on splits it for about 10 s. The newer edge goes to the other relay at once, and the older one dials the relay it was on again after 1 s and binds there once it is back; they meet about 10 s later, when the edge that has waited that long binds the other relay too (§ Waiting for the peer below). Two older edges are both back on a restarted relay after v0.21.0 within a second or two. Upgrade both edges of such a tunnel together. A relay up to v0.21.0 sends no close as it stops, so a mixed pair behind it stays together: upgrading the edges before the relays avoids the split altogether. A kill splits no tunnel: both edges take the reset as a lost connection and come back to the relay they were on. On a strict relay that is not sent the tunnel's authorization they wait there for their binds' hold to run out (60 s after the relay's start while its manager cannot be reached, 90 s at most) before an edge after v0.117.0 reads the refusal and moves to the other relay.
- **Waiting for the peer.** A tunnel whose peer is not on its relay, as it connects or after it has been up, stays bound there. After 10 s it binds the other relay too, on a second connection, and stays bound on both for as long as it waits. It goes to the one that says first that both sides are there, and lets go of the other. So two edges meet wherever both can, each with whatever paths it has. One that has lost its own path to the primary is on the backup after 32 s, and the other, which still has the primary, follows: the relay tells it after 25 s that its peer is gone, 10 s later it binds the backup, and 1 s after that it moves. The tunnel is out for ~36–41 s. A tunnel that waits on its backup, and finds the peer on a primary that the RTT gate refuses, leaves the primary again, which tells the peer that it is not there. A peer that can reach the backup comes there after another 10 s. If it is still on the primary after 16 s, or has died there and the relay has not noticed yet (25 s), the tunnel goes there, and stays there: one that is up on its primary looks nowhere else, whatever the RTT. While a tunnel waits, for however long, it sends the relays keep-alives and pings, and raises nothing. Once a minute it also binds its side again on each of them, which a relay reports as an unbind and a bind; a relay where no peer holds the other side counts the tunnel's bytes and uptime from zero then. Another edge with the same tunnel (a clone, a restored config) may have bound the side and gone, and a relay tells the edge neither. A relay that it cannot reach, or that refuses the bind (an alarm, once), is tried again after 1 s doubling to 60 s.
- **Failback.** A tunnel that has been up on its backup for 60 s binds its primary too, if the primary's RTT is within `max_rtt_failback_increase_ms` (default 50 ms) of the backup's, and waits there while the backup carries the traffic, binding again once a minute too; the RTT is asked again every 60 s. Once the primary has said for 1 s that both sides are there, the tunnel moves. The peer is told at the same time and moves too, and the tunnel stays up: the local sockets stay as they are, datagrams that are still on their way by the backup are taken for 2 s, and TCP connections that are open stay on the backup until they end, or the tunnel connects anew. What goes first by the new connection comes late while it finds its rate: in 1316-byte datagrams by 0.3 s at 40 Mbit/s with an RTT of 50 ms between edge and relay, 0.5 s at 20 Mbit/s with 100 ms, and 0.7 s at 10 Mbit/s with 150 ms, with none lost. Beyond that some are lost: about 500 each way at 40 Mbit/s with 100 ms, 1600 at 20 Mbit/s with 300 ms, and 2000 at 10 Mbit/s with 600 ms, there with gaps of 0.6 s. An edge that cannot reach the primary, or finds it too far, keeps the other on the backup. It tries again 60 s later. If both entries are addresses of one relay, which has a side on one connection only, a failback takes the tunnel out for 1 s.
- **Two connections.** Such a tunnel has a connection on each of its relays, and one relay may have all the QUIC tunnels that name it, as primary or backup. Size the relay's `max_connections_per_ip` (64) for those that come from one address. The relay that has one side only lists the tunnel as `waiting_ingress` or `waiting_egress`.
- **Event visibility.** Each failover emits a Warning event to the manager with `from_relay_addr`, `to_relay_addr`, `from_idx`, `to_idx` details, and each failback an Info event.

Both edges of a tunnel should do this. Up to v0.117.0 an edge fails back alone, after 60 s on the backup, whether or not its peer can come. It ends its connection to do so, and with it the TCP connections; it finds nobody on the primary, and the tunnel is out for 10 to 11 s, every 71 s. Two such edges go on so when both can reach the primary again, until they happen to fail back within 10 s of each other. Nor does such an edge learn that its peer has gone from the primary, so it does not follow it to the backup, and does not come there from a primary that the other finds too far.

A tunnel with a single `relay_addrs` entry has nowhere else to look. While it connects it lets go of the relay after 10 s without its peer, and binds it again after 1 s doubling to 60 s; once it has been up it waits there.

An edge that stops (after v0.118.0) closes each of its QUIC tunnels' connections, relayed and direct, with the same `CLOSE_SHUTTING_DOWN` code and the reason `edge shutting down`, after its flows have stopped, and waits up to 1 s for the closes to be sent (none when it has no QUIC tunnel up). A relay or a direct peer then learns at once that the edge has gone, rather than at its 25 s idle timeout, and the relay tells the peer edge (`TunnelDown`, `peer disconnected`). Up to v0.118.0 the connections were dropped with the process. A native-UDP tunnel holds no connection, and its relay and peer stop hearing it.

#### Native-UDP tunnels and relayed bond legs

A native-UDP tunnel (`transport: "udp"`) or a relayed bond leg with two relays meets its peer on whichever relay both reach, follows it there, and returns to the primary with it. It holds a socket on each relay it needs, sends its media on one (the *active* relay) and reads them all, so what the peer sends by either relay arrives. The loopback socket the local SRT/RIST endpoint talks to, and its port, stay the same through every move: one forwarder serves the tunnel's whole life.

Each socket registers on its relay every 5 s: every 1 s for its first 5 s, for a minute after a refused datagram, for at most a minute while the relay says the peer is away, and while an answer is late — a relay that has not answered for a keepalive and a second is asked every second until it counts as silent (10 s), so one or two Registers or Acks lost in a row never make it so. (A relay after v0.20.0 answers each side of a tunnel at most four times a second, which is more than an edge asks for; a Register past that is taken as lost and asked again.) A relay after v0.20.0 answers each Register with whether the tunnel's other side has been heard there in the last 16 s (a Register of its, or its media) and for how long both sides have been heard without a break. From that:

- **Looking for the peer.** The edge opens its other relay once the peer has been away from the active relay for 10 s, or the active relay has not answered for 10 s.
- **Following it.** It moves there once the active relay has been in trouble for 8 s — the peer away, or no answer to a Register and its retry — and both sides are heard on the other relay, after asking the active relay once more: 1 s later if it answers, and if it does not, three round trips — its own, as it answered before it fell silent, or the other relay's if those are longer — at least 0.3 s and at most 1 s, or two of its own round trips if those are longer still. A peer, or an uplink of this edge's, that has just come back shows within that, and nothing moves. A refused datagram (nothing listens at the relay's port, as while a relay restarts) moves nothing: it only brings the next Register forward and keeps them every second for a minute, so a side that had media or a Register refused during the restart finds the relay again within a second of its return (a refused Register is seen with nothing to read, so this holds for a side that sends no media as well). A side that sends no media and whose 5 s keepalive stepped over a short restart has had nothing refused, and finds the relay at its next Register, up to 5 s after its return. Either way the media is back within the restart and 6 s (the table below).
- **Standing by, and failing back.** On the backup the edge keeps a socket registered on the primary for the whole stay, flagged as standing by so that the relay counts the pair as standing by rather than active. Once both sides have been heard on the primary for 60 s, and the primary passes the RTT gate (`max_rtt_failback_increase_ms`; 50 ms on a bond leg), it moves back. Its peer reads the same from the same relay and moves too, within a keepalive, and whatever either sends by either relay meanwhile is read at the other end: a failback loses nothing. The relay moved from is let go of once both sides have been heard on the primary for 80 s and 20 s have passed since the move.
- **A relay that stays silent** for 25 s is given a new socket — its name resolved again, the next resolved address tried — backing off from 1 s to 30 s between tries. One that is not the active relay is closed instead, and opened again after the same backoff while there is still a reason to.
- **One relay at two addresses.** The two answer with one relay id (each relay process has its own): the edge lets go of the second socket, takes its side back on the first, and keeps one socket while that address answers. Once it has been silent for 10 s (its path cut, say) the edge opens the other address again and moves there as soon as both sides are heard, as from any silent relay, keeping one socket there. The edge should reach both addresses from one source address. From two — an IPv4 and an IPv6 address of the relay, or two uplinks of the edge's — the relay refuses the second socket while the first carries media (a held slot is answered with nothing, which the edge cannot tell from a silence), so the edge does not learn they are one relay, and the relay raises `relay_slot_takeover_refused` for each Register of the second socket while the edge looks there for a peer that is away.

What the simulator (`src/tunnel/native_meet_sim.rs`) measures, with these timings, random path latencies and timer phases, over hundreds of runs each:

| Event | Bound |
|---|---|
| One edge's path to the primary is cut | both on the backup within 35 s |
| The path is back and stays up | both on the primary within 70 s of it, no datagram lost either way as they cross, and never within 60 s of the move away |
| An edge's uplink is out for 30–75 s | nobody moves; media back within 6 s of the uplink |
| An edge restarts while the pair is on the backup | together within 12 s if the primary is out of its reach; within 30 s if it is in reach, what the restarted edge sends delivered at once |
| A relay restarts for 1–3 s | nobody moves; media back within the restart and 6 s |
| Any path history, then a relay both reach | media through both ways within 45 s, on one relay within 110 s |
| Moves | at most twice the changes of path, plus two |
| One relay at two addresses, the path to the one in use cut | together again within 15 s of the cut, whether or not the edge had learned the two are one relay |
| Registers and Acks lost, up to two in a row, each up to 40 ms late, for an hour | nobody moves, and neither edge leaves `ready` |
| A relay restarts under a new edge and an older one | together again within 35 s of the restart, and staying so |

The 30 s of a restart: the peer that stays on the backup learns that the restarted edge has gone from there only once the backup has not heard it for 16 s, at its next Register (up to 5 s later), and then settles 8 s. A history can leave a pair crossed — each sending on a different relay, each reading the other's by its standby socket there — which delivers everything, and is put on one relay by the failback.

**Each edge applies the RTT gate to its own round trips**, so two edges can disagree. Neither fails back while the other's gate fails: an edge on the backup lets go of a primary its gate refuses, so both sides are never heard there for the minute a failback needs. A gate that turns at the last moment is the exception. An edge whose gate passes for that whole minute and fails in its last half second lets go of its socket on the primary just as its peer moves there, and what the peer sends is lost for about 30 s (16 s for the primary to stop hearing this edge, a keepalive, and the 8 s settle) until the peer comes back to the backup. No relay says yet which side stands by where, which is what would let an edge tell.

**Older relays and edges.** A relay up to v0.20.0 answers with `ready` alone (both sides were latched once; it never clears a side), which says nothing of where the peer is now. With one, a native tunnel keeps the rule of v0.117.0 without its worst trigger: it moves only once its relay has been silent for 25 s, never on a refused datagram, does not follow its peer and does not fail back. So with older relays an outage of about 20 s or more on one edge's path to its relay (the 25 s count from its last answer, which can come up to 5 s before the cut) leaves the pair on two relays for good whenever the other relay still answers that edge: it moves there once and stays, while its peer, which never lost its relay, never moves. With the edge's whole uplink out, it changes relay every 25 s while neither answers it and stays on whichever it is on when its path is back, so the pair ends apart when the outage ends while that edge is on the relay its peer is not on: about 25–45 s, 75–95 s and so on after the cut. Even a path back while the edge is on its peer's relay can end so when it is back within the last 5 s before a change is due: the change and the Register due at that moment race, and when the change wins, the edge lets go of its peer's relay just as that relay answers. Upgrading the relays is the remedy. An older backup is not stood by on, and is looked at again every 10 minutes. A relay upgraded under a running tunnel brings the full rules with its next Ack. An edge up to v0.117.0 moves after 25 s of silence or on any refused datagram, and never back. A new edge paired with one follows it wherever it goes, within 35 s of each move, but does not return to the primary without it, as the older edge never does. A relay restart can still move the older edge (the sender on its first refused datagram, the receiver if one of its Registers fell in the restart), which costs up to 35 s until the upgraded edge follows it; the pair then stays on the backup. Two older edges are split by it for good, one-way flows about half the time.

With a new primary and an older backup, a tunnel that rotates to the backup after 25 s of silence can read `ready` there while no media flows: its peer, looking for it, registered on the backup once before letting go of it, and an older relay never clears a side, so it says both are latched. On such a pair the state means only that both sides were latched there once, as it always has on an older relay.

**A relay with `require_bind_auth` that restarts** answers no Register of the tunnel's until the manager has authorized it again. The pair meets on the backup meanwhile, and returns to the primary as above once both are taken there again.

**Upgrade order.** Every manager instance, then the edges, then the relays one at a time: the order of the release that brings this. For this alone the manager may go at any time; the edges go before the relays because a relay restart under an older edge is what splits a pair, and an upgraded edge rides one out against either relay release. The manager goes before the edges for output on/off, and can go before the relays because bilbycast-manager moves a viewer-distribution relay off the shared token key only once every such relay says it keeps the old key beside its own, so it waits for them.

**Sessions.** While it looks for its peer or stands by, a native tunnel holds a session on both of its relays. Each relay caps the native sessions created from one address at its `max_connections_per_ip`, so size that for the tunnels of one site.

### What the relay tells an edge

A QUIC relay tunnel that is up is told by the relay what becomes of it, and follows with no new connection:

- **The peer left or is back.** The state goes to `waiting` and to `ready` again. The edge keeps its connection and its bind. With two relays it looks for the peer on the other one as well ([above](#redundant-relay-failover)).
- **This edge's side was removed** (the manager's `close_tunnel`, or a delete on the relay's REST API). The state goes to `down` and the edge binds again on the same connection: after 1 s, and later and later, up to 60 s, if it keeps being removed. A tunnel that is being deleted has its `delete_tunnel` by then and does not bind again, unless the manager cannot reach the edge: a relay without `require_bind_auth` then takes the bind, and the tunnel is there until it can. The manager gives up after 24 h, and an edge that comes back later keeps the tunnel until it is deleted there (the manager's `tunnel_orphan_auto_cleanup` setting, off by default, does that when the edge reconnects). Up to relay v0.20.0 a delete on the REST API also took the tunnel's bind tokens away, so on such a relay without `require_bind_auth` anyone may bind the tunnel after one, until the relay next connects to the manager.
- **A bind was refused**, at first or again. The edge raises `Tunnel bind rejected by relay`, and tries again on the next relay in the list, after 1 s doubling to 60 s once each has refused. So a relay with `require_bind_auth` on can come up ahead of the manager's authorizations (one after v0.21.0 with a manager holds such a bind for them instead, [above](#redundant-relay-failover), refusing it once its hold has run out or at once when it has no room to hold it).

Up to v0.117.0 an edge read none of this once its tunnel was up, and no refusal at all: it stayed `ready`, or `connecting`, until its connection ended or it was restarted. Any relay release tells it, so upgrading the edge is enough.

A native-UDP relay tunnel learns the same from the Ack to each of its Registers, from a relay after v0.20.0: whether the peer has been heard there in the last 16 s, for how long both sides have been, and which relay process answers. Its state is `connecting` until its relay first answers, `waiting` while the peer is not heard there or the relay does not answer (`Tunnel peer disconnected: peer not heard by relay`, or `relay not heard`), and `ready` again when both are (`Tunnel ready again`), with the QUIC tunnel's limit on how many such events come at once. An older relay says only that both sides were latched once, so with one the tunnel is `ready` from then on, as every native tunnel was up to v0.117.0. The edge registers again every 5 s whatever the relay holds, so a side the relay has cleared is latched again by its next Register. A direct tunnel's connection is its peer.

---

## Flow Configuration

Flows connect one or more inputs to zero or more outputs by reference. A flow may have multiple inputs but at most one is active (publishing to the broadcast channel) at a time. Inputs and outputs are defined as independent top-level entities in the `inputs` and `outputs` arrays; a flow references them by ID via `input_ids` and `output_ids`. An input or output can only be assigned to one flow at a time. Unassigned inputs and outputs are configured but not running.

At startup (or on create/update), `AppConfig::resolve_flow()` dereferences the IDs into a `ResolvedFlow` containing `Vec<InputDefinition>` and `Vec<OutputConfig>`. The engine only ever sees `ResolvedFlow`.

A whole config may move an input, or an address an input binds, from one running flow to another, since each config is judged as it stands. The manager's `update_config` takes the flows in turn, in start order, and where a flow's turn comes while another running flow still holds what it needs (an input of the id, or one binding an address it binds), it holds that back until the other flow has let it go at its own turn: its addition of the input, the new definition of a member re-pointed onto the address (the old one already out), and its start where it is new, turned on, or restarted for its change (off air from its stop until then). A flow whose input on air goes waits to take it off air while the member the config puts on air in its place (the one it flags `active`, else the first it lists) is held back so, or binds an address the input on air binds; its other changes run meanwhile, and an input it adds on the address of the input on air is added once that is off air, not tried before: up to 0.119.0 a new input there was, met the address bound and raised a Critical `port_conflict` before it was added again (a moved input redefined there restarted the flow, below). An assembled flow it starts (new, turned on, or restarted) also waits while an input its assembly reads of another flow is still to be added or started there, since it reads that input at its start alone. Where flows wait on each other in a cycle, each to take on air the input the next has on air (two flows trading their inputs on air, three passing them round), the one first in start order is rebuilt from the pushed config, outputs included, and the others then put on air the member the config puts there, the pointer moved with no PID-bus splice: the cycle is not broken by putting on air a standby the config does not flag. A flow waits on itself so where the member to go on air in place of its input on air binds an address that input binds, as validation judges two inputs of one config (the same protocol and port on that address or a wildcard, so an SRT caller whose `local_addr` pins that port, or a WHIP input whose `bind_addr` is that address, counts, though neither binds it as it starts: the caller binds as it dials, the WHIP input as a session opens), and the push adds it: a new input, one moved in from another flow, or a member the flow keeps whose new definition, re-pointed there, could not start beside that input. It cannot bind until that input is off air, nor that input go before something is on air, so its addition waits for the take, and the take for it. That flow too is rebuilt from the pushed config once every flow has had its turn, outputs included, with that member on air, not another member put on air in its place, and it is rebuilt before any cycle is settled: a flow waiting on it, to take on air the input on air it lets go, then takes that on in place, with no restart. The flow rebuilt to end a cycle or such a wait comes up with the member its take waited for on air even where the config flags no member `active`, and the saved config flags it. An assembled flow is never rebuilt to put a member on air, nor an input it adds on the address of its input on air held back untried: its input on air is no more than its active pointer, which moves to a member that runs, as before. Nor while flow starts are gated (resources critical under `gate_flows`), since the rebuild's start would be refused: the addition is not held back untried but tried (a moved input once its flow lets it go) and refused `input_resource_critical`, and another member the flow keeps goes on air in place of the input on air, as up to 0.119.0, whether the gate was on at the flow's turn or came on after it; a flow with no other member, or whose kept member is the one re-pointed there, is still restarted, as up to 0.119.0, a start the gate refuses. So the input runs on the flow taking it on, whichever of the two the config lists first. Up to 0.119.0 a new input on the address of the input on air joined passive while another member the flow kept went on air in its place, with no restart, an SRT caller or WHIP input pinned there was put on air with no restart, and a flow with no other member was restarted, coming back with nothing on air where the config flagged nothing; this rule costs a flow keeping another member a rebuild, its outputs restarting. A member the flow keeps, re-pointed there, still meets the address bound when its new definition is first started, raising a Critical `port_conflict` and a Warning that it was dropped from the running flow, as up to 0.119.0, before the rebuild puts it on air. On a flow that is not assembled the push's `active` flags are first held to what that flow has on air: the first input it lists that it also listed before the push, and that was flagged `active` then, is the one flagged, whatever the push flags. An input it takes on from another flow, where it was on air, or from no flow (an input's `active` defaults to true) is never that input, so beside the flow's own input on air it joins passive; a flow with no such input (its input on air going, or nothing activated yet) takes the push's flags. A moved input whose definition the push also changes (its settings, name or group) is added to the flow taking it on with its new definition, as any input that flow takes on, with no restart, save where the flow waits on itself so (above). Up to 0.119.0 the first input the flow listed that was flagged `active` before the push, in any flow or in none, was the one held: one moved in from another flow where it was on air, or of no flow, ahead of the flow's own input on air was saved active and the flow's own passive while the flow kept its own on air, and the flow's next restart put the moved input on air. And a moved input whose definition changed restarted the flow taking it on, which then came back with that input on air where it had been flagged `active` before the push (on air in the flow giving it up, or of no flow, `active` defaulting to true) and was listed ahead of the flow's own, and also where the push took the flow's own input on air away and flagged the moved input: with no input the flow listed flagged `active` before the push, the push's flags stood, and the moved input went on air though it had been passive. An address another flow's output, not an input, still binds is not waited for: the input meets it bound (`port_conflict`) and, as before, is dropped from the running flow with a Warning. Where a flow could not let go (its rebuild could not be resolved, a Critical), what waited on it raises a Warning `input_held_by_another_flow`: an addition is left not running, though the saved config lists it, and a start is made anyway. Up to 0.119.0 the flow listed first took the input on while the other still ran it: a port-binding input ran on neither flow, and one binding nothing (an SRT caller) ran but was missing from the node's input registry, the push acking success either way (edge#244). `update_flow` reconciles one flow and holds nothing back.

```json
{
  "id": "main-feed",
  "name": "Main Program Feed",
  "enabled": true,
  "input_ids": ["rtp-in"],
  "output_ids": ["rtp-local", "srt-remote", "twitch-out"]
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `id` | string | Yes | - | Unique identifier. Cannot be empty. Must be unique across all flows. |
| `name` | string | Yes | - | Human-readable display name. Cannot be empty. |
| `enabled` | boolean | No | `true` | Whether to auto-start this flow on startup or creation. |
| `media_analysis` | boolean | No | `true` | Enable media content analysis (codec, resolution, frame rate detection). |
| `thumbnail` | boolean | No | `true` | Enable thumbnail generation (in-process via libavcodec; no external ffmpeg required). |
| `thumbnail_program_number` | integer | No | `null` | When the input is an MPTS, render the thumbnail from this MPEG-TS program only. `null` uses the first program found. Must be `> 0` if set. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `thumbnail_interval_secs` | integer | No | `null` (= 5 s) | Thumbnail capture cadence. Validated 1–60 s. Freeze detection is deliberately *not* sped up with it — it samples on a fixed 5 s floor, so a fast cadence doesn't read a healthy feed as frozen. |
| `bandwidth_limit` | object | No | `null` | Per-flow bandwidth monitoring (RP 2129). See [Bandwidth Limit](#bandwidth-limit). |
| `flow_group_id` | string | No | `null` | ST 2110 essence-bundle membership. See [Flow groups (essence bundles)](#flow-groups-essence-bundles). |
| `clock_domain` | integer | No | `null` | PTP clock domain (IEEE 1588), 0–127, scoping ST 2110 sync monitoring for this flow. Inherits from the flow group when set there. |
| `input_ids` | array of strings | No | `[]` | IDs of inputs from the top-level `inputs` array. Each referenced input must exist and must not already be assigned to another flow. At most one input may be active at a time. Can be empty (output-only flow). |
| `output_ids` | array of strings | No | `[]` | IDs of outputs from the top-level `outputs` array. Each referenced output must exist and must not already be assigned to another flow. Can be empty (input-only flow). |
| `assembly` | object | No | `null` | Optional PID-bus assembly block. `null` (or `"kind": "passthrough"`) = legacy passthrough. Set `"kind": "spts"` / `"mpts"` to build a fresh TS from elementary streams pulled off any of the flow's inputs. See [Flow Assembly (PID bus)](#flow-assembly-pid-bus--spts--mpts-from-n-inputs). |
| `content_analysis` | object | No | `null` | In-depth content analysis (lite / audio_full / video_full tiers). See [Content Analysis (in-depth)](#content-analysis-in-depth). |
| `recording` | object | No | `null` | Continuous replay recording to disk. See [Recording (flow attribute)](#recording-flow-attribute). |
| `master_clock` | object | No | `null` (= `kind: "auto"`) | Per-flow master-clock override: `kind`, `lipsync_offset_90k`, `pll_lock_timeout_s`, `pll_lock_jitter_us`. Left unset the kind is auto-selected from the flow's role. See [`clocking.md`](clocking.md). |
| `bandwidth_profile` | string | No | auto | Per-flow broadcast-channel capacity tier. `"standard"` (16 384 slots / ~21 MB) handles TS-contribution up to ~500 Mbps; `"high_bitrate"` (32 768 / ~43 MB) for 500 Mbps – 3 Gbps compressed; `"uncompressed"` (65 536 / ~86 MB) for ST 2110-20/-23 + MXL video. Omit to auto-derive from inputs (ST 2110-20/-23 / MXL video → uncompressed, everything else → standard). Operators override only when auto picks too low a tier for an unusually-high-bitrate compressed source. |

### Multi-Input Flows and Seamless Switching

A flow can reference multiple inputs via `input_ids`. All inputs run simultaneously ("warm passive") — they maintain their connections and stats even while not active. At most one input is active (publishing to the broadcast channel) at a time. Switch the active input via `POST /api/v1/flows/{flow_id}/activate-input` with `{ "input_id": "..." }`.

**TS continuity fixer:** When switching between inputs, bilbycast automatically ensures clean MPEG-TS transitions for downstream receivers:

- **CC passes through** — the new input's CCs give one jump per PID; loss on the new input still shows. The new input's original CC values pass through, creating a natural CC jump that receivers detect as "packet loss" — they flush PES buffers and resync on the next PES start (PUSI=1). The fixer never rewrites a CC, so every later gap on the output, and in the flow's TR 101 290 `cc_errors`, is real loss. (Until edge#214 it renumbered every CC after the first switch or source PCR jump, for the rest of the flow, which hid that loss.)
- **Per-input PSI caching** — Each input maintains its own PAT/PMT cache independently. On switch, the *new* input's cached PSI is injected immediately so receivers can re-acquire the stream structure without waiting for the next natural PAT/PMT cycle. It goes out in the framing of the input's first datagram, which follows it: on an RTP-framed input, as RTP datagrams of up to six TS packets under that input's SSRC, payload type and timestamp, numbered up to the sequence number before its first datagram's (numbers of the input's own datagrams that never left the flow while it was passive). Until 2026-10 it went out as raw TS whatever the input's framing — the first datagram of the new input on an RTP-framed flow, which an SRT receiver connecting or reconnecting then took to settle its framing on, dropping every RTP datagram after it.
- **One framing per flow** — A flow's broadcast carries one TS framing, the framing of the first media datagram the fixer forwards: RTP-wrapped or raw TS. A multi-input flow switching between an RTP-framed input and a raw-TS one (an RTP/UDP or RTP-over-SRT contribution with a media-player slate, say) converts the input in the other framing, once, for every output: on a raw-TS flow an RTP datagram loses its RTP header; on an RTP-framed flow a raw-TS datagram is wrapped in the flow's own RTP header — an SSRC and sequence numbers of the flow's own, one datagram to each item of up to seven TS packets (a longer item in sevens), the 1328-byte datagram an RTP output builds from raw TS. An RTP output re-cuts the flow's TS into seven-packet datagrams of its own, so a raw-TS input goes out in uniform datagrams with full FEC whatever its item sizes, and so do the PAT and PMT a Take injects and a slate's loop-splice remainders; an SRT output cuts each into six packets and one to fit its 1316-byte live message, numbering the stream itself from then on (see [SRT Output](#srt-output)). That SSRC changes at the Take, as it does between any two RTP inputs, and is never interleaved with an input's. A flow whose inputs share one framing converts nothing. The framing is settled again when the flow restarts, and when an input's removal leaves no input of the flow in it — an RTP input replaced in place by a raw-TS one goes out raw TS from then on. Until 2026-10 such a flow published each input in its own framing, and an SRT output, which passes framing through, carried both on one connection. (Until 2026-10-31 a raw-TS item went out as six packets and one, so an RTP output, which re-wrapped datagram for datagram until 2026-11, sent the two sizes alternately, which left its FEC groups unprotected; and the framing held for the flow's life, so an in-place replacement went on out in the old input's framing.)
- **DI on every program's clock** — The first PCR of the new input carries the `discontinuity_indicator`, and so does the first PCR after the cut on every other PCR PID the input's cached PMTs name: each program of an MPTS has a clock of its own. Until 2026-10 only the first PCR of any program took it, and the source-discontinuity watcher then stamped the other programs' DI a PCR late. A switch the fixer's queue is too full to take goes with the input's next packet instead, so its PSI and DI are not lost with the packet.
- **PSI version bump (monotonic counter)** — Injected PAT/PMT packets have their `version_number` rewritten in place (with CRC32 recalculated) from a per-fixer monotonic counter that advances on every switch — not from `cached_version + 1`. This is essential for the common `A → B → A` case: every ffmpeg / srt-live-transmit / camera-SDK-generated stream carries natural `version_number = 0`, so a naive `+1` bumps *every* input's phantom to `version = 1`, and after a round-trip the second phantom looks identical to the first. Receivers (notably ffplay) then treat it as "already seen, don't re-parse" and keep their audio decoder pointed at the wrong input's format. The monotonic counter guarantees consecutive switches always produce a strictly-different version, forcing re-parse every time; it advances even on switches to inputs with no cached PSI, so the next real switch still gets a fresh stamp. Wraps at 32 — consecutive switches remain distinct — and a stamp skips every version a PAT or PMT last went out with, so the first switch never stamps the version downstream already holds. After a switch the new input's own PAT and PMT go out with the same stamp, so each switch is one version change downstream rather than two (edge#212: the second used to cost a second decoder flush in every TS demuxer downstream, the CMAF, display and SDI outputs included, and a second PMT parse in an IRD); a table the source itself changes after the switch takes a fresh version, and a PMT over 183 bytes, which spans packets, a section whose CRC fails, or one announcing the table the source will apply next (`current_next_indicator` 0), goes out at its own version. No stamp takes a version an announced table went out with, a switch injects only tables in force, and an announced PAT does not move the PMT PIDs the fixer restamps. Nothing is restamped before a flow's first switch. Where one edge feeds another, upgrade the upstream edge first.
- **Force IDR on ingress re-encoder** — When the target input has `video_encode` (ingress transcoding), the forwarder asks its libx264 / libx265 / NVENC encoder to emit an IDR on the first post-switch frame. This keeps switch-visible latency at one to two frames even when the ingress pipeline re-encodes — without it the receiver would wait up to a full GOP (default 2 s at 30 fps) for the next natural keyframe. Passthrough inputs have no encoder to signal and are unaffected.
- **NULL-PID keepalive during dead-input periods** — When the active input has no packets for 250 ms (typical when the operator has switched to an RTP bind with nothing feeding it, an SRT caller to an unreachable host, etc.), the forwarder emits a single 1316-byte UDP datagram of seven NULL-PID (0x1FFF) TS packets — only for an input that carries TS: a PCM or ANC input (ST 2110-30/-31/-40, `rtp_audio`, MXL audio without `audio_encode`) gets none, since TS NULL packets are nothing its outputs can take (until 2026-10 they were handed one every 250 ms). Receivers are required by spec to drop NULL packets; the keepalive exists purely to keep UDP sockets and decoder state alive across the gap — a 3 s+ silence on the output can otherwise push downstream receivers into EOF / timeout state that real data resumption cannot recover. The keepalive is raw TS whatever the input's framing, so an SRT output, which keeps each packet's framing, sends it only once its media has gone out raw TS (see [SRT Output](#srt-output)); the UDP, RIST and bonded outputs strip RTP headers, so they send raw TS whatever arrives, and the RTP output sends everything RTP-framed.
- **Immediate forwarding** — All packets (video, audio, data) are forwarded immediately after a switch. **Fully format-agnostic**: inputs can use any codec, container, or transport — H.264, H.265/HEVC, JPEG XS, JPEG 2000, uncompressed video, SMPTE ST 2110-30/-31/-40 (PCM, AES3, ancillary), AAC, HE-AAC, Opus, MP2, AC-3, LPCM, SMPTE 302M, or any future format. Inputs do not need to match each other in codec, resolution, frame rate, sample rate, channel count, or stream structure. For non-TS transports (raw ST 2110-30/-31/-40 RTP, `rtp_audio`, MXL audio without `audio_encode` — every input `is_ts_carrier()` says is not TS), the switch mechanism works identically and the payload goes out byte for byte: the fixer reads nothing of it, caches no PSI from it, and a source discontinuity reported while it is on air arms nothing. A flow whose inputs carry no TS runs no source-discontinuity watcher at all. Until 2026-10 the fixer read such a payload like TS: while a DI was pending, a 188-byte stride that happened to start 0x47 and parse as a PCR had its discontinuity-indicator bit set, and the watcher raised discontinuity events on the noise. Receivers see the new feed within one to two frames for both passthrough and ingress-transcoded inputs.

This is fully automatic — no configuration required. The fixer passes every packet unchanged except the PCR that takes a DI (a switch's, or one the source-discontinuity watcher arms after a PCR step over 500 ms) and, after a switch, the active input's own PAT / PMT (restamped with the switch's version, above), so it adds no overhead to a flow that uses a single input. The watcher arms none for a jumped PCR that already carries DI — the muxer-mode clock rewriter stamps one on a jump it sees, the fixer on a switch's first PCR — since a second DI one PCR later would announce the same time base twice (until 2026-10 it did, failing gate 10's one event per DI after every source jump in muxer mode, and after every Take between `passthrough_clock` or bonded inputs on different epochs).

**Example: dual-input flow with primary/backup**

```json
{
  "inputs": [
    { "id": "primary-srt", "name": "Primary SRT Feed", "type": "srt", "mode": "listener", "local_addr": "0.0.0.0:9000", "active": true },
    { "id": "backup-srt", "name": "Backup SRT Feed", "type": "srt", "mode": "listener", "local_addr": "0.0.0.0:9001", "active": false }
  ],
  "outputs": [
    { "id": "rtp-out", "name": "RTP Distribution", "type": "rtp", "dest_addr": "239.1.1.1:5000" }
  ],
  "flows": [
    { "id": "main-feed", "name": "Main Program", "input_ids": ["primary-srt", "backup-srt"], "output_ids": ["rtp-out"] }
  ]
}
```

Switch to the backup input:
```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/activate-input \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ "input_id": "backup-srt" }'
```

### Bandwidth Limit

Optional per-flow bandwidth monitoring for SMPTE RP 2129 trust boundary enforcement. Monitors the flow's input bitrate and takes action when it exceeds the configured limit for the grace period. Works with all input types (RTP, UDP, SRT, RTMP, RTSP, WebRTC).

```json
{
  "bandwidth_limit": {
    "max_bitrate_mbps": 25.0,
    "action": "alarm",
    "grace_period_secs": 5
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `max_bitrate_mbps` | float | Yes | - | Expected maximum bitrate in Mbps. Must be positive and at most 10000 (10 Gbps). |
| `action` | string | Yes | - | `"alarm"`: raise warning event + flag on dashboard. `"block"`: drop all packets until bandwidth normalizes. |
| `grace_period_secs` | integer | No | `5` | Seconds the bitrate must continuously exceed the limit before triggering (1-60). |

**Alarm action:** Emits a warning event and flags the flow on the dashboard. The flow continues operating. An info event is emitted when bitrate returns to normal.

**Block action:** Gates the flow — drops all incoming packets while bandwidth exceeds the limit. The flow stays alive and automatically resumes when bandwidth normalizes via a probe-and-check mechanism. Blocked packets are counted in `packets_filtered`.

> **Note:** This is distinct from `max_bitrate_mbps` on RTP input, which is a hard token-bucket rate limiter that drops excess packets immediately. `bandwidth_limit` monitors aggregate flow bitrate over time with a grace period and configurable response actions.

---

## Per-NIC Interface Binding

Every UDP-based input and output (UDP, RTP, SRT, RIST, ST 2110-20/-23/-30/-31/-40, RTP-audio) — plus the 2022-7 redundancy legs and SRT bonding endpoints — accepts an optional `interface_binding` block that pins the underlying socket to a specific physical NIC.

```json
"interface_binding": { "name": "eno4", "strict": false }
```

Two release tiers, picked by `strict`:

| Tier | What it does | When to use | Cap requirement |
|---|---|---|---|
| **Loose** (`strict: false`, default) | Resolves `name` to the NIC's primary IPv4 and uses it as the socket source IP — same effect as setting `interface_addr` today, but operator-friendly NIC-name input. The kernel still consults the routing table; if the table says the destination should leave a different NIC, it does. | Most operators. Multi-homed hosts where a stable source IP per stream is enough. | None. |
| **Strict** (`strict: true`) | Additionally calls `setsockopt(SO_BINDTODEVICE, name)`. The kernel refuses to send the packet on any other NIC, regardless of routing-table preference. Inputs only deliver packets that arrived on the named NIC. | Genuine link-level isolation. 2022-7 over diverse paths. Multi-tenant NIC isolation. Compliance ("this stream MUST egress on the broadcast LAN"). | `CAP_NET_RAW` — opt in via `packaging/strict-binding.conf`. |

`name` must match an interface on the host (validated against `HealthPayload.network_interfaces`; manager UI populates the picker dropdown from the same list). The Linux `IFNAMSIZ` constraint applies: 1–15 bytes, alphanumeric + `._-`.

Coexists with the legacy `interface_addr` / `bind_addr` / `local_addr` fields. Precedence: `interface_binding` wins when both are set; the legacy fields stay for backward compatibility. **Exception — SRT and RIST surfaces (including SRT bonding endpoints): an explicit address wins** — `local_addr`, or on a RIST input a `bind_addr` with a specific IP — and the NIC is consulted only when it is unset (`srt_local_addr_from_binding`). No event is raised when both are set: `interface_binding_legacy_addr_ignored` was never implemented (see [`events-and-alarms.md`](events-and-alarms.md#per-nic-interface-binding)).

**Capability advertisement:**

- `interface-binding` — present from this release on. Signals the new field is honoured.
- `interface-binding-strict` — present only when the startup `SO_BINDTODEVICE` probe succeeds. Edges without `CAP_NET_RAW` refuse `strict: true` at bind time: on a UDP or RTP input that is a Critical `bind_failed` event whose `error` names the capability. Manager UI hides the strict toggle until the capability appears.

**Per-leg + per-endpoint:**

```json
{
  "type": "rtp",
  "bind_addr": "239.1.1.1:5000",
  "interface_binding": { "name": "eno3" },           // Red leg → NIC 1
  "redundancy": {
    "bind_addr": "239.2.2.2:5000",
    "interface_binding": { "name": "eno4" }          // Blue leg → NIC 2
  }
}
```

Same shape on `RtpOutputConfig.redundancy`, `SrtRedundancyConfig`, `RistInputRedundancyConfig`, `RistOutputRedundancyConfig`, and per-`SrtBondingEndpoint`. SRT bonding members can pin different NICs:

```json
"bonding": {
  "mode": "broadcast",
  "endpoints": [
    { "addr": "203.0.113.10:9000", "interface_binding": { "name": "eno3" } },
    { "addr": "203.0.113.20:9000", "interface_binding": { "name": "eno4" } }
  ]
}
```

**Phase 1 scope:** UDP-based protocols only. SRT/RIST/SRT-bonding currently support **loose** mode only (the binding's NIC IP is used as the source when `local_addr` is unset — for an SRT bonding member it is resolved again on every connect and member re-add); strict mode on those surfaces is rejected at validation with `srt_strict_binding_unsupported` until `bilbycast-libsrt-rs` and `librist` plumb `SRTO_BINDTODEVICE`. UDP/RTP/ST 2110 outputs and inputs honour both tiers today.

**Granting strict mode:**

```bash
sudo install -m 0644 /opt/bilbycast/edge/current/packaging/strict-binding.conf \
    /etc/systemd/system/bilbycast-edge.service.d/strict-binding.conf
sudo systemctl daemon-reload && sudo systemctl restart bilbycast-edge
```

`CAP_NET_RAW` also enables raw socket creation and packet forging — see [`docs/security.md`](security.md) for the threat-model rationale. Plants that don't need kernel-enforced NIC pinning should leave the default zero-cap unit alone.

**Failure-mode events:**

| `error_code` | Severity | Trigger |
|---|---|---|
| `interface_not_found` | Critical | A RIST input's `name` doesn't match any enumerated NIC at bind time. On a UDP or RTP input the same refusal is a `bind_failed`. |
| `interface_binding_strict_denied` | — | **Never implemented** — nothing emits it (see [`events-and-alarms.md`](events-and-alarms.md#per-nic-interface-binding)). A strict pin the host refuses is a Critical `bind_failed` on a UDP or RTP input. |
| `interface_binding_legacy_addr_ignored` | — | **Never implemented** — nothing emits it (see [`events-and-alarms.md`](events-and-alarms.md#per-nic-interface-binding)). Setting both `interface_binding` and a legacy address raises no event. |
| `srt_strict_binding_unsupported` | Critical | `strict: true` on an SRT/RIST surface (Phase 1 limitation). |

## Input Types

Each entry in the top-level `inputs` array is an `InputDefinition` with `id`, `name`, and the protocol-specific fields flattened in (enum-tagged by `type`). Inputs are independent top-level entities that exist whether or not they are assigned to a flow. They are managed via REST at `/api/v1/inputs` (CRUD) and via manager WebSocket commands.

An input `id` may not start with `hitless:`, the prefix of the PID-bus keys Hitless slots' mergers publish onto (`hitless:{flow_id}:{generation}:slot_{out_pid}_{n}`): `POST /api/v1/inputs`, the WS `create_input` and an `add_input` of a new input refuse it (`input_id_reserved`). A whole config that already holds one — at load, on `POST /api/v1/config/reload` or `PUT /api/v1/config`, or in a manager `update_config` push — keeps it, with a Warning `config` event naming the input; it runs as any input does, a merger's key being told by its whole shape and PID 0.

Every input also carries `active` (boolean, default `true`) and `group`
(string, max 64 chars, default `null` — free-form tag for UI grouping). At most
one input per flow is active — the rest run warm-passive — and the switch is
`POST /api/v1/flows/{flow_id}/activate-input`, never a config edit: a
whole-config push holds `active` to whatever each flow already has on air.

The `type` discriminator field selects the input variant. The full set is
`rtp`, `udp`, `srt`, `rist`, `rtmp`, `rtsp`, `webrtc`, `whep`, `bonded`,
`test_pattern`, `media_player`, `replay`, `rtp_audio`, `st2110_20`,
`st2110_23`, `st2110_30`, `st2110_31`, `st2110_40`, `sdi`, `mosaic`, and
`mxl_video` / `mxl_audio` / `mxl_anc`.

Almost all of them **parse on every build**, including `sdi` and the three
`mxl_*` types, so a config round-trips unchanged on a binary that cannot run
it — the refusal comes at input start, with an event naming the missing
feature. `mosaic` is the one exception: it is compiled out of the schema
entirely without the `multiviewer` Cargo feature, so such a build rejects the
type at parse time. See each type's own section for its build requirements.

### RTP Input

Receives RTP-wrapped MPEG-TS packets (SMPTE ST 2022-2). Requires valid RTP v2 headers. Supports unicast, multicast, IPv4, and IPv6. For raw TS without RTP headers, use the UDP input type.

```json
{
  "type": "rtp",
  "bind_addr": "239.1.1.1:5000",
  "interface_addr": "192.168.1.100",
  "source_addr": "10.0.0.5",
  "fec_decode": {
    "columns": 8,
    "rows": 8
  },
  "allowed_sources": ["10.0.0.1"],
  "allowed_payload_types": [33],
  "max_bitrate_mbps": 100.0,
  "tr07_mode": true
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rtp"`. |
| `bind_addr` | string | Yes | - | Local socket address to bind (`ip:port`). For multicast, use the group address (e.g., `"239.1.1.1:5000"`). For unicast, use `"0.0.0.0:5000"`. IPv6: `"[::]:5000"` or `"[ff7e::1]:5000"`. |
| `external_address` | string | No | `null` | Public `host:port` this listener is reachable on from outside (a firewall port-forward). **Hint to the manager UI only** — the edge binds `bind_addr` and ignores this semantically; the manager's topology matcher uses it so cross-NAT links draw correctly. |
| `interface_addr` | string | No | `null` | Network interface IP for multicast group join. Required for multicast on multi-homed hosts. Must be the same address family as `bind_addr`. |
| `source_addr` | string | No | `null` | Source-specific multicast (SSM, RFC 3678) source address. When set, the kernel uses an `(S,G)` join instead of an `(*,G)` join — only packets from this exact source reach the socket. See [SSM vs ASM](#source-specific-multicast-ssm-vs-any-source-multicast-asm) below. |
| `fec_decode` | object | No | `null` | SMPTE 2022-1 FEC decode parameters. See [FEC Configuration](#smpte-2022-1-fec-configuration). |
| `tr07_mode` | boolean | No | `null` | Enable VSF TR-07 mode to detect and report JPEG XS streams in the transport stream. |
| `allowed_sources` | array of strings | No | `null` | Source IP allow-list (RP 2129 C5). Only RTP packets from these source IPs are accepted. Each entry must be a valid IP address. When `null`, all sources are allowed. |
| `allowed_payload_types` | array of integers | No | `null` | RTP payload type allow-list (RP 2129 U4). Only packets with these PT values (0-127) are accepted. When `null`, all payload types are allowed. |
| `max_bitrate_mbps` | float | No | `null` | Maximum ingress bitrate in megabits per second (RP 2129 C7). Excess packets are dropped. Must be positive. When `null`, no rate limiting is applied. |
| `ingress_delay_ms` | integer | No | `null` | Fixed ingress delay line, 0–1000 ms. Packets are held per-input and released at `recv_time + ingress_delay_ms`, *before* fan-out, so every downstream consumer shares one constant-shifted timeline. It is a **deterministic-alignment / cross-device-sync** tool — the input-side counterpart to the per-output `delay` in `fixed` mode — and reproduces inter-arrival spacing exactly, so it does **not** remove network jitter; use `ingress_dejitter_ms` for that (de-jitter supersedes this when both are set on the same input, and logs that it did). Accepts the legacy name `ingress_smoothing_ms` as a serde alias. `null` or `0` disables. |
| `ingress_dejitter_ms` | integer | No | node `tuning.ingress_dejitter_ms`, else off | Ingress **de-jitter** buffer setpoint, in ms of content. Packets are buffered and released paced at the recovered source rate (a leaky bucket trimmed ±5 % by the buffer-fill error, with a hard residence-cap shed), so every downstream consumer sees a smooth cadence regardless of network packet-delay variation. Range 20–2000. On a SMPTE 2022-7 dual-leg input it runs *after* the hitless merger, re-pacing the merger's bursty seq-ordered drain. Supersedes `ingress_delay_ms`, which is a pure delay line and *preserves* jitter. |
| `ingress_residence_ms` | integer | No | node `tuning.ingress_residence_ms`, else `max(4 × setpoint, 250)` ms | Hard-shed residence cap for this input's de-jitter buffer. A packet older than this is shed rather than released late, which is what bounds ingress latency when a burst or a source-rate offset exceeds the servo's ±5 % authority. Range `ingress_dejitter_ms + 40` .. `5000`. **Refused without `ingress_dejitter_ms` on the same input** — see the validation rules below. |
| `redundancy` | object | No | `null` | SMPTE 2022-7 second leg; the parent `bind_addr` is leg 1. `{ "bind_addr": "...", "interface_addr": ..., "source_addr": ..., "interface_binding": ..., "path_differential_ms": ... }` — leg 2's local socket, its multicast join interface and SSM source as on the parent (each leg has its own `source_addr`, see [SSM](#source-specific-multicast-ssm-vs-any-source-multicast-asm) below), and its NIC pin. Both legs feed one merger keyed on the RTP sequence number; `fec_decode` runs on each leg ahead of it. **`path_differential_ms`** (5–2000 ms, unset by default): unset, each sequence number is forwarded as it first arrives, so a leg that runs ahead of the other with a hole has the other's fills follow newer packets; set, every packet is held that long from its first arrival on either leg and released in sequence order, so the later leg fills what the earlier lost as long as its copy arrives within the hold. Set it above the legs' path-delay difference, with headroom; the input then runs that much later, constantly, and the hold keeps at most 12 000 packets. The buffered merger's stats appear on the input as `buffered_hitless` ([api-reference](api-reference.md)), and it raises the `redundancy_leg_dropped` / `redundancy_leg_recovered` / `redundancy_both_legs_down` and `redundancy_ssrc_mismatch` events. The same field on an [SRT input pair](#smpte-2022-7-srt-redundancy) holds its legs the same way. |
| `program_number` | integer | No | `null` | Ingress MPTS → SPTS filter: only this program's packets are published, its PAT rewritten single-program, so no output of the flow sees the others. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `pid_map` | object | No | `null` | Mechanical ingress PID remap, applied after any re-encode (`audio_encode` / `video_encode`), the program filter and `pid_overrides`, so its keys are the PIDs those leave, and before the clock rewriter. Keys and values in `0x0010..=0x1FFE`; PIDs not listed pass through. Same shape as the output-side [`pid_map`](#ts-output-pid-remapping-pid_map). |
| `pid_overrides` | object | No | `null` | Per-program PID pinning for the elementary streams this input re-encodes, so a downstream decoder keeps its PIDs across switches between transcoded sources. See [Per-program PID pinning](#per-program-pid-pinning-pid_overrides). |
| `audio_encode` / `transcode` / `video_encode` | object | No | `null` | Optional ingress re-encode, before fan-out: the audio ES re-encoded (`aac_lc`, `he_aac_v1`, `he_aac_v2`, `mp2`, `ac3`), `transcode` converting channels / rate / bit depth on the way, and the video re-encoded on a backend this build carries. The same blocks as on a TS output — see [the `audio_encode` block](#the-audio_encode-block-phase-b) and [`transcoding.md`](transcoding.md). This, `program_number`, `pid_map` and `pid_overrides` each rewrite the stream, so the input's packets lose the RTP sequence number a seq-aware Hitless slot merges on, and such a slot refuses the input as a leg. |
| `interface_binding` | object | No | `null` | Pin leg 1 to a physical NIC: `{ "name": "eno3", "strict": false }`. Wins over `interface_addr` when both are set; leg 2 takes its own under `redundancy`. See [Per-NIC Interface Binding](#per-nic-interface-binding). |
| `passthrough_clock` | boolean | No | `false` | Opt **out** of muxer-mode PCR + PES PTS/DTS regeneration. The default (`false`) regenerates PCR and PES PTS/DTS against the flow's master clock — the industry-standard remux model (Sencore RMX, Cobalt 9970-MX, Cisco D9036 mux mode). `true` emits the source's PCR/PTS bytes unchanged: relay / transparent-forwarder behaviour, which also inherits the source's clock jitter and discontinuities at the receiver. Carried by every TS-bearing input type — `rtp`, `udp`, `srt`, `rist`, `rtmp`, `rtsp`, `media_player` and `replay`. **Required (`true`, or a `bonded` input) on every input of a flow using [epoch-locked egress](#epoch-locked-egress-cross-node-alignment)**, so alignment and PCR/PTS regeneration are mutually exclusive. Full rationale in [`clocking.md`](clocking.md). |

**Validation rules:**
- `bind_addr` must be a valid `ip:port` socket address.
- `interface_addr` must be a valid IP address (no port) in the same address family as `bind_addr`.
- `source_addr` is only valid when `bind_addr` is multicast, must be a unicast IP, and must share the address family of `bind_addr`.
- `allowed_payload_types` values must be 0-127.
- `max_bitrate_mbps` must be positive and at most 10 000.
- `program_number` must be `> 0` (0 is the NIT).
- `pid_map`: at most 256 entries, every key and value in `0x0010..=0x1FFE`, no PID mapped to itself and no target used twice.
- `pid_overrides`: every PID in `0x0010..=0x1FFE`, and within a program the PMT, video and audio PIDs differ (the PCR PID may share the video or audio one, not the PMT's). With `audio_encode` or `video_encode` it may name one program only.
- `audio_encode.codec` must be one of `aac_lc`, `he_aac_v1`, `he_aac_v2`, `mp2`, `ac3`; a `video_encode.codec` whose backend this build does not carry is refused.
- `interface_binding.name` must be 1–15 bytes of letters, digits, `.`, `_` and `-` (the kernel's `IFNAMSIZ`), as must `redundancy.interface_binding.name`.
- `redundancy.bind_addr` must be a valid `ip:port` in the same address family as `bind_addr`; `redundancy.interface_addr` a valid IP in leg 2's family; `redundancy.source_addr` follows the `source_addr` rules against leg 2's `bind_addr`.
- `redundancy.path_differential_ms` must be 5–2000 ms.
- `ingress_dejitter_ms` must be 20–2000 ms.
- `ingress_residence_ms` is **rejected unless the same input also sets `ingress_dejitter_ms`** — it caps how long a packet may sit in the de-jitter buffer, and without a buffer there is nothing to cap, so accepting it would be a silent no-op.
- `ingress_residence_ms` must be within `ingress_dejitter_ms + 40` .. `5000` ms. The floor is the setpoint plus 40 ms because a cap at or below the setpoint would shed the very buffer the setpoint asks the servo to hold.

### UDP Input

Receives raw UDP datagrams without requiring RTP headers. Suitable for raw MPEG-TS over UDP from OBS, ffmpeg (`-f mpegts udp://`), srt-live-transmit, VLC, or any source that sends plain TS.

```json
{
  "type": "udp",
  "bind_addr": "0.0.0.0:5000",
  "interface_addr": "192.168.1.100",
  "source_addr": "10.0.0.5"
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"udp"`. |
| `bind_addr` | string | Yes | - | Local socket address to bind (`ip:port`). For multicast, use the group address. |
| `external_address` | string | No | `null` | Public `host:port` this listener is reachable on from outside (a firewall port-forward). **Hint to the manager UI only** — the edge binds `bind_addr` and ignores this semantically; the manager's topology matcher uses it so cross-NAT links draw correctly. |
| `interface_addr` | string | No | `null` | Network interface IP for multicast group join. Must be the same address family as `bind_addr`. |
| `source_addr` | string | No | `null` | SSM source address — see [RTP Input](#rtp-input) above. |
| `ingress_delay_ms` | integer | No | `null` | Fixed ingress delay line, 0–1000 ms — a pure delay that preserves jitter rather than removing it. See [RTP Input](#rtp-input) above. |
| `ingress_dejitter_ms` | integer | No | node `tuning.ingress_dejitter_ms`, else off | Ingress de-jitter buffer setpoint, in ms of content (20–2000). Same servo as the RTP input — see [RTP Input](#rtp-input) above. |
| `ingress_residence_ms` | integer | No | node `tuning.ingress_residence_ms`, else `max(4 × setpoint, 250)` ms | Hard-shed residence cap for this input's de-jitter buffer. Range `ingress_dejitter_ms + 40` .. `5000`. **Refused without `ingress_dejitter_ms` on the same input.** See [RTP Input](#rtp-input) above. |
| `passthrough_clock` | boolean | No | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration — see [RTP Input](#rtp-input) above. |

**Validation rules:**
- `bind_addr` must be a valid `ip:port` socket address.
- `interface_addr` must be a valid IP address in the same address family as `bind_addr`.
- `source_addr` rules: see [RTP Input](#rtp-input) above.
- `ingress_dejitter_ms` must be 20–2000 ms.
- `ingress_residence_ms` is **rejected unless the same input also sets `ingress_dejitter_ms`** (there is no de-jitter buffer to cap, so it would be a silent no-op), and must be within `ingress_dejitter_ms + 40` .. `5000` ms.

### Source-Specific Multicast (SSM) vs Any-Source Multicast (ASM)

Multicast inputs default to **ASM** (`(*,G)`) — the kernel joins the group and accepts traffic from any source on that group address. This requires PIM-RP (Rendezvous Point) routing infrastructure and offers no per-source filtering.

Setting `source_addr` switches the join to **SSM** (`(S,G)`, RFC 3678). Benefits:

- **Skips PIM-RP** — SSM joins flow directly toward the source via PIM-SSM (no rendezvous tree).
- **Per-source filtering at the kernel** — packets from any other source on the same group are dropped before reaching userspace.
- **Required by many ST 2110 / ST 2059 broadcast plants** — production routers commonly require `(S,G)` joins for guaranteed traffic isolation.

SSM works on any multicast group; the kernel doesn't enforce the IANA SSM ranges (232.0.0.0/8 for IPv4, ff3x::/32 for IPv6). The IPv6 SSM join uses `MCAST_JOIN_SOURCE_GROUP` (Linux + macOS only — other targets fail with a clear error).

Through v0.119.0 an IPv4 SSM join passed the group and the source the wrong way round: the kernel refused it and the input did not start. IPv6 was not affected.

For SMPTE 2022-7 dual-leg inputs, each leg has its own `source_addr` field — real Red/Blue plants typically have different source IPs per network. Set `source_addr` on the parent input for the primary (Red) leg, and `redundancy.source_addr` for the secondary (Blue) leg.

### RIST Input

Receives a RIST Simple Profile stream (VSF TR-06-1:2020) — reliable RTP with
NACK-driven retransmission, wire-verified against librist 0.2.11. Always
compiled in; there is no feature flag and no C dependency.

```json
{
  "type": "rist",
  "id": "rist-in",
  "name": "Contribution (RIST)",
  "bind_addr": "0.0.0.0:6000",
  "buffer_ms": 1000,
  "max_nack_retries": 10,
  "rtcp_interval_ms": 100,
  "cname": "studio-a",
  "redundancy": { "bind_addr": "0.0.0.0:6002" }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rist"`. |
| `bind_addr` | string | Yes | - | Local `ip:port` to bind. **The port must be even** — RIST binds RTCP on port + 1, so an odd port is rejected at save time. |
| `external_address` | string | No | `null` | Public `host:port` this receiver is reachable on from outside (a firewall port-forward). Hint to the manager UI only — the edge binds `bind_addr` and does not consume this field. Port must be even. |
| `buffer_ms` | integer | No | `1000` | Receiver jitter / retransmit buffer depth. Range **50–30000**. This is the whole latency budget the NACK loop has to work in — a WAN path needs several RTTs' worth. |
| `max_nack_retries` | integer | No | `10` | Retransmission attempts per lost packet. Must be **≤ 50**. |
| `cname` | string | No | auto-generated | CNAME emitted in RTCP SDES packets. Max 256 characters. |
| `rtcp_interval_ms` | integer | No | `100` | RTCP emission interval. Range **1–1000**; TR-06-1 requires ≤ 100, which is the default. |
| `redundancy` | object | No | `null` | SMPTE 2022-7 second leg: `{ "bind_addr": "...", "external_address": ..., "interface_binding": ... }`. The parent `bind_addr` is leg 1. Leg 2's `bind_addr` must differ from leg 1's and use the same address family; its port must also be even. |
| `program_number` | integer | No | `null` | Ingress MPTS → SPTS filter. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `pid_map` | object | No | `null` | Mechanical ingress PID remap. Keys and values in `0x0010..=0x1FFE`. See [TS output PID remapping](#ts-output-pid-remapping-pid_map) for the shape. |
| `pid_overrides` | object | No | `null` | Per-program PID pinning for the transcoded elementary streams. |
| `audio_encode` / `transcode` / `video_encode` | object | No | `null` | Optional ingress re-encode. Same blocks as the RTP input — see [the `audio_encode` block](#the-audio_encode-block-phase-b) and [`transcoding.md`](transcoding.md). |
| `interface_binding` | object | No | `null` | Pin to a physical NIC. **Loose mode only** on RIST — `strict: true` is rejected with `srt_strict_binding_unsupported` until `librist` plumbs `SO_BINDTODEVICE`. See [Per-NIC Interface Binding](#per-nic-interface-binding). |
| `passthrough_clock` | boolean | No | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration — see [RTP Input](#rtp-input) above. |

**Validation rules:**
- `bind_addr` (and `external_address`, and each redundancy leg) must be a valid `ip:port` **with an even port**. Port `0` is the one value that skips the even-port check, so validation accepts it — but **do not use it**: the RIST channel derives the RTCP port from the *requested* port, so a `bind_addr` of `0.0.0.0:0` binds RTP on an OS-assigned port and then tries to bind RTCP on port **1**, which a non-root edge cannot do. The input fails to start with a `bind_failed` event. Pin a real even port.
- `buffer_ms` 50–30000; `max_nack_retries` ≤ 50; `rtcp_interval_ms` 1–1000; `cname` ≤ 256 chars.
- Redundancy leg 2 must differ from leg 1 and share its address family.

> A bond leg written as `"type": "rist"` inside a `bonded` input's `paths` array
> is a **different** structure with different fields — see
> [`bonding.md`](bonding.md). This section is the standalone RIST input.

### SRT Input

Receives RTP encapsulated in SRT. Supports caller, listener, and rendezvous modes with optional encryption and SMPTE 2022-7 redundancy.

```json
{
  "type": "srt",
  "mode": "listener",
  "local_addr": "0.0.0.0:9000",
  "remote_addr": null,
  "latency_ms": 500,
  "passphrase": "my-encryption-key",
  "aes_key_len": 32,
  "crypto_mode": "aes-gcm",
  "redundancy": {
    "mode": "listener",
    "local_addr": "0.0.0.0:9001",
    "latency_ms": 500,
    "passphrase": "my-encryption-key",
    "aes_key_len": 32,
    "crypto_mode": "aes-gcm"
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"srt"`. |
| `mode` | string | Yes | - | SRT connection mode: `"caller"`, `"listener"`, or `"rendezvous"`. See [SRT Connection Modes](#srt-connection-modes). |
| `local_addr` | string | Conditional | `0.0.0.0:0` | Local socket address to bind (`ip:port`). For **listener/rendezvous** this is the **listen address** (required). For **caller** it is the **source socket** (bind-then-connect), *not* the destination — leave unset / `0.0.0.0:0` (ephemeral) unless you must pin a source interface/port. |
| `remote_addr` | string | Conditional | `null` | Remote address to connect to. Required for `caller` and `rendezvous` modes. |
| `latency_ms` | integer | No | `120` | SRT receive latency buffer in milliseconds. Higher values provide more resilience to network jitter at the cost of increased delay. |
| `passphrase` | string | No | `null` | AES encryption passphrase. Must be 10-79 characters. When `null`, encryption is disabled. |
| `aes_key_len` | integer | No | `16` | AES key length in bytes: `16` (AES-128), `24` (AES-192), or `32` (AES-256). Only meaningful if `passphrase` is set. |
| `crypto_mode` | string | No | `null` | Cipher mode: `"aes-ctr"` (default) or `"aes-gcm"` (authenticated encryption). AES-GCM requires libsrt >= 1.5.2 on the peer and only supports AES-128/256 (not AES-192). |
| `redundancy` | object | No | `null` | SMPTE 2022-7 redundancy configuration for a second SRT leg. See [SRT Redundancy](#smpte-2022-7-srt-redundancy). |
| `ingress_delay_ms` | integer | No | `null` | Fixed ingress delay line, 0–1000 ms — a pure delay that preserves jitter rather than removing it. See [RTP Input](#rtp-input) above. |
| `passthrough_clock` | boolean | No | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration — see [RTP Input](#rtp-input) above. |

Beyond these, an SRT input or output accepts the full libsrt socket-tuning set
— see [SRT advanced socket parameters](#srt-advanced-socket-parameters) below.

**Validation rules:**
- `local_addr` must be a valid socket address.
- `remote_addr` is required for `caller` and `rendezvous` modes and must be a valid socket address.
- In `caller` mode, `local_addr` must **not** equal `remote_addr` — a caller binds `local_addr` as its source socket and connects to `remote_addr`, so identical values make it dial itself and produce no output. A pinned `local_addr` port is also checked against every other bind on the node (inputs, outputs, **co-located tunnels**) and rejected with `port_conflict` on collision.
- `passphrase` must be 10-79 characters.
- `aes_key_len` must be 16, 24, or 32.
- `crypto_mode` must be `"aes-ctr"` or `"aes-gcm"`. AES-GCM with `aes_key_len` 24 is rejected.

**Payload format.** The input finds out for itself whether the sender carries RTP/TS (SMPTE ST 2022-2: an RTP version 2 header ahead of the TS) or raw TS (OBS, ffmpeg, srt-live-transmit, Haivision: at least 188 bytes starting with the 0x47 sync byte). It settles the format once, on the first datagram that can tell, and keeps it across reconnects; a 2022-7 pair settles it once for the pair, from whichever leg delivers first, and afresh only after both legs are lost. A datagram made only of NULL-PID (0x1FFF) packets cannot tell: it is a sender's idle keepalive — a bilbycast flow sends one at its start and whenever its input falls silent — and is raw TS whatever framing the media takes. Until the format is settled such datagrams are dropped, not published and not counted (neither as packets nor as loss), and the next datagram decides. Data that is neither RTP nor TS is taken for raw TS, on a 2022-7 pair as on a single socket (until 2026-10 a pair forwarded it through the raw-TS failover and looked at the next datagram again, raising `redundancy_failover_mode` on each). Once the format is RTP/TS, any datagram that is not RTP is dropped. Until 2026-10 a keepalive arriving first settled raw TS, and every RTP datagram after it was published with its 12-byte RTP header inside the TS — corrupt output until the input restarted, or, on a 2022-7 pair, until both legs were lost.

A single-socket input (listener, caller or bonded) then follows a sender that changes framing, or one that misled it at the start: 50 datagrams in a row that are clearly in the other framing — an RTP version 2 header followed by whole TS packets, or whole TS packets alone that are not all NULL — re-settle it, with a Warning `srt_payload_format_changed` (`details.from` / `.to`: `rtp_ts` / `raw_ts`). A datagram in the settled framing starts the count again, and one that is not clear either way (NULL packets alone, a chunk cut off a byte stream) leaves it where it is, so the few raw PSI datagrams an older bilbycast sender puts into an RTP stream at a Take never move it. Until the run completes, a datagram clearly in the other framing is dropped rather than published in a framing it is not in. A 2022-7 pair is not rechecked: it settles afresh only when both legs are lost. Until 2026-10 a settled format held for the input's life, so a sender restarted with the other framing — or an input that had settled on a misleading first datagram — was dropped for good.

#### SRT advanced socket parameters

Every field below is optional and sits on **both** `srt` inputs and `srt`
outputs, with identical names and identical bounds — the validator
(`validate_srt_common`, `src/config/validation.rs`) is one function called from
both sides. Unset means "leave libsrt's own default alone"; the Default column below is libsrt's
value, not something the edge writes. Under [native SRT bonding](#native-libsrt-srt-bonding-socket-groups)
these are parent-level settings and apply to **all** members uniformly.

| Field | Type | Default | Bounds / notes |
|-------|------|---------|----------------|
| `recv_latency_ms` | integer | `latency_ms` | Receiver-side latency override — how long the receiver buffers before delivering. Overrides `latency_ms` for the receive direction only. |
| `peer_latency_ms` | integer | `latency_ms` | Sender-side latency override — the minimum latency the sender asks the receiver to hold. |
| `peer_idle_timeout_secs` | integer | `30` | Drop the connection after this long with no data. 30 s suits broadcast; lower it only if you want faster failover than SRT's own recovery. |
| `stream_id` | string | unset | Max **512** characters (SRT spec). Callers send it in the handshake for identification; a listener that sets it accepts only matching connections. Plain strings and the structured `#!::key=value,…` form both work. |
| `packet_filter` | string | unset | SRT FEC, e.g. `"fec,cols:10,rows:5,layout:staircase,arq:onreq"`. Max 512 chars; `cols` and `rows` each 1–256. Negotiated in the handshake, so **both peers must agree**. **Rejected in `rendezvous` mode** — libsrt 1.5.5 cannot negotiate the filter extension when both sides induct simultaneously, and the handshake silently loops on retry. |
| `max_bw` | integer | unset (libsrt default) | Total send-rate cap in **bytes/sec**. Must be `>= 0` when set; `0` means unlimited. |
| `input_bw` | integer | `0` (auto) | Estimated input rate in bytes/sec, feeding congestion control. `0` auto-detects from the data rate. |
| `overhead_bw` | integer | `25` | Retransmission headroom as a **percentage** over the input rate. Range **5–100**. |
| `max_rexmit_bw` | integer | `-1` | Retransmission bandwidth cap in bytes/sec (token-bucket shaper). `-1` unlimited, `0` disables retransmission entirely, `> 0` caps it. Values below `-1` are rejected. |
| `retransmit_algo` | string | `"default"` | `"default"` or `"reduced"` (libsrt 1.5.5's efficient algorithm). |
| `send_drop_delay` | integer | `-1` | Extra delay in ms before the sender drops a packet. `-1` = off. Must be `>= -1`. |
| `loss_max_ttl` | integer | `0` | Reorder tolerance in packets. `0` = adaptive. Must be `>= 0`. |
| `tlpkt_drop` | boolean | `true` in live mode | Too-late packet drop: discard packets that arrive after their TSBPD deadline. Turn **off** for recording / archival paths where completeness beats timeliness. |
| `flight_flag_size` | integer | `25600` | Flow-control window, in packets. Must be `>= 32`. |
| `send_buffer_size` | integer | `8192` | Send buffer, in packets. Must be `>= 32`. |
| `recv_buffer_size` | integer | `8192` | Receive buffer, in packets. Must be `>= 32`. |
| `payload_size` | integer | `1316` | Bytes of payload per SRT packet. Range **188–1456**. `1316 = 7 × 188` is the MPEG-TS-aligned default. |
| `mss` | integer | `1500` | Maximum Segment Size in bytes, including the SRT header. Range **76–9000**. Lower it for VPN / tunnel paths that fragment; raise it for jumbo frames. |
| `ip_tos` | integer | `0` | `IP_TOS` byte (DSCP × 4 + ECN). Range **0–255**. |
| `ip_ttl` | integer | `64` | IP Time To Live. Range **1–255**. |
| `connect_timeout_secs` | integer | `3` | Caller/rendezvous connect timeout. |
| `enforced_encryption` | boolean | `true` | Reject peers that do not present matching encryption. |
| `km_refresh_rate` | integer | ~16 M | Key-material refresh period, in packets. Must be `> 0`. |
| `km_pre_announce` | integer | `4096` | Packets of advance notice before a key refresh. Must be `> 0`. |
| `external_address` | string | unset | Public `host:port` this listener is reachable on from outside (a firewall port-forward). **Hint to the manager UI only** — the edge binds `local_addr` and ignores this semantically; the manager's topology matcher uses it so cross-NAT links draw correctly. |

> **`packet_filter` + `passphrase` on the pure-Rust SRT backend is rejected.**
> Parity is computed in a different order than libsrt 1.5.5 expects, so C++
> peers fail to recover. The libsrt backend — the one every published binary
> uses — is interop-safe and unaffected.

### RTMP Input

Accepts incoming RTMP publish connections from OBS, ffmpeg, Wirecast, etc.
H.264 video and AAC audio are remuxed into an SPTS (program 1). With video,
the PCR rides the video PID **100 ms behind each frame's DTS**, so every
frame, and the audio interleaved a frame or so behind it, is in the
decoder's buffer before it is due. It used to be the DTS itself: zero lead
for the picture, and on an ffmpeg publish the audio PTS sat 0.5–39 ms
*behind* the PCR on 4 228 of 4 241 PES — an underflow a strict IRD answers by
dropping the audio, on the passthrough and every other output the ingress
rewriter keeps that relation for. A frame step past 40 ms (23.976 / 24 fps
and below, a dropped frame) gets PCR-only packets on the video PID so the
PCR values never step past TR 101 290's limit; 25 fps (40 ms, the limit
itself) and faster get none. The same lead and fillers apply wherever the
edge muxes video itself — the RTSP and WebRTC inputs, the test pattern, the
media player's MP4 and image files, SDI, ST 2110-20 / -23, MXL and the
multiviewer — and the fillers leave at the instants their values name where
the path paces its own samples (the media player's MP4). A publish's RTMP
timestamps, which start at 0, are carried from 100 ms (the RTSP input's,
the test pattern's and a media player's first MP4 or image file's timelines
likewise), so the first PCR is 0 rather than just below the 33-bit wrap.
The timelines whose timestamps go through an encoder before the muxer —
SDI, ST 2110-20 / -23 (without a flow-shared media timeline), MXL, the
multiviewer canvas and the ST 2110-30 PCM synth — start 1.1 s in instead:
an encoder stamps its first output its first input's time less its delay (a
B-frame reorder, AAC priming), which from the lead itself still put the
first PCR-clocked timestamp inside it. They started at 0 after the lead
came in, so their first PCR sat just below the 33-bit wrap and stepped back
to ~0 a few frames in — counted as a PCR discontinuity by the flow's TR 101
290 analyser and taken as a backward step by the UDP / RTP pacing on every
flow start. Wherever a timeline still starts inside the lead (up to 1 s
below 0), the muxer holds its PCR at 0 until the timestamps pass the lead —
a fresh timeline only: a media player's every muxed file after the first
continues the timeline on the wire (`TsMuxer::continue_timeline`) and keeps
the 100 ms lead from its first frame, also when it lands within a second
before the 33-bit wrap (every 26.5 h of a looping slate), where the hold
used to stand the PCR at 0 up to a second ahead of the frames.
Every IDR carries the SPS and PPS of the publish's AVC sequence header when
it does not bring its own: they went ahead of a publish's *first* IDR only,
so a receiver that joined any output of the flow after it never decoded a
picture ("non-existing PPS 0 referenced" on every frame of a capture started
3 s in). **Audio-only
publishes** (a radio encoder, an AAC-only push) come out as an audio-only
program: the PMT lists the audio alone, names it as PCR_PID, and the audio
PES carry the PCR — 100 ms behind each PES's PTS, so every AU is in the
decoder's buffer before it is due (at the PTS itself, as first shipped, each
AU arrived as it was due to play), with PCR-only packets on the audio PID
between AUs longer than 35 ms (HE-AAC at 48 kHz: 42.7 ms; AAC-LC at 16 kHz:
64 ms) so the PCR *values* never step past TR 101 290's 40 ms. When a filler
leaves depends on the path. This input has no clock of its own and forwards
each AU as it arrives, so a filler goes out with the next AU — up to one AU
early against its value (21 ms on HE-AAC at 48 kHz, 32 ms on AAC-LC at
16 kHz), which a PCR-jitter or arrival-based PCR_repetition measurement sees;
the same holds for RTSP and WebRTC. The media player's audio-only MP4 and the
PCM-encode input send each AU at its own instant, and each filler at the
instant its value names (sent with the next AU, as first shipped, it put that
jitter on a path that otherwise holds PCR accuracy at +0). On the wire, the
UDP / RTP / RIST outputs re-chunk into whole seven-packet datagrams, so a
low-rate audio-only programme's PCRs leave as each datagram fills — about
every 82 ms at 128 kbps — whatever the input did: arrival-based
PCR_repetition and PCR jitter on such a programme are set by that
re-chunking, not by the muxer. The SRT output has no re-chunker: it sends
each item the input published as one message (splitting only those over
1316 bytes).
The other audio-only
programmes `TsMuxer` builds (RTSP, the PCM-encode input, an audio-only MP4 in
the media player, the WebRTC input's Opus, and the SMPTE 302M PES of an
`audio_302m` SRT / UDP / `rtp_audio` output) carry their PCR the same way. The
302M path was the last to carry PCR = PTS, and wrote it on the audio PID even
when a `pcr_pid` override named another; it now follows the same rule, and its
PES timeline starts 100 ms in, so its first PCR is 0 rather than just below
the 33-bit wrap (nothing re-stamps a 302M output's PCR before the wire).
Whether a publish carries video is read from its
`onMetaData` (RTMP carries no FLV file header): metadata describing audio and
no video makes the program audio-only at once; with no metadata — or metadata
naming a video codec this input does not remux — a publish whose audio runs 1 s
with no H.264 tag is taken as audio-only. An H.264 tag arriving later moves it
back (PMT version bump, PCR on the video PID). Until 2026-09 the muxer assumed
video: an audio-only publish named the absent video PID as PCR_PID and carried
no PCR at all. A `pid_overrides` `pcr_pid` naming a PID other than the audio's
is honoured as it is, which leaves an audio-only publish without a PCR.

One publish is on air at a time, and the newest takes over with its first
H.264 or AAC frame: a publisher whose network dropped is back on air as it
reconnects, though its old connection ends only at its idle timeout (300 s),
and what an older publish still sends is dropped until the newer one ends. One
that sends neither (headers alone, or another codec) takes nothing off air.
Each publish goes by its own sequence headers and `onMetaData`. A publisher
that reconnects, or the next one, runs on the same timeline: its first frame starts where the wall clock has
got to since the input's first frame (and at least 100 ms past the last
publish's latest timestamp), its tracks as far apart as its timestamps say,
whatever they start at. The continuity counters and PSI versions run on, and
the first PCR past the step carries `discontinuity_indicator`. Up to 0.117.0
each publish started the timeline over: the audio's timestamps stood still
until the new publish had run as long as the last, and with
`passthrough_clock: true` the picture and the PCR stepped back, unmarked (the
default clock rewriter bridged that step). Two publishers at once were muxed
into each other.

```json
{
  "type": "rtmp",
  "listen_addr": "0.0.0.0:1935",
  "app": "live",
  "stream_key": "my_secret_key"
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rtmp"`. |
| `listen_addr` | string | Yes | - | Local socket address to listen on (`ip:port`), e.g. `"0.0.0.0:1935"`. |
| `external_address` | string | No | `null` | Public `host:port` this listener is reachable on from outside (a firewall port-forward). **Hint to the manager UI only** — the edge binds `listen_addr` and ignores this semantically; the manager's topology matcher uses it so cross-NAT links draw correctly. |
| `app` | string | No | `"live"` | RTMP application name — the publisher's URL path component (`rtmp://host:port/<app>/<stream_key>`). Must be non-empty and at most 64 characters. |
| `stream_key` | string | No | `null` | Stream key the publisher must present. `null` accepts any key. At most 256 characters. |
| `max_publishers` | integer | No | `1` | Parsed and persisted, but **inert today** — nothing in the edge reads this field, not even validation. Concurrent RTMP connections are bounded instead by a fixed internal cap of 8 (`MAX_RTMP_CONNECTIONS`); excess connections are dropped at accept with a warning. One publish is on air at a time, the newest (above). |
| `program_number` | integer | No | `null` | MPTS → SPTS ingress filter. Accepted and validated (`> 0`) but there is nothing for it to filter: RTMP ingest is remuxed locally by `TsMuxer`, which always emits SPTS **program 1**. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `pid_map` | object | No | `null` | Mechanical ingress PID remap table applied to the synthesised TS. Keys + values in `0x0010..=0x1FFE`; source PIDs not listed pass through. Same shape as the output-side [`pid_map`](#ts-output-pid-remapping-pid_map). |
| `pid_overrides` | object | No | `null` | Role-keyed PID pinning, applied by `TsMuxer` as it builds the TS. Because RTMP is a synthetic-TS source, the map may hold at most one entry, and it must be keyed `"1"`. See [Per-program PID pinning](#per-program-pid-pinning-pid_overrides). |
| `ingress_delay_ms` | integer | No | `null` | Fixed ingress delay line, 0–1000 ms — a pure delay that preserves jitter rather than removing it. See [RTP Input](#rtp-input) above. RTMP has no de-jitter path, so this is the only ingress-timing knob it carries. The RTMP input stamps its packets on the Unix wall clock, so the delay counts from when the delay line takes each one; earlier releases counted from the stamp, which the node's monotonic clock never reaches, and an RTMP input with this set sent nothing. |
| `passthrough_clock` | boolean | No | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration — see [RTP Input](#rtp-input) above. |
| `audio_encode` / `transcode` / `video_encode` | object | No | `null` | Optional ingress re-encode. Same blocks as the [RTP Input](#rtp-input) — see [the `audio_encode` block](#the-audio_encode-block-phase-b) and [`transcoding.md`](transcoding.md). |

**Validation rules:**
- `listen_addr` and `external_address` must be valid `ip:port` socket addresses.
- `app` must be non-empty and at most 64 characters.
- `stream_key`, when set, must be at most 256 characters.
- `ingress_delay_ms` must be 0–1000 ms.

### RTSP Input

Pulls H.264 or H.265/HEVC video and AAC audio from RTSP sources (IP cameras, media servers). Uses the `retina` pure-Rust RTSP client with automatic reconnection. Produces MPEG-TS with proper PAT/PMT program tables. Audio-only streams are supported (PAT/PMT are emitted even without video).

Each frame's PES timestamp is its time since the stream's start, rescaled
from the stream's RTP clock to 90 kHz, from the muxer's 100 ms PCR lead.
Video runs at 90 kHz, but AAC over RTSP (RFC 3640) runs at its sample
rate: taken as 90 kHz, a 48 kHz camera's audio advanced 0.533 s of PTS a
second — 4.7 s behind the picture after 10 s — and an audio-only session's
PCR, derived from those PTS, ran at 0.53x the wall clock. With video and
audio both set up, retina requires the PLAY response's `RTP-Info` `rtptime`
for every stream, so each stream's start is the same point in time and the
two stay aligned.

```json
{
  "type": "rtsp",
  "rtsp_url": "rtsp://camera.local:554/stream1",
  "username": "admin",
  "password": "secret",
  "transport": "tcp"
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rtsp"`. |
| `rtsp_url` | string | Yes | - | RTSP source URL, `rtsp://`. Credentials in the URL (`rtsp://user:pass@camera/…`) are taken off it and presented as the session's credentials, unless `username` and `password` are both set, which win. A `#`, `/`, `?` or `@` in a username or password must be percent-encoded (`%23`, `%2F`, `%3F`, `%40`), or put the credentials in the two fields instead: unencoded, the URL parser may read the password as a port, path, query or fragment — an edit is refused when it cannot read the URL at all, and the input warns as it starts when it reads no credentials (`rtsp_userinfo_misread`). An `@` in a path or query (`rtsp://mediaserver/live/cam@1`) is fine as it is; with a `:` ahead of it, such as an explicit port or an IPv6 host (`rtsp://mediaserver:8554/live/cam@1`), it still plays, but the URL is shown as `rtsp://1` and the input warns `rtsp_userinfo_misread` at each start, since that text cannot be told apart from an unencoded password. An edit of the input refuses `rtsps://` (the RTSP client speaks no TLS) and a URL that does not parse; a whole config keeps such a URL and warns — see [RTSP inputs a whole config keeps](#rtsp-inputs-a-whole-config-keeps). |
| `username` | string | No | `null` | RTSP authentication username (Digest or Basic). |
| `password` | string | No | `null` | RTSP authentication password. |
| `transport` | string | No | `"tcp"` | `"tcp"` (interleaved, reliable) or `"udp"` (lower latency). |
| `timeout_secs` | integer | No | `10` | 1–300. How long the input waits on the camera: for a session's setup — the connection, DESCRIBE, SETUP and PLAY together — and, once the session plays, for its first video or audio frame and for each one after it (the receive watchdog, below). Past it the session is given up and retried after `reconnect_delay_secs`, as a lost session is. An edit of the input refuses a value outside the range; a whole config has it set to 300. |
| `reconnect_delay_secs` | integer | No | `5` | Delay between reconnection attempts on failure. |
| `ingress_delay_ms` | integer | No | `null` | Fixed ingress delay line, 0–1000 ms — a pure delay that preserves jitter rather than removing it. See [RTP Input](#rtp-input) above. |
| `passthrough_clock` | boolean | No | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration — see [RTP Input](#rtp-input) above. |

**What is shown of the URL.** When a `:` lies between `rtsp_url`'s `://`
and its last `@`, everything between them is left out of what the edge
shows: its own log lines (the start, connected and lost lines), the `rtsp`
events' message and `details.url`, and the stats' `rtsp_url`
(`input.rtsp_url` and each `inputs_live[]` entry's); the error text a log
line or event quotes has that part taken out wherever it appears verbatim.
The cut is found in the text, not by parsing the URL, so a password with an
unencoded `#`, `/` or `?` — which a URL parser takes for the end of the host:
`rtsp://admin:1234#5@cam/live` reads as host `admin`, port 1234, no
credentials — is hidden as well. Only a `:` there can mean a password, so a
URL with none — an `@` in a path or query (`rtsp://cam/live?x@y`), or after
a username alone — is shown as it is. With one, an `@` in a path or query
hides the host and path ahead of it too (`rtsp://user:pw@cam/stream@1` is
shown as `rtsp://1`, as is `rtsp://cam:554/live?x@y` as `rtsp://y`).
`GET /api/v1/config`, which returns flow credentials in full by design, has
the URL as configured. The RTSP client is given the URL without its
userinfo. When the parser reads no username or password behind such a `:`
(`rtsp://admin:1234#5@cam/live`), the input warns once as it starts — a
Warning `rtsp` event, `rtsp_userinfo_misread`, telling the operator to
percent-encode the password — and gives the client the URL as the parser
reads it, password fragments in its port, path, query or fragment included;
the client's own debug log lines may quote it. It is not refused: the same
text can be a port ahead of an `@` in a query (`rtsp://cam:554/live?x@y`),
which plays as meant.

Until 2026-11 a URL with credentials was passed to the RTSP client as it
was, which refused it, so the input retried every `reconnect_delay_secs` for
good and logged the password at INFO with each start; `rtsps://` passed
validation and did the same; and `timeout_secs` was read nowhere, so a server
that took the connection and never answered held the input in DESCRIBE
indefinitely.

**The receive watchdog.** A session that plays but delivers no video or
audio frame for `timeout_secs` — counted from PLAY until its first frame,
then from each frame — is given up and retried after `reconnect_delay_secs`,
like a lost session. Only a frame counts: an RTCP sender report shows the
camera is alive, not that its media is arriving. It catches a camera that
answers PLAY and sends nothing the RTSP client keeps — RTP blocked on the
way back (`transport: "udp"` through NAT or a firewall), or RTP whose payload
type differs from the SDP's `rtpmap` with no `ssrc` in the SETUP reply, which
the client drops — and one that stops sending while it keeps the session
open. The RTSP client's own keepalives catch only a camera that stops
answering. A frame counts once it has reached the input, so an input kept
busy past `timeout_secs` — an ingress transcode opening its encoder on the
first IDR — does not give up a session whose frames are waiting for it. The
watchdog is per session, not per stream: a session whose video stops while
its audio still arrives, or the reverse, carries on. Such a camera is
reported once per episode, not once per attempt: one Warning `rtsp` event
`rtsp_no_media` (`details.media_received` says
whether the session had delivered any frame), and the attempts after it are
not reported until a session delivers a frame, which raises Info
`rtsp_media_restored` — see [events-and-alarms.md](events-and-alarms.md#rtsp-rtsp).
The flow's health shows the silence meanwhile (`no_data`). Up to 0.118.0
the input had no receive watchdog: such a session showed `RTSP connected`
and sat silent until the camera closed the connection. Upgrading from
0.118.0 or earlier, `timeout_secs` now bounds the wait for media too: an
input set to a few seconds against a camera whose frames come further apart
than that (a very low frame rate, or a stream that pauses while nothing
moves) or whose first frame comes later than that after PLAY now reconnects
every `timeout_secs` + `reconnect_delay_secs`, with one `rtsp_no_media`.
Raise the value (the default is 10).

Each reconnect continues the TS's continuity counters where the last session
left them, PAT, PMT, video and audio alike. A reconnect's fresh muxer used to
start every PID at CC 0, a break with no `discontinuity_indicator` that the
flow's own TR 101 290 counted as a `cc_errors` and a strict receiver reads, one
reconnect in sixteen, as a duplicate packet to drop. The new session's
timestamps still restart, which a PCR's `discontinuity_indicator` announces:
the muxer-mode rewriter's on the step itself, or — with
`passthrough_clock: true` — the flow's source-discontinuity watch's, on the
PCR after it.

#### RTSP inputs a whole config keeps

The edits that name an input — `POST` and
`PUT /api/v1/inputs`, the WS `create_input`, `update_input` and `add_input` —
refuse (HTTP 400, `command_ack.error_code: validation_error`) an `rtsps://`
URL, a URL that does not parse (the message says to percent-encode a `#`,
`/`, `?` or `@` in a username or password, or use the `username` and
`password` fields), and a `timeout_secs` outside 1–300. A whole config — the load,
`POST /api/v1/config/reload`, `PUT /api/v1/config` and the WS
`update_config` — is refused for none of them, because a config refused at
load is a node that does not start, and a node that does not start has no
manager connection to be fixed over:

- `timeout_secs` outside 1–300 is set to 300 — anything above 300 brought
  down to it, and 0, which bounded nothing, given the most time the bound
  allows rather than the least — with a Warning `config` event naming the
  input (`rtsp_timeout_repaired`), and the load and the reload write the
  repaired value back to `config.json`.
- An `rtsps://` URL and a URL that does not parse are kept as configured,
  with a Warning `config` event naming the input (`rtsps_unsupported`,
  `rtsp_url_unparseable`) each time a whole config holding one is taken.
  Such an input raises one Critical `rtsp` event when it starts and does not
  retry until its configuration changes.

**Upgrading** an edge whose `config.json` holds such an RTSP input:

- `timeout_secs` 0 or above 300 — accepted and ignored by earlier releases —
  no longer stops anything: the node starts, the value is set to 300 and
  written back, and the input gives up on a setup that takes longer than
  five minutes.
- `timeout_secs` 1–300 — also ignored by earlier releases — **now applies**
  as it stands. A setup that took longer (connection, DESCRIBE, a Digest
  round trip, a SETUP per stream, PLAY) was waited out before and is now
  abandoned and retried, so an input set to 1–3 s against a camera slow to
  answer, or one reached over a cellular or satellite path, can stop
  connecting at the upgrade: raise the value (the default is 10).
- An `rtsps://` input, which never connected, raises one Critical event at
  each start instead of retrying every `reconnect_delay_secs`, and the
  manager's next edit of it is refused until the URL is `rtsp://`.
- An input whose password the parser may misread runs as before, dialling
  what the parser reads, and raises one Warning `rtsp` event as it starts
  (`rtsp_userinfo_misread`); it stays editable. A URL with an `@` in its path
  or query and no `:` before it is untouched.

### WebRTC/WHIP Input

Accepts WebRTC contributions from publishers (OBS, browsers) via the WHIP protocol (RFC 9725). The `webrtc` feature is enabled by default.

```json
{
  "type": "webrtc",
  "bearer_token": "my-auth-token"
}
```

Publishers POST an SDP offer to `/api/v1/flows/{flow_id}/whip` and receive an SDP answer. The Bearer token (if configured) must be included in the `Authorization` header, on the offer and on the session `DELETE` alike; it stands in for the node's JWT rather than beside it, so a publisher on an auth-enabled node sends the flow's token alone. The answer accepts H.264 and Opus only, on the publisher's own payload types, advertising H.264 level 5.1; VP8, VP9, AV1 and the rest are declined, so a browser publishes H.264 — see [supported-protocols.md](supported-protocols.md#webrtc-whipwhep). An offer that does not parse, or that the WebRTC stack cannot negotiate, is answered **400** with a short text reason; a bare 500 means the edge itself failed. So is an offer the input cannot serve: one with no H.264 video and no Opus audio, or one whose BUNDLE tag — the first m-line of its `a=group:BUNDLE`, the video in a browser's order — is the m-line the answer would refuse (VP8-only video beside Opus): RFC 8843 §7.3.3 forbids rejecting it, and Chrome cannot apply such an answer. A browser publishing without H.264 is taken only with its audio m-line first, and is then published audio-only. Until 2026-10 both were answered 201, and held the input for the setup deadline below.

The input takes **one publisher at a time**, and an answered publisher has **15 s** to complete ICE + DTLS. One that does not — its offer answered, then no STUN at all — is dropped with a Warning `webrtc_setup_timeout`, and the next publisher's POST is answered. Until 2026-10 such a publisher held the input for good: every later POST hung unanswered until the flow restarted. (One whose ICE completed before it fell silent was already let go after about as long, when ICE reported it disconnected.)

> **Upgrade order.** An edge whose **WHIP output** publishes into this input
> must be upgraded first. An edge from before the 2026-10 codec set — any
> tree before the codec-fix merge `5f71c4c` (main through `8f4bf2c`), and
> every release up to v0.113.0 — panics on this input's answer and its output
> stops until the flow restarts; a current WHIP output publishing into an old
> edge works. The same holds for a relay's WHIP ingest. See
> [supported-protocols.md](supported-protocols.md#webrtc-whipwhep).

The H.264 and Opus are remuxed into an SPTS (program 1) laid out from the
tracks the offer negotiated: video and Opus, video alone, or **Opus alone** —
then the PMT lists the Opus alone, names it as PCR_PID, and the Opus carries
the PCR, 100 ms behind each PES as on an audio-only RTMP publish. A track the
answer refused counts as none: a publisher offering VP8 video and Opus
publishes an Opus-alone SPTS (since 2026-10; the refused video used to be
counted, naming as PCR_PID a PID nothing was sent on, with no PCR at all). The muxer
used to assume video and no audio: the Opus of an A/V publish never reached
the PMT, and an audio-only publish named an absent video PID as PCR_PID and
carried no PCR. A track the publish negotiated and does not send — a camera offered and
never sent, or one the publisher stops sending — leaves the PMT once the other track has run 3 s without it, as
on a WHEP pull ([below](#whep-input)), the PCR moving to the Opus, and comes
back with its next frame (since 2026-10: PCR_PID used to name the silent
video PID, with no PCR at all). A track negotiated after the media began
joins the PMT with a version bump; audio used to join without one, so a
receiver holding the PMT by its version never saw it. Each track's RTP timestamps start at a random base of the
sender's (RFC 3550 §5.1; libwebrtc picks one per SSRC), so muxed as they
came — the video's raw 90 kHz, the Opus's scaled to 90 kHz — the two were an
arbitrary distance apart, up to hours, and an A/V publish carried its audio
that far from the picture and the PCR (an RTMP restream clamped every audio
tag to the first one's time; a TS or CMAF receiver found the audio hours off
its clock). Both tracks now run on one timeline: the publish's first frame
of either track at the muxer's 100 ms lead, the other track's first frame as
much later as it arrived later, each on its own RTP clock from there
(`WhipClock`). Audio and picture are then as far apart as their first
frames' arrival — the sender's capture-to-send difference and the network's,
typically tens of milliseconds — not arbitrarily; the RTCP sender reports'
NTP ↔ RTP mapping, which would take out even that, is not used yet (known
limitation). Every IDR carries an SPS and PPS
— the last ones the stream sent — when the sender did not repeat them (only
libwebrtc does so reliably), and IDRs are marked keyframes (PAT/PMT ahead of
each, the random-access flag set): the frame was read as a NAL from the
start code's first byte, so none was. The WHEP input does the same. The
Opus rides the Opus-in-TS carriage with the control header
ffmpeg writes and parses (`0x7F 0xE0`, prefix `0x3FF`); it was written as
`0xFF 0xE0`, which every standard demuxer took for a raw Opus packet and
failed on — no WHIP publish's audio decoded outside the edge (the edge's own
demuxer still takes that older header). A frame with no payload is dropped
before the muxer and anchors no timeline: a browser publisher's RTP
padding-only packets (Chromium's bandwidth probes, three every 5 s on the
audio SSRC) arrive as empty media, and each went out as a zero-length Opus
access unit — 33 of 2964 on the rig, every one failed by ffmpeg ("Error
parsing the packet header"). An Opus packet is at least one byte (RFC 6716
§3.4). The WHEP input drops a payload-less frame of either track the same way.

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"webrtc"`. |
| `bearer_token` | string | No | `null` | When set, the flow's two `/whip` routes (the offer and the session `DELETE`) take `Authorization: Bearer <this token>` and nothing else — no node JWT is needed beside it, and one in its place is refused 401, whether `server.auth` is on or off. When unset, the node's own API auth applies (a valid JWT when `server.auth` is on, else open). See [api-security.md](api-security.md#endpoint-access-by-role). |
| `video_only` | boolean | No | `false` | Ignore audio tracks from publisher. |
| `public_ip` | string | No | `null` | Public IP to advertise in ICE candidates (for NAT traversal). |
| `stun_server` | string | No | `null` | STUN server URL for ICE candidate gathering. |

### WHEP Input

Pulls media from an external WHEP server. The edge acts as a WHEP client. The `webrtc` feature is enabled by default.

```json
{
  "type": "whep",
  "whep_url": "https://server.example.com/whep/stream",
  "bearer_token": "optional-token"
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"whep"`. |
| `whep_url` | string | Yes | - | WHEP endpoint URL to pull from. |
| `bearer_token` | string | No | `null` | Bearer token for WHEP authentication. |
| `video_only` | boolean | No | `false` | Receive only video (ignore audio). |
| `accept_self_signed_cert` | boolean | No | **`true`** | **Defaults to ON — the WHEP client performs no TLS certificate validation** against an `https://` endpoint. Unlike the identically-named field in the [`manager` block](#manager-configuration), this one is **not** gated by `BILBYCAST_ALLOW_INSECURE=1` and nothing rejects it at validation time. Set `false` in production, or pin `cert_fingerprint`. |
| `cert_fingerprint` | string | No | `null` | SHA-256 of the expected WHEP server leaf certificate (colon-separated hex). When set, full CA-chain validation runs **and** the leaf must match — it overrides `accept_self_signed_cert`. |

The insecure default is historical. It differs from the `manager` block
documented at [Manager Configuration](#manager-configuration), which defaults
`false` and refuses to start without the env guard.

A pull that fails or ends — signaling, the ICE / DTLS handshake, or a session
the server closes — is tried again after a backoff: 1 s, doubling to 30 s,
starting over only after a session that lasted 10 s. Until 2026-10 a
handshake that failed, or a session that ended, was retried at once.

The pull's H.264 and Opus are remuxed into an SPTS (program 1) the way a
WHIP publish's are ([above](#webrtcwhip-input)): both tracks on one
timeline, each anchored at its first frame's arrival — the video, where the
server starts it with a keyframe it had cached, at its first live picture's
([below](#a-pull-primed-with-a-cached-keyframe)) — the SPS and PPS ahead
of every IDR, and the Opus in the Opus-in-TS carriage ffmpeg reads. The
layout starts from the tracks the server's answer accepted: video and Opus,
video alone (`video_only`, which offers no audio, or a server that refuses
Opus), or **Opus alone** (a server that refuses H.264), when the PMT names
the Opus as PCR_PID and the Opus carries the PCR. It then follows what the
server sends, because an answer accepts a track whether or not anything
will be sent on it: an edge's own WHEP output accepts H.264 from a flow
with no video, and Opus when it has no Opus to send (no `audio_encode`, and
a source whose audio is not Opus). Nor need a track that has been sent go
on: a server's source may turn audio-only. A track that sends no frame
while the other runs **3 s** — before its first frame or since its last —
leaves the PMT, with a version bump; when that is the video, PCR_PID and
the PCR move to the Opus. The track's next frame brings it back, with
another bump. A pause of both tracks (a network outage) does not count: a
gap of 1 s or more in the running track's own frames starts the 3 s again.
So a pull of a server sending audio alone carries no PCR for its first
3 s, a pull of video alone lists the Opus for its first 3 s, and a video
that stops leaves the TS without a PCR for 3 s before the Opus takes it.
The window is 3 s so that a first picture that is merely late does not
leave and come back, two version bumps and two PCR moves at the start of
the pull: a server that sends a viewer video only from the source's next
IDR (an edge's WHEP output with `video_encode`) sends its first picture up
to a source GOP after the audio, and a source GOP longer than about 2.5 s
can still do it. An answer that accepts neither track is not connected over, and
one the WebRTC stack cannot apply fails the pull: either raises a Warning
`whep_answer_unusable` once per episode (until a pull connects), and the
pull is tried again after the backoff. However a pull ends — the session
closes, its handshake or answer fails, the input stops — its resource on the
server is released with a `DELETE` to the answer's `Location`, waited for in
the input's task for up to 2 s, so a stopping flow and a node shutting down
send it before they finish (a stopping flow gives each input task 5 s). A
server answering 404 or 410 has ended the session already — bilbycast-relay
once the stream it served has closed — and that is a release like any other,
logged at debug. Until 2026-11 the DELETE went out in the background, which a
shutdown cut short, and before 2026-10 there was none: the server kept every
dead pull until its own timeout.

Until 2026-10 the input muxed the video alone, on its raw RTP timestamps: an
A/V pull lost its audio, and a pull from a server sending no video — another
edge's WHEP output on an audio-only flow — published nothing, its flow
sending NULL keepalives and reporting the input stalled.

A pull of a server that sends its video first — bilbycast-relay primes each
viewer with its cached IDR, its first Opus packet 60–130 ms behind on a
loopback rig — holds that video until the first Opus packet says whether it
is mono or stereo (300 ms at most), so the first PMT already names the
channel count and the IDR goes out behind it; see
[supported-protocols.md](supported-protocols.md) ("Audio") for why the first
PMT's count is the one ffmpeg and GStreamer keep.

#### A pull primed with a cached keyframe

The IDR bilbycast-relay primes a viewer with is the last its source sent, up
to a GOP older than the live pictures that follow it, and stamped so. The
input keeps it, where it arrived, at the start of the pull, and times the
video from the live pictures: the one of them shown first goes out as it
arrived, as the first picture of any other server's stream does, and the
rest by their RTP times from it. Nothing else is moved: not the sound, and no
picture against another, so B-frames keep the order and the distances they
came with. The PCR runs on from the IDR's by the time the live pictures took
to arrive, usually less than a frame period; after a pause of more than a
second, which no filler PCR bridges, the step carries
`discontinuity_indicator`. Up to 0.117.0 the video was timed from the IDR
itself: every live picture went out later than it came by the IDR's age, and
that far past its sound for the whole pull, and the PCR stepped by as much at
the first of them, past a second with no `discontinuity_indicator`.

It is done once, as the second picture of the pull shows that the IDR was
cached: its `frame_num` is past 1, which says that reference pictures between
the two were not sent, and it runs more than 100 ms ahead of the IDR on the
RTP clock for the time that passed. Where the SPS allows no reordering
(Baseline, or picture order count type 2, which x264 writes without
B-frames) it is settled on that picture, with nothing held. Otherwise the
pull's frames are held from that picture on, until the pictures of its
mini-GOP show which of them is shown first: 40 ms without B-frames, up to
120 ms with two, at 25 fps, and 400 ms and 2 MiB at most. The PCR runs on
meanwhile, in PCR-only packets.

Every other pull, and every WHIP publish, is timed as it always was, each
frame going out as it comes: its first picture is no IDR, or the second one's
`frame_num` is 1 or 0, as it is right behind a live first picture (however its
server sends it: late, in bursts, at no steady rate), or cannot be read. The
exception is a live start with the picture right behind the first lost, or left
out by its server: if the next one runs 100 ms ahead of the first, frames are
held as above, and the first is taken for cached should every picture come that
far ahead of it. A cached IDR is left as it was, its pictures past their sound
by its age for the whole pull,

- where `frame_num` has come round to the IDR's again: two in sixteen of
  x264's, one pull in eight of a source without B-frames;
- where the picture behind it is another IDR, where its SPS or slices do not
  parse, or where it carries two SPS that differ;
- where it is 100 ms old or less: one pull in twenty, of a source with a 2 s
  GOP;
- where the SPS allows reordering and too few pictures come within 400 ms of
  the second to show which is shown first: a source of few frames a second, or
  a hiccup.

Audio and picture are otherwise as far apart as the first live picture and the
first Opus packet arrived, as on any pull. A source that sends its sound in
bursts (ffmpeg's MPEG-TS muxer packs up to 0.35 s of a quiet AAC track into one
PES) starts them apart by up to a burst. And bilbycast-relay passes a picture
on as the next one's first packet comes, so a pull of it starts with the
picture behind its sound by one frame period, 33 ms of a browser at 30 fps and
as long as the first gap between two frames of a screen share.

### Media Player Input

Replays one or more local files (MPEG-TS, MP4 / MOV, or still images)
as a paced fresh MPEG-TS feed. The synthesized TS publishes onto the flow's
broadcast channel exactly like any other TS-bearing input, so every output
type works unchanged. The marquee use case is a **slate / standby
fallback** on a PID-bus Hitless leg of an Assembled flow — the live primary
takes precedence; if it stalls past the 200 ms hitless threshold, playback
of the local file kicks in transparently.

```json
{
  "type": "media_player",
  "id": "slate-1",
  "name": "Standby slate",
  "sources": [
    { "kind": "ts",    "name": "loop.ts" },
    { "kind": "mp4",   "name": "promo.mp4" },
    { "kind": "image", "name": "slate.png", "fps": 5, "bitrate_kbps": 250, "audio_silence": true }
  ],
  "loop_playback": true,
  "shuffle": false,
  "paced_bitrate_bps": null
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"media_player"`. |
| `sources` | array | Yes | - | 1–256 entries. Each entry is a `MediaPlayerSource` (see below). Files are referenced by name within the edge's media library; upload them via the manager UI before starting the flow. |
| `loop_playback` | boolean | No | `true` | Restart at the head of the playlist when the last source ends. Leave on for fallback duty. |
| `shuffle` | boolean | No | `false` | Randomise source order each time the playlist starts — a fresh permutation is drawn at flow start and again on every loop wrap. |
| `operator_control` | boolean | No | unset | Transport control (the manager's **Next** button) and the transition state machine. Unset resolves to the node default, which is **on**; `false` pins this input to the legacy sequential loop and makes the edge answer `media_player_control_unavailable` for a `Next`. Resolution order: this field → `tuning.media_player_controller` → the deprecated `BILBYCAST_MEDIA_PLAYER_CONTROLLER` → on. |
| `pcr_deadlines` | boolean | No | unset | TS playout pacing. Unset resolves to the node default, which is **on** — deadlines anchored on the asset's own PCR. `false` pins **this** input to the legacy byte-rate estimate, whose error integrates without bound on a variable-bitrate asset. Per-input because the failure it guards against is asset-dependent: a spliced file whose PCR steps mid-asset paces badly while every other asset on the node is fine. Resolution order: this field → `tuning.media_player_pcr_deadlines` → the deprecated `BILBYCAST_MEDIA_PLAYER_PCR_DEADLINES` → on. |
| `paced_bitrate_bps` | integer | No | `null` | TS-only override for the egress pacer when the source has no usable PCR. Range 100 000 – 200 000 000 (100 kbps – 200 Mbps). Leave `null` to pace from PCR (default for any healthy TS asset). |
| `ts_packets_per_datagram` | integer | No | `7` | How many 188-byte MPEG-TS packets the player bundles into each UDP datagram on the flow broadcast channel and the QUIC/UDP tunnel path (both forward each datagram unchanged). Applies to every source kind (`ts` / `mp4` / `image`). `7 × 188 = 1316 B` is the standard / SRT datagram size. Range `[1, 348]` (`348 × 188 = 65 424 B`, the largest that fits one UDP datagram; `0` is rejected). **Lower** it (e.g. `4`–`5`) for constrained / low-MTU internet or cellular paths where a big datagram IP-fragments and drops; **raise** it (`8`+) for jumbo datagrams on a LAN. Independent of any downstream UDP/RTP/SRT output, which re-chunks to its own fixed 1316 B wire size. |
| `program_number`, `pid_map`, `pid_overrides`, `audio_encode`, `transcode`, `video_encode`, `passthrough_clock` | — | No | `null` / `false` | A `media_player` input also carries the standard TS-ingress blocks, with the same semantics as on the [RTP Input](#rtp-input): MPTS filtering, PID remapping and pinning, ingress re-encode, and the muxer-mode PCR/PTS regeneration opt-out. |

**Source variants** (tagged by `kind`):

| Field | Type | Required | Default | Applies to | Description |
|-------|------|----------|---------|------------|-------------|
| `kind` | string | Yes | - | all | `"ts"`, `"mp4"`, or `"image"`. |
| `name` | string | Yes | - | all | Filename within the media library. ASCII alphanumeric plus `._- ` only, 1–255 chars, no leading dot, no path separators. |
| `fps` | integer | No | `5` | `image` | Frames per second to render. Range 1–60. A still needs no more than a few fps — the picture never changes, so `fps` only sets how often an identical frame is re-encoded (and, with `gop_size = fps`, how often an IDR lands for fast receiver join). Raising it costs CPU and bitrate for no visible benefit. |
| `bitrate_kbps` | integer | No | `250` | `image` | Encoded video bitrate. Range 50–50 000 (50 kbps – 50 Mbps). A static picture compresses to far less than this in practice; the value is an upper bound, not a target the encoder pads to. |
| `duration_secs` | integer | No | `null` | `image` | How long the still stays on air before the playlist advances. Range 1–86 400 (1 s – 24 h). **Omit it (`null`) and the still plays forever** until an operator Next, a transition, or a flow stop — the intended behaviour for a fallback/emergency slate. Set it for a timed playlist item. |
| `audio_silence` | boolean | No | `true` | `image` | Pair the rendered video with silent stereo AAC so downstream demuxers don't complain about a missing audio PID. |

> **`mp4` sources must be plain (unfragmented) H.264 + AAC.** Fragmented MP4 (fMP4 — `moof`/`traf` boxes, as produced by `ffmpeg -movflags frag_keyframe+empty_moov`, browser MediaRecorder / MSE, and DASH/HLS/CMAF packagers) is **rejected** with a Critical `media_player_source_unsupported` event, because the pure-Rust demuxer cannot address samples inside movie-fragment boxes and would otherwise emit an undecodable stream. Re-mux to a plain MP4 first — `ffmpeg -i in.mp4 -c copy -movflags +faststart out.mp4` — or transcode to MPEG-TS and use a `"ts"` source (the lowest-CPU path). HEVC-in-MP4 is likewise out of scope; transcode to `.ts`.

> **Still images are encoded, not looped bytes.** The `image` kind decodes
> the file once to YUV420p and runs a real H.264 encoder at `fps`, so it
> needs one of the `video-encoder-*` Cargo features (a default AGPL-only
> build has no software encoder and the source fails to start). The encoder
> is fed **90 kHz PTS** and declares that timebase via `set_pts_90k()` — see
> [the 90 kHz PTS contract](sdi.md#the-90-khz-pts-contract-load-bearing);
> omitting the declaration makes rate control over-allocate by orders of
> magnitude rather than fail loudly.

**How a `ts` source is spliced.** Every file start — flow start, each
loop, each playlist transition — continues one wire timeline:

- Packets ahead of the file's first PCR are held until it arrives, then go
  out with the file's offset applied. They used to leave with the file's
  raw timestamps (Sky's first video PES sits at packet 14, its first PCR at
  23): ~20 550 s off the live timeline, and a DI downstream at every loop.
  The hold covers 100 ms — the longest MPEG-TS lets a PCR go unrepeated —
  of the fastest file the player paces (200 Mbps): 13 298 packets, 2.5 MB.
  It held 4096 packets, 99 ms of a 62 Mbps UHD file with 100 ms PCR
  spacing, and past that the file's opening IDR was either streamed with its
  own timestamps or, later, dropped — the video then waited a GOP for the
  next random-access point at every loop. A file that runs a second of one
  PID's PES time without a PCR carries none (MPEG-TS never allows it): that
  ends the hold at once, the elementary-stream packets held so far are
  dropped (its PSI goes on) and the rest streams unshifted; a PCR arriving
  after that still sets the offset. A file whose first PCR lies past the
  hold within that second keeps only its PSI up to the PCR, which fixes the
  offset for the rest of the file.
  The input's muxer-mode clock rewriter holds a PES that starts before its
  own first PCR for at most 2 s of PES time, then
  passes it on the source clock (`clock_rewrite_no_pcr`).
- Video starts at a random-access point. Video PES are dropped until an
  H.264 SPS / IDR, HEVC VPS / SPS / IRAP, MPEG-2 sequence header or a
  `random_access_indicator`, then the open-GOP leading pictures presented
  before it. Broadcast captures start mid-GOP; played from byte 0 those
  pictures decoded against the previous loop's references. The search
  starts dropping, so the continuation packets a file cut mid-PES opens
  with never join the previous file's truncated last PES. A dropped packet
  that carries a PCR stays as an adaptation-field-only packet. After 3 s
  without one the gate gives up and passes the video. The video PID comes
  from the file's first 512 KiB (2 MiB with `program_number`); when its PMT
  lies further in, the gate starts at the PMT only if no video has gone out
  yet.
- Every other elementary stream drops the continuation packets a file cut
  mid-PES opens with too: payload packets of a PID before its first PES
  start, which nothing can decode without the header the file lacks (a
  packet that carries a PCR stays adaptation-field-only). Passed on, they
  joined the previous file's truncated last PES at the splice — its PES
  length said bytes were still owed and the CC ran on — and every decoder
  took them for that frame's tail: a capture whose last E-AC-3 frame is
  349 of its 512 bytes, and whose first packets on that PID continue
  another frame, put a 14 ms burst of up to full scale into every
  re-encoding output at every loop. The PIDs come from the PMTs in the
  same head (a PMT further in gates only PIDs nothing has gone out on yet)
  and, until every program the PAT names has shown its PMT, every other
  PID is gated on its first packet (PSI and null aside): an MPTS played
  whole whose first PAT lies past the head (`tnt-paris-uhf-24.ts`, 1.5 MB
  in) had every ES out before its PMT named it, so nothing was gated. A PID
  that starts no PES in its first 1 024 packets is passed through from
  there.
- Each audio PID ends on a whole access unit. Before a file plays, its last
  4 MB are read and each audio PID's elementary stream is rebuilt from its
  PES there and walked frame by frame (ADTS, LATM / LOAS, MPEG audio,
  AC-3 / E-AC-3 — an E-AC-3 time slot whole); from where a frame runs past
  the file's end, nothing of that PID's payload goes out (a packet carrying
  a PCR or a DI goes adaptation-field-only), and a PES the cut falls in
  declares only what it keeps. An audio track the edge does not frame
  (AC-4, DTS) loses its last PES when that PES falls short of the length it
  declares. Every other packet leaves when it did; nothing is held back.
  The truncated frame used to reach every output at every loop: a capture
  whose AAC straddles its PES (NHK's 1seg services) opens its next loop
  mid-frame, so the edge's audio framer could not tell the frame was cut
  short and completed its 176 bytes with the next loop's first 70, a frame
  of garbage every passthrough output forwarded and every re-encode decoded
  with an error; and while the leading continuation still went out
  (above), a cut E-AC-3 frame completed with it put a burst of up to full
  scale into every RTMP and HLS re-encode, and on a TS output, whose
  replacer had filled the loop's audio hole with silence by then, took the
  whole fill back from the next loop's audio (650 ms of silence, and 0.3 s
  of programme lost, for a 320 ms hole). A file whose audio is denser than
  half a second of a 64 Mbit/s service in its last 4 MB — fewer than two
  PES of a PID there — is not judged for that PID.
- The next file's timeline starts past the previous file's last video
  decode time, not only its last audio and PCR — a capture leads its PCR by
  more video at its end than at its start, which stepped video DTS back at
  every loop.
- The base of that timeline puts the next file's first PCR 30 ms after the
  later of the previous file's last audio PTS and last PCR. That keeps
  every PID moving forward whatever the head of the next file shows, but
  it pauses each loop for as long as the next file's audio leads its PCR at
  its start. On a broadcast capture that is tens of milliseconds; ffmpeg's
  mpegts muxer starts its PCR 0.7 s ahead of its first timestamp
  (`-muxdelay`), so a file it made loops 0.7 s longer than it plays:
  `av-71.ts` (20 s; first PCR 0.721 s, audio PTS 1.400 to 21.411 s)
  restarts every 20.736 s — its last audio PTS less its first PCR, plus the
  30 ms guard, is 20.719 s, and the whole-frames move below adds the rest
  — with its audio back about 0.7 s into each lap. The per-PID terms above
  would place each PID right after its own end, but the base is the guard
  for a PID they cannot place (one whose first PES lies past the 512 KB
  head scan), so it stands; mux such a file with a smaller `-muxdelay`
  (0.1 s, say) to loop it tight.
- The previous file's last audio, PCR and PES timestamps are found
  modulo 2^33. The flow's first file maps its first PCR to 0, so a PES it
  holds from before that PCR — ffmpeg's muxer opens with audio 42 ms behind
  its first PCR — goes out just below 2^33. A plain maximum took that for
  the file's last audio: the next loop's timeline restarted a few
  milliseconds before 0 on every loop of a file longer than 10 s (the video
  and audio terms above move a target by less), the input's clock rewriter
  bridged each restart with a DI, and the next loop's own held audio left on
  the stale anchor, ~60 s back then ~59 s forward (`vh1_h264_2997i.ts`, and
  on v0.111.0, which sent that audio with its raw timestamps). Loops now
  continue one timeline.
- With PCR deadlines (the default) the next file's first PCR is scheduled
  exactly the PCR gap after the previous file's last one on the wall clock,
  with PCRs at most 35 ms apart across the gap — each sent as a full
  1316-byte datagram (the PCR and six null packets), since the UDP / RTP /
  SRT outputs re-chunk to seven packets per datagram and would otherwise
  hold a lone PCR packet until the next file's data. Re-epoching at the
  moment the file opened ran each loop ~70–85 ms ahead of real time. A
  filler whose slot passed while the previous file's pacer drained goes out
  at once rather than not at all (skipped, it left a ~53 ms PCR step at
  every loop). With `pcr_deadlines: false` each file keeps its own epoch and
  this carry does not apply.
- **An MPTS played whole** (no `program_number`) splices every program with
  one flat offset, anchored on the program whose PCR comes first in the
  file: its video starts at the random-access point. The offset is the
  smallest that keeps **every** audio and video PID and every PCR PID of
  every program moving forward past its last output timestamp — for audio
  past the end of its last PES (the longest of its last eight PES steps,
  30 ms at the least: the 30 ms alone put the next file's first AC-3 /
  HE-AAC PES inside the last; any step up to 700 ms, the longest MPEG-TS
  lets a PTS go unrepeated, counts as one PES — ffmpeg's muxer packs audio
  PES of up to 350 ms, 183 ms of AAC-LC at 128 kbps, which a step bounded
  at a video frame's 100 ms missed; and the longest recent step, not the
  last, covers a muxer alternating two- and three-frame PES that ends on the
  longer — but a step more than twice the PID's median step is a hole in the
  audio, a dropout at a capture's end or an ad splice, not a PES, and does
  not count: the offset is one shift for every program, so a 520 ms hole
  among 120 ms PES paused every program, the anchor's video included, for
  it at every loop), a frame for video, 1 ms for a PCR. Each program's PMT is reassembled
  across packets: a broadcast MPTS PMT past ~180 bytes (a dozen ES with
  their descriptors), read off one packet, named no PCR_PID and no ES, and
  the splice fell back to the PAT's first program. The terms used to come
  from the PAT's first program alone — on 770_H program 4010, whose clock
  runs 1.2 s ahead of the anchor's (4070) — which put every loop 1.2 s out,
  a 1.27 s PCR gap in every program but the anchor; anchored on one
  program, another whose audio ran longer overlapped itself at every loop.
  Every other program's PCR PID gets its own filler PCRs across the splice,
  its gap cut into steps of at most 35 ms over the same wall time (a
  program whose gap differs from the anchor's by the file's structure —
  770_H program 4030, +29 ms — has it spread, not left as one step past
  40 ms). Measured on Spain (6 programs) and 770_H (10), passthrough:
  every program's PCR steps ≤ 32.6 ms across the loop, with no DI at the
  loop and no backward PTS / DTS. The price of one flat offset is a gap:
  each program pauses for as long as the program that needs the most
  (Spain program 186: its audio's next PES 340 ms after its last, 220 ms
  of silence — set there by program 190's video, whose decode time runs
  254 ms further ahead of its PCR at the file's end than at its start;
  per-program offsets would need per-program pacing, since every program
  shares the one packet clock). A program **transcoded** out of such an
  MPTS fills that pause with silence as its clock passes it (see
  [transcoding](transcoding.md), "A gap is filled as the program's clock
  passes it"): it used to be encoded in one late burst when the next audio
  arrived, which raised the transcode PCR delay at every loop (Spain
  +163–182 ms, 770_H +274–290 ms) and pushed the video's T-STD residency
  past 1 s. To loop one program of an MPTS, `program_number` on the input
  is still the cleaner choice: the program is then the anchor and nothing
  else constrains its splice.
- **Whole audio frames across a splice.** The splice target is then moved
  by less than one audio frame so each audio PID's step across it — its
  last PES start to the next file's first — is a whole number of that
  PID's access units (the frame length as the previous file played it,
  else off the next file's head; the move that serves the most PIDs, the
  smallest such). A gap that is not whole frames turns a re-encoder's
  frame grid against the source's at every loop: each re-encoded frame
  leaves when the source frame holding its last sample arrives, and that
  wait moves by the gap's remainder — arrival minus media stepped −18 to
  −22 ms at each loop on Spain MP2 → MP2, and −8 ms on Sky AAC. At most one
  frame (21–32 ms) of pause is added. The video's step across the splice
  is then not always whole video frames (770_H program 4030: 18.8 frames
  at 50 fps, 16.8 between DTS) — a receiver presents the next file's
  pictures on a phase shifted by part of a frame, which a re-encoder
  ignores (its output PTS carry the source's). The transcoder's frame-rate
  meter leaves such a step out rather than read it as a cadence change.
- **PSI across a splice.** A file's PAT / PMT cadence stops at its last
  table and restarts at its first: the tail after the last, the splice and
  the head before the first left 893 ms of PAT on Spain (the file repeats
  it every 475 ms) and 955 ms of PMT on 770_H, against TR 101 290's 500 ms.
  The rewriter's PSI_RR guard cannot help — it latches off on an MPTS,
  runs before an output's program filter and re-emits only after 500 ms
  have passed. So from the moment a file opens until it sends a table
  itself (3 s at most), the player sends that table's last copy again
  whenever 300 ms have gone by since it last went out — in the splice's
  filler datagrams or ahead of the next file's packets, CC continued. The
  margin is the outputs': a program-filtered output keeps only its
  program's packets of each filler datagram and re-chunks them into
  7-packet datagrams, so across a splice a lone table waits for six more
  (Spain program 186's copies arrived up to 131 ms after their deadline
  when due at 400 ms).
  Within a file nothing is added. The copy is of the table in force: a PAT
  or PMT announcing the table the source will apply next
  (`current_next_indicator` 0) is never the one repeated, nor does it count
  as the new file sending its table. A playlist file whose PAT drops a PMT
  PID drops that table at once. A table the new file has started to send is
  not repeated until that unit is through — a copy of the old one landing
  between the packets of a multi-packet PMT on the same PID cut the new
  section short, and the receiver kept the old PMT for a whole interval.
  Only a TS file's own tables are repeated, and only into the TS file after
  it: an MP4 or image file (whose TS this input muxes itself) forgets them.
  Kept across one, the last TS file's PAT and PMT — seconds old, so due at
  once — went out at the next TS file's head describing neither, and a
  receiver version-keyed on that PMT ignored the new file's own when it
  carried the same version. Byte-rate mode (`pcr_deadlines: false`) has no
  deadlines to time it by and does not repeat.
- **Continuity at flow start.** Before any payload has gone out on a PID,
  the first adaptation-field-only packet's CC starts that PID's sequence.
  The file-start video gate's PCR carriers (the video PES it drops,
  stripped to their adaptation field) used to keep their source CCs — 12
  continuity errors on Sky's video PID in the first half second of every
  flow start.

Expect up to about a second of held picture at each loop point of a
capture that starts mid-GOP (the audio keeps playing) instead of corrupt
pictures.

**Media library directory** — the on-disk location where uploaded files
are stored on the edge. Resolution order:

1. `BILBYCAST_MEDIA_DIR` env var (recommended for production — pin a specific directory).
2. `$XDG_DATA_HOME/bilbycast/media/`.
3. `$HOME/.bilbycast/media/`.
4. `./media/` (cwd fallback).

> **Packaged installs** pin `BILBYCAST_MEDIA_DIR` (and `BILBYCAST_REPLAY_DIR`)
> to `<data-root>/{media,replay}` (default `/var/lib/bilbycast/edge/…`) in
> `/etc/bilbycast/edge.env` and create those dirs owned by the `bilbycast`
> service account. This is deliberate: the `bilbycast` system user typically
> has no writable home, so the `$HOME`-based fallbacks (steps 2–3) resolve to
> a path the service can't create — every upload then fails with
> `Permission denied (os error 13)`. If you create the service user by hand
> (outside `install-edge.sh`), set `BILBYCAST_MEDIA_DIR` yourself.

**Media-player rollback levers.** Three behaviours are **on by default** and
can be turned off so one node can be reverted without rolling back a release.
These are rollback levers, not feature switches — turning them *on* does
nothing, because on is already the default. Two are now **config fields**;
the third was withdrawn.

| Setting | Scope | Effect when set to `false` |
|---------|-------|----------------------------|
| `operator_control` | per media-player input | Pins **this** input to the legacy sequential playout loop. The edge answers `media_player_control_unavailable` for a `Next` issued against it. |
| `tuning.media_player_controller` | node-wide | Same, for every media-player input that sets no `operator_control` of its own — **and** the edge stops advertising the `media-player-control-v1` capability. Because the manager gates its playlist **Next** button on that capability, the button disappears node-wide while the edge looks otherwise healthy. That is the honest behaviour (the button would refuse anyway), but it is worth knowing before you flip it. |
| `pcr_deadlines` | per media-player input | Paces **this** input's TS playout from the legacy byte-rate estimate instead of deadlines anchored on the asset's own PCR. Use where one asset paces badly — a spliced file whose PCR steps mid-asset — without moving the rest of the node. |
| `tuning.media_player_pcr_deadlines` | node-wide | Same, for every media-player input that sets no `pcr_deadlines` of its own. Use where the *host* is the problem — a stalling disk, a clock step. |

Resolution order for both pairs: **per-input field → `tuning` → the deprecated
environment variable → on.** `BILBYCAST_MEDIA_PLAYER_CONTROLLER` and
`BILBYCAST_MEDIA_PLAYER_PCR_DEADLINES` are still read for one release, *below*
the config field, and a node that sets either raises a Warning
`deprecated_env_var` event naming the replacement. Set the config field
instead: Manager → node → Configure → **Tuning → Media Player**, gated on the
`media_player_tuning` capability.

Unlike the environment variables they replace, these are re-applied on the
config push and read when an input next starts, so **restarting the flow**
applies them — no node restart, and no `systemd-run` / `nohup` relaunch to get
wrong.

> **`BILBYCAST_MEDIA_PLAYER_INCREMENTAL_MP4` has been removed** and has no
> config field, deliberately. It selected the whole-file MP4/MOV demux, which
> holds an entire asset in memory — a 4 GiB asset is a 4 GiB resident spike,
> and that was the principal driver of the media-player OOM the bounded reader
> was written to fix. A control whose "off" position is a known out-of-memory
> does not belong on an operator's screen, so it was withdrawn rather than
> migrated with its two siblings. It survives in debug builds only, for
> diagnosing a suspected incremental-reader defect; a release binary ignores it
> and reports it as removed at startup.

Files are written `0644`. Per-asset cap: **4 GiB** (`MAX_FILE_BYTES`).
Library cap: **16 GiB** total (`MAX_TOTAL_BYTES`). Partial uploads stage
under `<media_dir>/.tmp/<name>.<session_id>` and are reaped after 1 hour
of inactivity.

**Asset manifests (content-based kind detection).** After each upload the
edge probes the new file and writes a small JSON *manifest* describing what
it actually is — the source **kind is detected from the bytes, not the
filename extension**. A `.mov` that is really an MP4 resolves to kind `mp4`;
a file that matches none of the three supported kinds (MP4/MOV, TS File,
Still Image) is reported as `unsupported` rather than mis-played. The manifest
also carries container facts (format, duration, TS packet stride), per-stream
codec / resolution / frame-rate / audio layout, and a `compatibility` block
the manager renders as a kind badge and (from Phase 2) the playlist planner
consumes.

Manifests are cached as sidecar files under `<media_dir>/.manifests/<name>.json`.
That directory is a dotfile, so it never appears in the operator library
listing and never counts against the 16 GiB quota. A sidecar is invalidated
and the file re-probed automatically whenever the file's size or mtime
changes (the edge's atomic-rename upload always changes at least one), or when
the manifest schema version moves. Probing is bounded, runs off the real-time
path, and parses the MP4 `moov` header or image header only — it never decodes
video and never blocks the upload's completion ACK.

WS commands (manager → edge): `inspect_media { name }` returns the cached-or-
freshly-probed manifest (`{ "manifest": … }`, or `manifest: null` when the file
is absent); `reprobe_media { name }` forces a fresh probe, replacing the
sidecar. Probe outcomes carry stable `error_code`s: `media_asset_kind_unsupported`
(matched no supported kind), `media_asset_mp4_unusable` (recognised MP4 but
fragmented or no H.264/AAC track), `media_asset_probe_io` (unreadable).

**Uploading files** — the manager UI's input modal exposes a *Manage Files
(this node)* panel that hosts the chosen file, splits it into 1 MiB
chunks, and POSTs each chunk to
`POST /api/v1/nodes/{id}/media/upload`. The manager forwards each chunk
to the edge as the `upload_media_chunk` WebSocket command; the edge
streams chunks into a staging file and atomically renames on the final
chunk (which also `fsync`s for durability). The manager allows up to 60 s
per chunk ACK (longer than the default 10 s command budget) so that the
final-chunk fsync doesn't trip on slow disks. List and delete are also
exposed as `GET /api/v1/nodes/{id}/media` and
`DELETE /api/v1/nodes/{id}/media/{name}` (idempotent — `{deleted: false}`
when the file was already absent).

**Behaviour when a referenced file is missing** — the engine emits a
Critical `flow`-category event with the open error, sleeps 2 seconds,
and advances to the next source. There is no automatic in-input
fallback; pair the media player with a live primary on a PID-bus
Hitless leg if you need automatic cutover.

### TestPattern Input

Generates a synthetic colour-bars-and-tone test pattern as an
MPEG-TS stream with H.264 video and AAC audio. Useful for
end-to-end pipeline tests, smoke-testing newly-deployed flows, and
exercising downstream gear without a real source.

```json
{
  "type": "test_pattern",
  "id": "in-test",
  "name": "Test pattern",
  "width": 1920,
  "height": 1080,
  "fps": 50,
  "video_bitrate_kbps": 8000,
  "audio_enabled": true,
  "tone_hz": 1000.0,
  "tone_dbfs": -20.0,
  "av_sync_marker": false
}
```

**The JSON above overrides the defaults.** The built-in defaults are
deliberately cheap — **720p25 at 2 Mbps** — so a smoke test costs almost
nothing on a node that is also carrying real feeds. Set `width` / `height` /
`fps` / `video_bitrate_kbps` explicitly whenever the resolution of the test
matters: the values shown above give 1080p50 at 8 Mbps, which is what you want
when the pattern is standing in for a 3G-SDI contribution feed. `3840` × `2160`
works too for UHD.

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `type` | string | — | Always `"test_pattern"`. |
| `width` | u16 | `1280` | Video width in pixels. Must be an even number in 64–7680. |
| `height` | u16 | `720` | Video height in pixels. Must be an even number in 64–4320. |
| `fps` | u16 | `25` | Frame rate. Range `[1, 60]`. |
| `video_bitrate_kbps` | u32 | `2000` | Target video bitrate. |
| `audio_enabled` | bool | `true` | When `false`, emits a video-only TS. |
| `audio_channels` | u8 | `2` | Channels to synthesise: `1` (mono), `2` (stereo), `6` (5.1), `8` (7.1). AAC-native configurations only — `7` has no AAC channel mode and is rejected at save time rather than failing at encoder open. Ignored when `audio_enabled = false`. Not to be confused with the SDI input's `audio_channels`, whose legal set is 0/2/8/16. |
| `audio_content` | string | `"tone"` | What each channel carries. `"tone"` — the same sine on every channel (classic line-up). `"channel_ident"` — each channel announces its own 1-based number so channels can be told apart by ear: a spoken digit where a voice clip is present, otherwise N counted beeps per cycle. See [`testgen-voice.md`](testgen-voice.md), which also covers the companion `channel_ident_layout` (`"sequential"`, the default, one channel per second so the numbers survive a downmix; `"simultaneous"`, every channel at once, better when soloing). |
| `tone_hz` | f32 | `1000.0` | Audio tone frequency. Range `[50, 8000]`. |
| `tone_dbfs` | f32 | `-20.0` | Audio level in dBFS. Range `[-60, 0]`. `-20 dBFS` is the broadcast reference level. |
| `screen_id` | string | unset | Identifier burned in large near the top of the frame so several generators are told apart on a multiviewer. Rendered uppercase; characters outside `A–Z`, `0–9`, space, `-`, `.` and `:` are dropped. Max 32 characters. Unset means no label — the timecode and bouncing box still prove liveness. |
| `av_sync_marker` | bool | `false` | A/V-sync test mode (EBU R 49 / SMPTE 2-pop style). When `true`, the tone gates into a ~80 ms burst on the timecode second boundary and a luma flash patch appears next to the timecode on the same frames. Offset between audible pip and visible flash reads off directly as A/V skew. Requires `audio_enabled = true` — a silent flash has no audio reference to align against, and the combination is rejected. Overrides `audio_content` while it is on. |
| `av_sync_style` | string | `"flash"` | Visual style of that marker. `"flash"` — corner luma patch flashing on the beep (EBU R 49 / 2-pop). `"sweep"` — a dot orbits a ring once per second and the beep fires as it crosses 12 o'clock, so skew is read off the dot's position when you hear the pip. |
| `ts_packets_per_datagram` | u16 | `7` | How many 188-byte MPEG-TS packets the generator bundles into each UDP datagram on the flow broadcast channel and the QUIC/UDP tunnel path (both forward each datagram unchanged). `7 × 188 = 1316 B` is the standard / SRT datagram size. Range `[1, 348]` (`348 × 188 = 65 424 B`, the largest that fits one UDP datagram; `0` is rejected). **Lower** it (e.g. `4`–`5`) for constrained / low-MTU internet or cellular paths where a big datagram IP-fragments and drops; **raise** it (`8`+) to test jumbo datagrams on a LAN. Independent of any downstream UDP/RTP/SRT output, which re-chunks to its own fixed 1316 B wire size. |

Requires the edge build to include the `media-codecs` and
`fdk-aac` features (both on by default). Software-encoded — counts
against the resource budget like any other transcoding flow.

### Bonded Input

Receives a media flow over the bilbycast multi-path bonding stack
— the Rust replacement for appliances like Peplink/SpeedFusion in
broadcast contribution paths. Multiple network paths are aggregated
for throughput and failover; the bonded receiver reorders into a
single ordered TS stream.

```json
{
  "type": "bonded",
  "id": "in-bonded",
  "name": "Bonded receive",
  "bond_flow_id": 42,
  "paths": [
    { "id": 0, "name": "lte-0", "transport": { "type": "udp", "bind": "0.0.0.0:5500" } },
    { "id": 1, "name": "lte-1", "transport": { "type": "udp", "bind": "0.0.0.0:5501" } }
  ],
  "hold_ms": 500,
  "encryption_key": "<64 hex chars>"
}
```

`bond_flow_id` and `paths` are required and must match the sender end;
addresses are per-leg, inside `paths[].transport`. `encryption_key` is the
shared 64-hex-char (32-byte) AEAD key — there is no `local_addr` or `psk`
field on a bonded input. The key covers UDP and relay legs; it cannot
cover a RIST leg, so a keyed bond with one is refused on every write route
and, held in a config already, does not start (Critical
`bond_rist_leg_unencrypted`).

The full Bonded protocol — path adapters, link selection, latency
budget, FEC — is covered in [`bilbycast-bonding/CLAUDE.md`](../../bilbycast-bonding/CLAUDE.md)
and [`docs/bonding.md`](bonding.md). The bonded sender at the
other end uses the matching [Bonded Output](#bonded-output).

### Mosaic Input (multiviewer wall, `multiviewer` feature)

Composites N **node-local** inputs into one canvas and publishes the result as a
fresh MPEG-TS feed, so a multiviewer wall is an ordinary flow source: it
restreams over SRT/RTP/UDP/WebRTC/CMAF, records, nests inside another wall, and
produces thumbnails, with no new output code. It is the first input type in the
tree that consumes other inputs.

**A wall carries pictures only.** The composited TS has a video PID and nothing
else — the PMT declares no audio, deliberately, because an announced audio PID
that never carries a packet makes receivers wait for audio that is not coming
and makes every downstream A/V check report a fault that is not one. Tile
ingest drops non-video access units for the same reason. Embedded audio and
rasterised audio metering are phase 2.

```json
{
  "id": "wall-1",
  "name": "Gallery wall",
  "type": "mosaic",
  "width": 1920,
  "height": 1080,
  "fps": 25,
  "video_bitrate_kbps": 8000,
  "codec": "h264_auto",
  "tiles": [
    { "id": "t1", "source_input_id": "cam-1", "x": 0,   "y": 0,   "width": 960, "height": 540, "label": "CAM 1" },
    { "id": "t2", "source_input_id": "cam-2", "x": 960, "y": 0,   "width": 960, "height": 540, "label": "CAM 2" },
    { "id": "t3", "source_input_id": "cam-3", "x": 0,   "y": 540, "width": 960, "height": 540, "label": "CAM 3" },
    { "id": "t4", "source_input_id": null,    "x": 960, "y": 540, "width": 960, "height": 540, "label": "SPARE" }
  ]
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"mosaic"`. |
| `width` / `height` | u32 | No | `1920` / `1080` | Canvas size. Both must be **even** (every 4:2:0 encoder needs it) and **capped at 1920×1080** — the phase-1 ceiling, mirroring the display output's CPU-blit limit. Nobody has measured the stream-head shape at UHD, so raising it is gated on that measurement rather than on an argument. |
| `fps` | u16 | No | `25` | The **canvas's own** cadence, deliberately independent of any source's rate: the compositor samples each tile's newest frame at every tick, so a slower tile repeats and a faster one is decimated. Neither is an error and neither may stall the canvas. Range 1–60. |
| `video_bitrate_kbps` | u32 | No | `8000` | Target bitrate for the composited stream. Range 100–200000. |
| `codec` | string | No | `"h264_auto"` | Accepts the same names as an output's `video_encode.codec` — `h264_auto`, `hevc_auto`, `x264`, `x265`, `h264_qsv`, `h264_vaapi`, `h264_nvenc`, `h264_rkmpp`, … The canvas resolves it against the host's probed encoders, hardware first and CPU last. An unrecognised name is refused at save time, as is an explicit backend this build was not compiled with. Max 64 characters. Not honoured before v0.106.0 — the compositor opened the first backend `select_video_backend()` resolved and the configured name reached nothing (#129). |
| `tiles` | array | Yes | - | 1–64 tiles. The ceiling is not tidiness: each tile is an independent decode + scale task with its own buffer, so cost is linear in tile count and paid on a node that is also carrying the feeds being watched. |
| `tiles[].id` | string | **Yes** | - | Stable identity, 1–64 characters. Routing keys on it, so renaming a tile cannot silently re-point a signal. |
| `tiles[].source_input_id` | string / null | No | `null` | The node-local input id feeding this tile. `null` renders the tile as `UNASSIGNED` rather than leaving a hole. 1–64 characters when set. |
| `tiles[].x` / `.y` / `.width` / `.height` | u32 | **Yes** | - | Tile rectangle in canvas pixels. Zero width or height is rejected, and the rectangle must fit inside the canvas. No even alignment is required — the canvas is packed BGRA8, which has no chroma sub-sampling. |
| `tiles[].z` | i32 | No | `0` | Paint order; higher is drawn later, therefore on top. Overlap is legal and reported, never refused — it is how a picture-in-picture is built. |
| `tiles[].label` | string | No | `""` | Operator-facing label burned into the tile. Max 64 characters; empty means no label. |

> **`tiles[].id`, `x`, `y`, `width` and `height` have no serde default.** Omit
> one and the *whole config file* fails to deserialise, before mosaic
> validation ever runs — the error will name the JSON path, not the tile.

**Build requirements, and they are two.** The `multiviewer` Cargo feature is
**off by default**, and it is not sufficient on its own: the flow bus carries
MPEG-TS, so a composite reaches an output only by being encoded and muxed, and
a default build has no video encoder at all. A binary with `multiviewer` but no
`video-encoder-*` compiles and then refuses at flow start with a message naming
the rebuild.

```bash
cargo build --release --features "multiviewer,video-encoder-x264"    # GPL v2+
cargo build --release --features "multiviewer,video-encoder-nvenc"   # LGPL-clean
```

**All three published release artefacts** (`*-x86_64-linux-full`,
`*-aarch64-linux-full`, `*-aarch64-linux-rockchip`) are built with
`multiviewer` alongside a full encoder bundle, and the release workflow asserts
both halves on every artefact, so a node running any published binary always
advertises the `mv-compositor` capability. That bit is a property of the
binary, not of the host — it is gated on an encoder resolving at **build**
time, not on any runtime probe.

Full reference — telemetry counters, the `mosaic_*` events, tile liveness
badges, and why the canvas is BGRA rather than YUV: [`multiviewer.md`](multiviewer.md).

### SDI Input (Blackmagic DeckLink)

Captures SDI directly off a Blackmagic **DeckLink** card — video plus
embedded audio — encodes in-process and publishes a standard A+V
MPEG-TS flow, with no external SDI→IP converter in the path. Gated on
the `sdi-decklink` Cargo feature (default **off**); the schema is
always present so configs round-trip on builds without it.

```json
{
  "type": "sdi",
  "id": "sdi1",
  "name": "SDI 1",
  "device": "DeckLink Quad (1)",
  "format": "auto",
  "pixel_format": "uyvy422",
  "audio_channels": 2,
  "video_encode": {
    "codec": "h264_nvenc", "chroma": "yuv420p",
    "tune": "", "preset": "fast", "rate_control": "cbr",
    "bitrate_kbps": 10000, "gop_size": 50
  }
}
```

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `type` | string | — | Always `"sdi"`. |
| `device` | string | — | **Required**, non-empty. DeckLink display name as listed by the boot probe and [`HealthPayload.sdi_devices[]`](metrics.md#sdi-telemetry-sdi_stats--sdi_devices), e.g. `"DeckLink Quad (1)"`. |
| `format` | string | `"auto"` | `"auto"` (card input-format detection) or a DeckLink mode FourCC (`"Hi50"`, `"Hp25"`, …). **Use `auto`.** A forced mode that mismatches the source makes the card report no signal and emit bars — a self-inflicted outage that looks like a cable fault. |
| `pixel_format` | string | `"uyvy422"` | `"uyvy422"` (8-bit) is the only implemented format. `"v210"` parses but is **rejected at config load** — there is no 10-bit unpacker. |
| `audio_channels` | u8 | `2` | Embedded-audio channels to capture. Must be `0`, `2`, `8` or `16`; `0` = video-only. 8/16 are implemented but not hardware-verified. |
| `video_encode` | object | — | **Mandatory** (as for MXL video / ST 2110-20). Standard [`video_encode`](transcoding.md) schema. `chroma` must be `yuv420p` or `yuv422p` and `bit_depth` must be `8` — a constraint of the *capture format* (8-bit 4:2:2), not of any encoder: every backend is reachable, including `h264_auto` / `hevc_auto`. |
| `audio_encode` | object | *(AAC-LC)* | Optional. **AAC family only** — `aac_lc` / `he_aac_v1` / `he_aac_v2`. Unset gives an AAC-LC default so the flow carries sound. Any other codec warns and the flow continues **video-only** rather than dying. |
| `pid_overrides` | map | — | Accepted and validated, but **not applied on the SDI path today** — `sdi_io` runs no ingress post-process stage. Set PIDs on the output instead (`pid_map`). |

Validation rejects at config load — not mid-show — `v210`, `bit_depth: 10`,
`chroma: yuv444p`, an empty `device`, and channel counts outside
{0, 2, 8, 16}.

**Clocking.** SDI needs **no PTP** and the flow's master clock is never
consulted on this path: every timestamp comes from the card. The flow
resolves to the `wallclock` master-clock kind. Note that two SDI ports
are *not* co-clocked unless the card is genlocked — they cannot play
together in one output program, which can only switch between them as a
whole. See
[`sdi.md`](sdi.md#clocking-the-card-is-the-clock).

**Signal loss does not stop the stream** — the card keeps delivering
frames (bars/black) with the cable out, and the edge keeps encoding
them deliberately, because holding the transport stream up is what
downstream wants. This means bitrate and `state` read healthy on a dead
feed; `InputStats.sdi_stats.signal_present` is the only honest
indicator. That distinction is the entire reason this path talks to the
Blackmagic SDK rather than FFmpeg's `decklink` avdevice.

Build prereqs, the per-port health payload, event catalogue, hardware
gotchas (connector↔device interleaving on Quad cards) and verification
recipes: [`docs/sdi.md`](sdi.md).

### MXL Inputs (`mxl_video` / `mxl_audio` / `mxl_anc`)

Consume an EBU / Linux Foundation **Media eXchange Layer** (MXL) flow
off the same-host shared-memory bus and republish it onto the flow's
broadcast channel. Three variants mirror the ST 2110-20/-30/-40 pattern.
Gated on the `mxl` Cargo feature (default **off**, heavy build prereqs —
see [`../../bilbycast-mxl-rs/CLAUDE.md`](../../bilbycast-mxl-rs/CLAUDE.md)); the
schema is always present so configs round-trip on builds without it.
**MXL is PTP-disciplined**: under the default `auto` policy an MXL flow
resolves to the `ptp` master-clock kind. Nothing currently *rejects* an
explicit override — a flow carrying `"master_clock": {"kind": "wallclock"}`
validates and runs on wallclock, which will not track the MXL domain, so do
not set it. The
boot probe `dlopen`s `libmxl.so` and only advertises the `mxl-video` /
`mxl-audio` / `mxl-anc` capability bits on success.

> **Implementation status.** The **video** bridge (V210 ↔ H.264/HEVC) is
> implemented in both directions. The **audio** codec bridge is a known
> TODO (see [`mxl-integration-plan.md`](mxl-integration-plan.md)) — the
> config and schema exist, but the essence path is not complete.

```json
{
  "type": "mxl_video",
  "id": "mxl-in1",
  "name": "MXL camera 1",
  "domain_path": "/dev/shm/mxl-domain",
  "flow_name": "cam1-video",
  "width": 1920,
  "height": 1080,
  "frame_rate_num": 30000,
  "frame_rate_den": 1001,
  "clock_domain": 0,
  "video_encode": {
    "codec": "h264_nvenc", "chroma": "yuv422p", "bit_depth": 10,
    "preset": "fast", "rate_control": "cbr", "bitrate_kbps": 20000, "gop_size": 30
  }
}
```

All three variants share the MXL domain reference:

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `type` | string | — | `"mxl_video"`, `"mxl_audio"` or `"mxl_anc"`. |
| `domain_path` | string | — | **Required.** MXL domain directory, typically `/dev/shm/<name>`. Put it on tmpfs/ramfs. Nothing checks the path, so no event says when it is not (`mxl_domain_not_tmpfs` was never implemented; at boot the edge only logs whether `/dev/shm` is tmpfs). |
| `flow_name` | string | — | **Required.** libmxl flow name to consume. |
| `clock_domain` | u8 | *(inherits flow)* | PTP clock domain `0..=127`. |

`mxl_video` adds `width`, `height`, `frame_rate_num`, `frame_rate_den`,
and a **mandatory** [`video_encode`](transcoding.md) block (a
feature-gated backend must be compiled in) — it decodes V210 grains to
planar 4:2:2 10-bit and encodes to MPEG-TS, exactly like ST 2110-20.
`mxl_audio` adds `channels` (1/2/4/8/16, default 2), `packet_time_us`
(default 1000, ST 2110-30 PM-compatible), and optional
`transcode` / `audio_encode` blocks (same shape as ST 2110-30).
`mxl_anc` carries only the domain reference + `clock_domain`.

Architecture rationale + integration plan:
[`mxl-integration-plan.md`](mxl-integration-plan.md); handoff notes:
[`mxl-handoff.md`](mxl-handoff.md).

---

## Output Types

Each entry in the top-level `outputs` array is an `OutputConfig` with `id`, `name`, and protocol-specific fields (enum-tagged by `type`). Outputs are independent top-level entities that exist whether or not they are assigned to a flow. They are managed via REST at `/api/v1/outputs` (CRUD) and via manager WebSocket commands.

All outputs share `id`, `name`, `active` (boolean, default `true`, see below) and
`group` (string, max 64 chars, default `null` — free-form tag for UI grouping).

**`active` says whether the output may have a task.** A passive output stays
listed in its flow's `output_ids`, stays persisted and keeps its port claim, but
has no task: it sends nothing, and no hot route starts it. Only two things change
the flag on an existing output: the `activate_output` manager command, which the
Switcher sends, and `POST /api/v1/outputs/{output_id}/active`. Both:

- act on the running flow that lists the output, with the definition as it stands
  in the config at that moment, resolved as at flow start (so a flow-invalid
  `epoch_lock` is stripped here too). `flow_id` on `activate_output` is only a hint
  and may be empty;
- change only the flag when no running flow lists the output, and flow start
  honours it;
- persist the flag.

**What a press on can report.** A start the engine refuses (this build does not
carry the output type, or an MXL host's libmxl probe failed) answers
`error_code: output_activate_failed` (HTTP 500 on the REST route) and raises a
Warning event of that code, with the flag left as it was: the same refusal at the
flow's next start would take the whole flow off air.

A socket failure is not reported this way. An output opens its socket on its own
task, after the ack, and a passive output's port claim is a check against this
node's own config, not a held socket. So a UDP output whose `bind_addr` port is
held by another process acks success, its task logs the error and exits, and the
flag says on with nothing sending. Pressing on again retries the start.

Everything else keeps the stored flag: a whole-config `update_config` push,
`update_output` and `PUT /api/v1/outputs/{output_id}`, `add_output` naming an id
the node already has, and an IS-05 sender activation. So an edit to a passive
output only persists, and activation later starts the edited definition; and a
stale `active` in the copy of the config the manager replays cannot switch an
on-air output off or a passive one on. A reconcile (`update_flow`, `update_config`)
stops a task it finds running for a passive output.

Creation takes the value given: `create_output`, `POST /api/v1/outputs`,
`add_output` with a new id, and an id a whole-config push adds. So does node-local
whole replacement, as for inputs: `config.json` at boot,
`POST /api/v1/config/reload` and `PUT /api/v1/config`.

**A press during a whole-config push.** `update_config` decides its diff on the
flag as it read it when the push began, and holds no lock while it runs. A press
landing in that window is kept in the config, because the commit re-applies each
output's flag from the live config, but the runtime may disagree until the next
push or press reconciles it: the diff can stop an output just switched on, or
start one just switched off. A press on for an output whose definition the push is
replacing can start the old definition while the old task stops. The diff's own
start is then refused as already running, the commit stores the new definition,
and a later push sees nothing to change, so that output keeps its old definition
until it is switched off and on or its flow restarts. A press while a flow is
restarting changes only the flag, and the rebuild can bring the output up in its
earlier state until the same reconcile. `activate_input` lives with the same
narrow race.

### RTP Output

Sends RTP-wrapped MPEG-TS packets to a unicast or multicast destination. Supports SMPTE 2022-1 FEC encoding.

Every datagram carries seven TS packets (1328 bytes with its RTP header) under the output's own SSRC and sequence numbers, whatever sizes the flow delivers them in: the output re-cuts the flow's TS, raw TS and RTP alike, stripping an RTP datagram's whole upstream header. A tail of fewer than seven packets waits for the bytes after it (the next datagram, or the flow's keepalive through a gap), so once a short datagram — a Take's PAT and PMT, a slate's loop-splice remainder, a datagram `program_number` or a PID rewrite thinned — has shifted the cut, each datagram can wait up to one upstream datagram's interval longer. Each carries the RTP timestamp of the datagram its first byte came from. An RTP payload that is not whole TS packets (an essence) goes out as it came, one datagram for each. Until 2026-11 an RTP-framed flow went out datagram for datagram, so its short datagrams went out short and cost their FEC groups their protection.

```json
{
  "type": "rtp",
  "id": "rtp-out-1",
  "name": "Local Playout",
  "dest_addr": "192.168.1.50:5004",
  "bind_addr": "192.168.1.100:0",
  "interface_addr": "192.168.1.100",
  "fec_encode": {
    "columns": 8,
    "rows": 8
  },
  "dscp": 46
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rtp"`. |
| `id` | string | Yes | - | Unique output ID. Cannot be empty. |
| `name` | string | Yes | - | Human-readable display name. |
| `dest_addr` | string | Yes | - | Destination socket address (`ip:port`). For multicast, use the group address (e.g., `"239.1.2.1:5004"`). IPv6: `"[::1]:5004"`. |
| `bind_addr` | string | No | `"0.0.0.0:0"` | Source bind address. Use to control the source IP/port of outgoing packets. Must be same address family as `dest_addr`. |
| `interface_addr` | string | No | `null` | Network interface IP for multicast send. Must be same address family as `dest_addr`. |
| `fec_encode` | object | No | `null` | SMPTE 2022-1 FEC encode parameters. See [FEC Configuration](#smpte-2022-1-fec-configuration). |
| `dscp` | integer | No | `46` | DSCP value for QoS marking (RP 2129 C10). Range 0-63. Default 46 = Expedited Forwarding (RFC 4594). |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. `null` = full MPTS passthrough; `Some(N)` = forward only program N as a rewritten single-program TS. Applied before FEC, so the receiver's FEC protects the filtered SPTS. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `delay` | object | No | `null` | Output delay for stream synchronization. See [Output delay](#output-delay). Modes: `{"mode":"fixed","ms":N}` and `{"mode":"target_ms","ms":N}` (the same delay: each packet leaves `ms` after the input received it); `{"mode":"target_frames","frames":N,"fallback_ms":M}` (that many video frames at the detected frame rate). |
| `egress_pacing` | string | No | auto | Egress pacing model for the wire emitter: `"forward"` (emit at input cadence, no re-pacing; lowest latency, recommended for clean upstreams), `"pcr"` (open-loop re-pacing at PCR-implied instants, for SMPTE 2022-7 dual-leg coherence / strict-T-STD receivers / bond-reassembled cadence), `"servo"` (closed-loop release-rate servo for a genuinely bursty unpaced ingress). **Unset = auto**: resolves to `"pcr"` when the flow has a `bonded` input, else `"forward"` (see [Egress pacing auto-resolution](#egress-pacing-auto-resolution)). A bounded residence cap guards against latency runaway in every mode. Manager-configurable; UI gated on the `egress_pacing` capability. An output with `video_encode` follows the same rule, and the edge raises `egress_pcr_accuracy_exceeded` when its PCR send jitter is above 30 ms — see [Outputs that re-encode video](#outputs-that-re-encode-video). |
| `cbr_pad_to_kbps` | integer | No | `null` | Pad the output to a constant wire bitrate (kbps) by injecting PID `0x1FFF` NULL packets between the transcoder pipeline and the wire emitter, so the rate is stable regardless of the encoder's natural VBR output — for downstream multiplexers and legacy receivers that expect CBR. Range **1000–1000000**. When the output declares `audio_encode.bitrate_kbps` and/or `video_encode.bitrate_kbps`, the target must exceed their sum by at least **5 %**: a target at or below the encoder budget would never inject a single NULL, so it is rejected at save time rather than silently doing nothing. **Incompatible with `epoch_lock`** — see [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment). |
| `egress_buffer_ms` | integer | No | `null` | Servo de-jitter cushion (ms of content). **Only valid with `egress_pacing: "servo"`** — rejected otherwise. Seeds and holds ~this much content in the egress queue, absorbing arrival jitter at the cost of that latency. Range 20-2000. `null` = no cushion (servo rate-trims only). |
| `epoch_lock` | object | No | `null` | Epoch-locked egress — release this output's datagrams on a **group-shared timeline** so independent nodes forwarding the same feed emit the same content at the same wall instant. See [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment). |

**Validation rules:**
- `id` cannot be empty.
- `dest_addr`, `bind_addr`, and `interface_addr` must all use the same address family.
- `dscp` must be 0-63.
- `program_number` must be `> 0` if set (program_number 0 is reserved for the NIT).
- `delay`: `fixed` ms 0-10000; `target_ms` ms 1-10000; `target_frames` frames 0.01-300, fallback_ms 0-10000. Refused where a write brings or changes it (see [Output delay](#output-delay)); a `config.json` already holding one outside these loads.
- `egress_buffer_ms` requires `egress_pacing: "servo"` and must be 20-2000 ms.
- `epoch_lock` requires an explicit `egress_pacing: "pcr"` and a flow that satisfies every condition in [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment).

#### Output delay

The `delay` block on a UDP, RTP, SRT or RIST output holds each packet in a
per-output buffer and releases it a set time after **the input received
it** (`recv_time_us + delay`). Use it to line up parallel outputs whose
processing differs, a clean feed beside a commentary-processed one for
instance.

An RTMP, WebRTC (WHIP / WHEP) or replay input stamps its packets on the
Unix wall clock rather than the node's monotonic clock, so on such a flow
the delay counts from when the output took each packet from the flow
instead: the buffer counts from whichever of the two is earlier, and a
monotonic stamp always is. Earlier releases counted from the stamp alone,
so a delayed output on such a flow held every packet for ever and sent
nothing.

- `fixed` and `target_ms` run the same code: each packet leaves `ms` after
  the input received it, whatever the processing ahead of the buffer took,
  so the output's latency from the input is `ms`, not `ms` on top of the
  processing. A packet that reaches the buffer later than that leaves at
  once. `fixed` takes 0 (no delay); `target_ms` does not.
- `target_frames` is `frames` video frames at the frame rate media analysis
  detects within 5 s of the output's start, or `fallback_ms` when none is
  detected (no fallback: no delay). It is worked out once, when the output
  starts; a later frame-rate change does not move it. A single-leg SRT
  output (no `redundancy`) builds its buffer anew each time a peer
  connects, so it works the delay out again then, at the frame rate seen
  at that moment.

**Ranges.** `fixed` 0-10000 ms, `target_ms` 1-10000 ms, `target_frames`
0.01-300 frames with `fallback_ms` 0-10000. `POST` / `PUT /api/v1/outputs`,
`PUT /api/v1/config` and the manager's `create_output`, `update_output`,
`add_output` and `update_config` refuse a delay outside them, but only
where the write brings the delay or changes it: an output that already
holds one, from a release that took any value, keeps it through an edit
or a whole-config push that leaves it alone, and the load takes it.

**Memory.** The buffer holds up to 64 MiB per output, each packet charged
its payload and its slot (under 100 bytes): about 50 Mbit/s of TS at a 10 s
delay, 100 Mbit/s at 5 s. Past that it drops the oldest packets, which are
the ones due next. Each drop counts into the output's `packets_dropped`,
and the first of an overflow episode raises a Warning
`output_delay_overflow` (re-armed once 60 s of the stream pass with nothing
dropped, and on a single-leg SRT output at each new connection, which
starts a fresh buffer). A delay the bound cannot hold at the stream's rate drops every
packet before it is due, so the output sends nothing until the rate falls:
shorten the delay. Until edge#235 the bound was a packet count,
`max((delay_s + 2) * 2000, 16384)`, so a 10 s delay held 24 000 datagrams
(about 25 Mbit/s), and what it dropped was counted nowhere and reported by
nothing.

#### Egress pacing auto-resolution

An **unset** `egress_pacing` on a UDP or RTP output is *auto*, resolved at
output spawn: it becomes `"pcr"` when the flow's input set contains a
`bonded` input — the bond reassembly buffer releases recovered packets in
hold-time bursts, so forwarding at input cadence would put that burst
structure straight onto the wire — and `"forward"` otherwise (exactly the
pre-auto default, so non-bonded configs behave identically). **Upgrade
note:** an existing bonded flow whose UDP/RTP outputs never set
`egress_pacing` changes from `forward` to `pcr` on the release introducing
auto-resolution — pin `"forward"` explicitly before upgrading to keep the
old wire behaviour. The resolution is logged at `info` when it picks
`"pcr"`, surfaced per output on `OutputStats.egress_pacing_effective`
(`"auto (pcr)"` / `"auto (forward)"` vs a bare explicit mode), and is never
written back to the config; an explicit `"forward"` / `"pcr"` / `"servo"`
always wins, bonded or not.

Because the resolution happens at output spawn, a **hot** input-set edit
(`add_input` / `remove_input` / `update_flow` input delta) that flips the
flow's bonded-input membership does NOT re-pace running outputs — they keep
their spawn-time resolution and the edge emits a Warning
(`egress_pacing_auto_stale`) listing the affected outputs; restart them (or
the flow) to re-resolve.

##### Outputs that re-encode video

Auto does **not** pick `"pcr"` because an output re-encodes video: on a
flow without a bonded input such an output stays `"forward"`, the lowest
latency, and its packets leave as the transcode chain emits them. An encoder delivers in bursts and stalls, so
the output's PCR send jitter (`OutputStats.pcr_trust`) follows them. On
the test rig its p99 ranged from about 11 ms to over 400 ms depending on
source and encoder — witness about 37 ms, VH1 about 65 ms, an HEVC re-encode
about 100 ms, a whole-MPTS HEVC transcode 230–430 ms — where audio-only
transcodes and passthrough outputs of the same media-player feeds measured
a few ms. Gate 4's operational tier 2 is 30 ms. (A forward output also
carries whatever burstiness its input brings: passthrough outputs of an
RTMP publish measured near 200 ms on the same rig. This warning does not
cover that case; it watches an output's own video re-encode only.)

The edge says when an output needs more: a forward-paced UDP/RTP output
whose video replacer is running warns `egress_pcr_accuracy_exceeded` once
its p99 has been above 30 ms for two consecutive 5 s polls, and clears it
with `egress_pcr_accuracy_recovered` under 20 ms or when the output
restarts on another pacing (see
[events-and-alarms.md](events-and-alarms.md)). It judges only a reservoir
that has rotated the output's first 1024 samples out, a few minutes after
start, so an encoder's open does not raise it. An explicit `"forward"`
warns too; acknowledge it if the latency matters more.

The fix the warning names is `egress_pacing: "pcr"`, which releases each
packet at its PCR-implied instant. What it costs and assumes:

- **Latency.** About 50 ms (the pacer's preroll) to begin with. A
  transcode stall that makes a PCR arrive more than 5 ms later than that
  moves the timeline to the PCR's arrival, which replaces the preroll
  rather than adding to it. The pacer then replays the backlog the stall
  left at the PCR rate, so the stall is kept as latency for good: latency
  grows to the longest stall seen (and 50 ms more when the stall leaves
  the pacer no PCR for 200 ms, since it then re-anchors with a fresh
  preroll). The 200 ms lookahead does not bound it — the pacer checks that
  against the moment it takes each datagram off its queue, and the backlog
  waits in the queue. Only the 1000 ms residence cap does: past it the
  queue is shed (`egress_shed`) and pacing re-anchors. That includes the
  **encoder's open** when the output restarts, which switching to `"pcr"`
  does: the PCR carriers that went out ahead of it are paced, the stream
  behind the open queues, and an encoder whose open takes most of a second
  (some hardware encoders) can leave the output close to 1 s late. The
  warning's `estimated_added_latency_ms` is the larger of 50 ms and the
  measured worst sample, and a floor: each sample sees one PCR interval,
  so an encoder that falls behind over several PCRs reads short; the
  sampler discards a gap over 500 ms; and the restart's encoder open is
  not in it. A once-per-epoch lowering of the transcode PCR offset
  (`ts_pcr_remux`) is kept as latency too: it is a forward PCR step, and
  the pacer ignores the discontinuity flag. A step of up to about 200 ms
  is kept in full; a longer one is cut to that by the lookahead where few
  datagrams lie between the two PCRs. Only one over 500 ms restarts the
  timeline instead. So Takes back and forth between inputs whose PCRs are
  about 200 to 500 ms apart add up until the residence cap sheds.
- **Up to v0.119.0 it shed.** On most outputs that re-encode video those
  releases kept the pacer's own lateness as well as the encoder's: latency
  climbed about 60 ms/s to the residence cap, which dropped about 1 s of
  programme every 15-19 s (edge#209). Upgrade before choosing `"pcr"`, and
  before leaving `egress_pacing` unset on an output that re-encodes video
  on a flow with a `bonded` input.
- **Long stalls cost latency, not jitter.** Each new longest stall puts
  one late PCR on the wire when it happens; after that the pacer holds
  the latency and smooths every shorter stall. So stalls up to the
  residence cap (x265 at a slow preset, a whole-MPTS transcode on a
  loaded host) are expected to reach the limit on `"pcr"`, at that
  latency; a lighter encode keeps the latency down. Stalls approaching
  1 s shed instead. Measure the output on `"pcr"` before relying on it.
  An MPTS output's sampler covers one program's PCR only.
- **It is open-loop.** `"pcr"` follows the source's clock, so a live source
  fast against the host grows the egress queue at its offset (about 108
  ms/h at 30 ppm) until the 1000 ms residence cap sheds it. Watch
  `OutputStats.latency`
  (flat on a healthy `pcr` output) and `egress_shed`, not only the p99 —
  see the pacing rules under [Architecture](wire-pacing.md#architecture)
  in wire-pacing.md and its `rebase=` diag counter.
- **It holds I-frame bursts to their PCR instant.** A receiver with a
  shallow buffer has underrun on that before (latency swinging on the GOP
  cadence), so verify the receiver after switching.
- **RTP timestamps.** On an RTP output the RTP timestamp is stamped before
  the pacer, so a receiver that de-jitters on it sees the re-paced spread.
- **The advice assumes the `clock_nanosleep_fifo` tier**
  (`OutputStats.wire_pacing_tier`, also in the warning's details); a
  wire thread without SCHED_FIFO wakes late on a busy transcoding host,
  which puts PCRs on the wire late and those behind them out in short
  catch-up bursts.

`pcr_trust` measures at the edge's own socket, so network PDV only adds to
it: the warning's absence is not proof of tier 2 at the receiver. The
sampler also discards any pair more than 500 ms apart, so stalls longer
than that leave no sample at all and a p99 that looks clean.

### UDP Output

Sends raw MPEG-TS over UDP without RTP headers. Datagrams are TS-aligned (7×188 = 1316 bytes). If the input is RTP-wrapped, RTP headers are automatically stripped. Compatible with ffplay, VLC, and standard IP/TS multicast receivers.

```json
{
  "type": "udp",
  "id": "udp-out-1",
  "name": "Local Playout (raw TS)",
  "dest_addr": "192.168.1.50:5004",
  "dscp": 46
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"udp"`. |
| `id` | string | Yes | - | Unique output ID. |
| `name` | string | Yes | - | Human-readable display name. |
| `dest_addr` | string | Yes | - | Destination socket address (`ip:port`). For multicast, use the group address. |
| `bind_addr` | string | No | `"0.0.0.0:0"` | Source bind address. Must be same address family as `dest_addr`. |
| `interface_addr` | string | No | `null` | Network interface IP for multicast send. |
| `dscp` | integer | No | `46` | DSCP value for QoS marking. Range 0-63. |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. `null` = full MPTS passthrough; `Some(N)` = forward only program N as a rewritten single-program TS. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `delay` | object | No | `null` | Output delay for stream synchronization (same modes as RTP output). Incompatible with `transport_mode: "audio_302m"`. |
| `egress_pacing` | string | No | auto | Egress pacing model for the wire emitter: `"forward"` (emit at input cadence, no re-pacing; lowest latency, recommended for clean upstreams), `"pcr"` (open-loop re-pacing at PCR-implied instants, for SMPTE 2022-7 dual-leg coherence / strict-T-STD receivers / bond-reassembled cadence), `"servo"` (closed-loop release-rate servo for a genuinely bursty unpaced ingress). **Unset = auto**: resolves to `"pcr"` when the flow has a `bonded` input, else `"forward"` (see [Egress pacing auto-resolution](#egress-pacing-auto-resolution)). A bounded residence cap guards against latency runaway in every mode. Manager-configurable; UI gated on the `egress_pacing` capability. An output with `video_encode` follows the same rule, and the edge raises `egress_pcr_accuracy_exceeded` when its PCR send jitter is above 30 ms — see [Outputs that re-encode video](#outputs-that-re-encode-video). |
| `cbr_pad_to_kbps` | integer | No | `null` | Pad the output to a constant wire bitrate (kbps) by injecting PID `0x1FFF` NULL packets between the transcoder pipeline and the wire emitter, so the rate is stable regardless of the encoder's natural VBR output — for downstream multiplexers and legacy receivers that expect CBR. Range **1000–1000000**. When the output declares `audio_encode.bitrate_kbps` and/or `video_encode.bitrate_kbps`, the target must exceed their sum by at least **5 %**: a target at or below the encoder budget would never inject a single NULL, so it is rejected at save time rather than silently doing nothing. **Incompatible with `epoch_lock`** — see [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment). |
| `egress_buffer_ms` | integer | No | `null` | Servo de-jitter cushion (ms of content). **Only valid with `egress_pacing: "servo"`** — rejected otherwise. Seeds and holds ~this much content in the egress queue, absorbing arrival jitter at the cost of that latency. Range 20-2000. `null` = no cushion (servo rate-trims only). |
| `epoch_lock` | object | No | `null` | Epoch-locked egress — release this output's datagrams on a **group-shared timeline** so independent nodes forwarding the same feed emit the same content at the same wall instant. See [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment). |

**Validation rules:**
- `id` cannot be empty.
- `dest_addr` must be a valid socket address.
- `dscp` must be 0-63.
- `program_number` must be `> 0` if set.
- `delay`: same validation as RTP output. Incompatible with `transport_mode: "audio_302m"`.
- `egress_buffer_ms` requires `egress_pacing: "servo"` and must be 20-2000 ms.
- `epoch_lock` requires an explicit `egress_pacing: "pcr"` and a flow that satisfies every condition in [Epoch-locked egress](#epoch-locked-egress-cross-node-alignment).

#### Epoch-locked egress (cross-node alignment)

Two edges fed the same contribution feed normally emit it at whatever instant
each one's own ingest path delivers it — they differ by their path-latency
difference. `epoch_lock` puts both on a **shared timeline** so a downstream
switcher can cut between them without a timing discontinuity. It gives a clean
**cut**, not a seamless SMPTE 2022-7 merge (RTP sequence numbers stay per-node
counters).

Available on **UDP and RTP outputs only**. Advertised as the `epoch_lock`
capability — an edge without it ignores the block silently, which looks exactly
like success, so the manager UI gates the field on the bit.

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `egress_offset_ms` | integer | Yes | - | Headroom between the instant the group's shared timeline assigns to a PCR and the instant its datagram is released. Range 150-800. **Must be identical on every member** — a mismatch misaligns the group by exactly the difference while every node reports healthy. |
| `group_label` | string | No | `null` | Operator label surfaced on telemetry so the manager UI can group members visually. Carries **no behaviour**. Max 64 chars. |
| `source_anchor` | object | No | `null` | The group-shared source-PCR → wall-instant anchor: `{ "pcr_27mhz": N, "unix_ns": N, "generation": N, "effective_from_pcr": N \| null }`. **Minted and pushed by the manager** (`set_epoch_anchor`) — not hand-authored. Absent until the group is armed. |
| `pcr_pid` | integer | No | `null` | PCR PID to anchor on, for a source carrying more than one program. Must be `< 0x1FFF`. Required unless the source is single-program: the emitter otherwise latches "the first PCR-bearing PID I ever saw", and two members joining an MPTS at different byte offsets can latch *different programs* — misaligning by seconds while every plausibility check passes. |

**`egress_offset_ms` is a budget for the inter-node latency _spread_, not for
absolute end-to-end latency.** The manager mints the anchor from the slowest
member's arrival, so a member's required dwell is its lead over the slowest plus
this margin — absolute path latency cancels out. Sizing it against absolute
latency instead puts a WAN contribution feed straight into the wire-emit
residence cap.

**Scope — validation rejects everything outside it:**

- Explicit `egress_pacing: "pcr"` on the output (never `auto`, `forward` or `servo`).
- Exactly **one input** on the flow, and the flow is **not** assembled (no PID bus).
- The output is **not** transcoded (no `audio_encode` / `video_encode`) and has an unambiguous PCR PID.
- The output does **not** set `cbr_pad_to_kbps`. The NULL padder seeds its byte budget from *this node's* own clock, so two members' inter-PCR byte streams diverge even when every PCR-bearing datagram lands together — aligned release timing cannot make the two streams interchangeable. Padding is not transcoding and does not touch PCR, which is exactly why this refusal surprises people.
- Every input on the flow is `bonded` **or** sets `passthrough_clock: true`.

That last one is load-bearing. The PCR reaching the wire emitter must be a
function of the **content**, not of this node. In default muxer mode
`ts_pts_rewriter` anchors output PCR to *this node's* wall clock at the first PCR
it saw, so the value carries the node's own ingest instant and inverting it
recovers nothing shared. **Consequence the operator feels: alignment and PCR/PTS
regeneration are mutually exclusive** — turning this on gives up muxer-mode
rewriting on those inputs.

**What a flow-level violation does depends on which path sees it, and the two
paths disagree.** `validate_config` runs the scope rules above and **rejects**
outright — a node started on such a config file logs `Invalid configuration` and
exits (`main.rs`), and the same refusal covers the setup wizard, a whole-config
`update_config` push, `PUT /api/v1/config`, `POST /api/v1/config/reload` and the
`activate-input` toggle. The per-entity paths — flow start,
restart, switching an output on and every hot edit, all of which land in
`AppConfig::resolve_flow` —
instead **strip `epoch_lock` from the flow's RTP/UDP outputs and keep running**,
logging why at error level; the absent `epoch_lock` telemetry block is what
tells the manager the group never armed.

**The gap between the two is reachable on disk.** `POST` / `PUT
/api/v1/outputs/{output_id}` and the WS `add_output` / `update_output` commands
validate the *output* alone; `POST /api/v1/flows` / `PUT /api/v1/flows/{flow_id}`
and the WS `create_flow` / `update_flow` commands run `validate_flow`, which is
handed the flow record only and so cannot see an output at all. None of the six
runs `validate_config`, and every one of them persists. `resolve_flow` strips
in a clone and never writes back, so a flow-invalid `epoch_lock` block survives
in `config.json` and kills the **next boot**, on a node that by then has no
manager WebSocket to fix it over. Fix it on the box.

Per-output telemetry rides `OutputStats.epoch_lock`: `engaged`, `disengaged`,
`egress_offset_us`, `deficit_us` / `deficit_max_us` (released **late** — raise
the offset), `clamped` (released **early** — lower it; a **lifetime** counter
that never resets), `implausible`, `anchor_generation`, `group_label`.

Arming a group is a manager operation — a single node cannot mint its own
anchor. See the manager's [Alignment Groups](../../bilbycast-manager/docs/alignment-groups.md)
reference and the full design rationale in [`clocking.md`](clocking.md#cross-node-egress-alignment-epoch_lock).

### RIST Output

Sends a RIST Simple Profile stream (VSF TR-06-1:2020) to a peer. Binds a local
dual-port UDP channel and transmits reliable RTP to the peer's even RTP port;
the peer's RTCP traffic is learned dynamically, so there is no `P+1` assumption
on the far side. Always compiled in — no feature flag, no C dependency.

```json
{
  "type": "rist",
  "id": "rist-out-1",
  "name": "Remote Site (RIST)",
  "remote_addr": "203.0.113.10:6000",
  "buffer_ms": 1000,
  "retransmit_buffer_capacity": 2048,
  "rtcp_interval_ms": 100
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rist"`. |
| `id` | string | Yes | - | Unique output ID. Cannot be empty. |
| `name` | string | Yes | - | Human-readable display name. |
| `active` | boolean | No | `true` | Whether this output runs. |
| `group` | string | No | `null` | Free-form group tag, max 64 characters. |
| `remote_addr` | string | Yes | - | Peer `ip:port`. **The port must be even** — RIST pairs RTP on P and RTCP on P+1. |
| `local_addr` | string | No | unset | Source bind for the sender's RTP socket. **Leave it unset unless you need a pinned source port.** Unset does not mean "bind port 0": the sender picks its own random *even* port in the IANA dynamic range 49152–65534, on the address family of `remote_addr` (`0.0.0.0` or `[::]`), retrying up to 32 attempts on collision and failing with `exhausted 32 bind attempts` if every try is taken. When you do set it the port must be even, and it must **not** be `0` — validation lets `0` through (it is the one value exempt from the even-port check), but RIST derives the RTCP port from the *requested* port, so port `0` puts RTCP on privileged port **1** and the bind fails. That hazard is exactly why the unset path picks a port itself. |
| `buffer_ms` | integer | No | `1000` | Sender retransmit buffer depth, in ms. Range **50–30000**. |
| `retransmit_buffer_capacity` | integer | No | `2048` | Retransmit buffer capacity in packets. Range **64–65536**. |
| `cname` | string | No | auto-generated | CNAME emitted in RTCP SDES packets. Max 256 characters. |
| `rtcp_interval_ms` | integer | No | `100` | RTCP emission interval. Range **1–1000**; TR-06-1 requires ≤ 100. |
| `redundancy` | object | No | `null` | SMPTE 2022-7 second leg (`remote_addr`, optional `local_addr`, optional `interface_binding`). Leg 2's `remote_addr` must differ from leg 1's and share its address family. **`audio_encode` is not supported alongside redundancy** and the combination is rejected. |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `pid_map` | object | No | `null` | Output PID remap. See [TS output PID remapping](#ts-output-pid-remapping-pid_map). |
| `pid_overrides` | object | No | `null` | Per-program PID pinning for transcoded elementary streams. |
| `delay` | object | No | `null` | Output delay for stream synchronisation. Same modes as the RTP output. |
| `audio_encode` / `transcode` / `video_encode` | object | No | `null` | Optional per-output re-encode. Allowed audio codecs: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `mp2`, `ac3`. See [the `audio_encode` block](#the-audio_encode-block-phase-b) and [`transcoding.md`](transcoding.md). |
| `interface_binding` | object | No | `null` | Pin to a physical NIC. **Loose mode only** on RIST — `strict: true` is rejected with `srt_strict_binding_unsupported`. See [Per-NIC Interface Binding](#per-nic-interface-binding). |

**Validation rules:**
- `remote_addr` and `local_addr` must be valid `ip:port` addresses **with even ports** (port `0` is the sole exemption from that check, and is a broken value on RIST — see the `local_addr` row above).
- `buffer_ms` 50–30000; `retransmit_buffer_capacity` 64–65536; `rtcp_interval_ms` 1–1000; `cname` ≤ 256 chars.
- Redundancy leg 2 must differ from leg 1 and share its address family; `audio_encode` with redundancy is refused.

### SRT Output

Sends RTP encapsulated in SRT.

```json
{
  "type": "srt",
  "id": "srt-out-1",
  "name": "Remote Site",
  "mode": "caller",
  "local_addr": "0.0.0.0:0",
  "remote_addr": "203.0.113.10:9000",
  "latency_ms": 500,
  "passphrase": "encryption-key-here",
  "aes_key_len": 32,
  "redundancy": {
    "mode": "caller",
    "local_addr": "0.0.0.0:0",
    "remote_addr": "203.0.113.11:9000",
    "latency_ms": 500,
    "passphrase": "encryption-key-here",
    "aes_key_len": 32
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"srt"`. |
| `id` | string | Yes | - | Unique output ID. Cannot be empty. |
| `name` | string | Yes | - | Human-readable display name. |
| `mode` | string | Yes | - | SRT connection mode: `"caller"`, `"listener"`, or `"rendezvous"`. |
| `local_addr` | string | Conditional | `0.0.0.0:0` | Local socket address to bind. For **caller** this is the **source socket** (bind-then-connect), not the destination — use `"0.0.0.0:0"` (ephemeral) unless pinning a source interface/port, and **never** set it equal to `remote_addr` or to a co-located egress tunnel's port. Required as the listen address for **listener/rendezvous**. A pinned port is checked against every other bind on the node (including tunnels) and rejected with `port_conflict` on collision. |
| `remote_addr` | string | Conditional | `null` | Remote address. Required for `caller` and `rendezvous`. |
| `external_address` | string | No | `null` | Public `host:port` this listener is reachable on from outside (a firewall port-forward). **Hint to the manager UI only** — the edge binds `local_addr` and ignores this semantically; the manager's topology matcher uses it so cross-NAT links draw correctly. **Rejected outside `mode: "listener"`** — a caller or rendezvous socket has no listen address to advertise. |
| `latency_ms` | integer | No | `120` | SRT send latency in milliseconds. |
| `passphrase` | string | No | `null` | AES encryption passphrase (10-79 characters). |
| `aes_key_len` | integer | No | `16` | AES key length: 16, 24, or 32. |
| `crypto_mode` | string | No | `null` | Cipher mode: `"aes-ctr"` (default) or `"aes-gcm"`. |
| `redundancy` | object | No | `null` | SMPTE 2022-7 redundancy for a second SRT output leg. |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. `null` = full MPTS passthrough; `Some(N)` = forward only program N as a rewritten single-program TS. Applied once and mirrored to both legs when 2022-7 is enabled. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `delay` | object | No | `null` | Output delay for stream synchronization — same modes as the RTP output: `{"mode":"fixed","ms":N}`, `{"mode":"target_ms","ms":N}`, `{"mode":"target_frames","frames":N,"fallback_ms":M}`. Used for synchronizing parallel outputs with different processing latencies. Incompatible with `transport_mode: "audio_302m"`. |
| `cbr_pad_to_kbps` | integer | No | `null` | Pad the output to a constant wire bitrate (kbps) by injecting PID `0x1FFF` NULL packets between the transcoder pipeline and the wire emitter, so the rate is stable regardless of the encoder's natural VBR output — for downstream multiplexers and legacy receivers that expect CBR. Range **1000–1000000**. When the output declares `audio_encode.bitrate_kbps` and/or `video_encode.bitrate_kbps`, the target must exceed their sum by at least **5 %**: a target at or below the encoder budget would never inject a single NULL, so it is rejected at save time rather than silently doing nothing. SRT carries the padded TS opaquely, so a receiver measuring wire rate sees the inflated stream. |

**Framing and the flow's keepalive.** An SRT output sends each packet in the framing it reached the flow in: an RTP input's datagrams keep their RTP header, raw TS stays raw TS, and an output that transcodes sends raw TS. A flow carries one framing whichever of its inputs is on air (see [one framing per flow](#multi-input-flows-and-seamless-switching)), so the output carries one framing while the flow does: it changes only when the flow settles its framing again, after an input's removal leaves none of its inputs in it. Each item goes out as one SRT live message of at most 1316 bytes: raw TS longer than that is cut into seven-packet chunks, but an RTP datagram cannot be cut, so from the first RTP datagram that does not fit (an RTP/UDP SMPTE 2022-2 sender's seven-packet datagram is 1328 bytes) the output numbers the stream itself — every RTP datagram from then on is cut on TS-packet boundaries into datagrams of up to six packets under the output's own SSRC and contiguous sequence numbers, keeping the source's timestamp. That changes the stream's SSRC once (per connection; for the output's life on a 2022-7 output, whose legs carry the same numbers); until then datagrams that fit, such as an RTP-over-SRT sender's six-packet ones, go out with their own header. Until 2026-10 a 1328-byte datagram left as 1316 bytes and a 12-byte tail with no header, and RTP over SRT from such a source was unreadable. While the active input is silent the flow publishes its [NULL-PID keepalive](#multi-input-flows-and-seamless-switching), which is raw TS whatever the input's framing. The output sends it only once the last media datagram it sent went out raw TS — never into an RTP-framed stream, and not before the first media datagram, while the framing is still unknown (judged per connection; over the output's life on a 2022-7 output). A receiver that settles its framing on the first datagram, as edges before this change did, would otherwise take a keepalive arriving first for raw TS and read every RTP header after it as TS. SRT keeps the connection up meanwhile with its own transport keepalive (libsrt sends one each second it has sent nothing). A keepalive held back still checks the connection: a single-connection output notices its peer gone, a 2022-7 output a leg libsrt has given up, and a bonded output its group failed (every member lost, which raises `SRT bonded output '{id}' disconnected` and redials), while there is nothing to send. A listener-mode output's liveness probe judges a new caller by the ACKs to what it sends, over the 3 s from the first datagram it sends, so media that first comes late still gets the whole window for its ACK to come back. Offered nothing within 3 s of the accept — an input still silent — it has nothing to judge by and keeps the connection; a stale one then breaks on the peer idle timeout (`peer_idle_timeout_secs`, 30 s by default) and is re-accepted, where the probe used to call it stale within 3 s on the keepalives' ACKs. The probe sends what the flow publishes as it came, so it runs only on an output that sends it so: one that transcodes (`audio_encode`, `video_encode`), runs `transport_mode: "audio_302m"`, filters a program (`program_number`), rewrites PIDs (`pid_map`, `pid_overrides`) or delays its stream (`delay`) runs none and keeps the connection in the same way. Until 2026-10 such an output's probe sent a new caller up to 3 s of the flow as published ahead of its own stream — an RTP input's datagrams ahead of a transcoding output's raw TS, which a receiver that settles its framing on the first datagram then dropped. The stream after the probe goes on from the framing the probe's media had, so a raw-TS stream carries the keepalives through an input gap that starts during the probe.

**Reconnections.** A single-connection SRT output, listener or caller, and a bonded one, starts each connection's stream on the flow as it is when the connection comes up. Nothing goes through the output while no receiver is connected, so its stream has a gap of a second or more across a reconnection (a listener re-accepts 1 s after it notices its caller gone; a caller redials after 1 s or more). An output that transcodes (`audio_encode`, `video_encode`) drops whatever its transcode chain still holds from the last connection, unsent TS and queued input alike, and resets its audio and video re-encoders as an input switch does: decoders, encoders and timestamps start afresh on the new connection's first packets, and its video starts on an IDR. Unlike an input switch, which keeps the video encoder open, a new connection closes it with every picture it still holds (an encoder with a lookahead, such as libx264 with a `tune` other than `zerolatency`, or a hardware encoder's pipeline) and reopens it on the new connection's first picture at the rate it ran at, so none of those pictures reaches the new receiver. The CBR padder (`cbr_pad_to_kbps`) starts afresh too. The new receiver's first PCR is then the live programme's, and its audio is stamped on the same timeline. The program filter and the PID rewrites keep what they learnt of the PSI, so a new connection is filtered from its first packet. Until 2026-10 the chain and the padder ran on across connections: a re-joining caller first got TS the last one never did, then a PCR jump the length of the gap with no discontinuity indicator, and the padder sent the gap's worth of NULL packets in bursts with the first chunks. A receiving edge, bridging that PCR jump, stepped its audio PTS by about a second (`source_pts_discontinuity`, 1.4–1.6 s after the join). A transcoding output also hands on everything its chain has ready each time round rather than one chunk per chunk it gave the chain, which left every chunk the chain produced late queued for as long as the output ran, adding its time to the output's latency.

### RTMP Output

Publishes to an RTMP/RTMPS server (e.g., Twitch, YouTube Live, Facebook Live). Demuxes H.264 and AAC from MPEG-2 TS and muxes into FLV.

```json
{
  "type": "rtmp",
  "id": "twitch",
  "name": "Twitch Stream",
  "dest_url": "rtmp://live.twitch.tv/app",
  "stream_key": "live_123456789_abcdefghijklmnop",
  "reconnect_delay_secs": 5,
  "max_reconnect_attempts": 10,
  "audio_encode": {
    "codec": "aac_lc",
    "bitrate_kbps": 96
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"rtmp"`. |
| `id` | string | Yes | - | Unique output ID. Cannot be empty. |
| `name` | string | Yes | - | Human-readable display name. |
| `dest_url` | string | Yes | - | RTMP server URL. Must start with `rtmp://` (port 1935 unless it names one) or `rtmps://` (RTMP over TLS, port 443). An `rtmps://` server needs a certificate valid for the URL's host from a public certificate authority, and nothing is sent to one without it; there is no setting for a self-signed certificate or a private authority. A server that takes plain RTMP, another edge's RTMP input included, needs `rtmp://`. RTMPS requires the `tls` feature (enabled by default). |
| `stream_key` | string | Yes | - | Stream key for authentication with the RTMP server. Cannot be empty. |
| `reconnect_delay_secs` | integer | No | `5` | Seconds to wait before reconnecting after a failure. Must be > 0. |
| `max_reconnect_attempts` | integer | No | `null` (unlimited) | Reconnection attempts in a row before the output stops until it is restarted. When `null`, reconnects indefinitely. A publish that fails before it has run for 10 s is a failed attempt; one that runs for 10 s starts the count over. |
| `program_number` | integer | No | `null` | MPTS program selector. `null` = lock onto the lowest program_number in the PAT (deterministic default); `Some(N)` = extract elementary streams from program N only. RTMP is single-program by spec, so this only changes *which* program is published. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `audio_encode` | object | No | `null` | Optional audio encoder. Enables PCM → compressed re-encode so the operator can normalise bitrate / sample rate / channel count or upgrade to HE-AAC v1/v2. Allowed `codec`: `aac_lc`, `he_aac_v1`, `he_aac_v2`. Same-codec passthrough fast path applies on AAC-LC source with no field overrides. Encoded **in-process** via Fraunhofer FDK AAC on any build carrying the default `fdk-aac` feature; no `ffmpeg` binary is involved. See the [`audio_encode` block](#the-audio_encode-block-phase-b) below and [`audio-gateway.md`](audio-gateway.md#the-audio_encode-block--compressed-audio-egress-rtmp--hls--webrtc). |

**Limitations:**
- Output only. RTMP input is not supported.
- Only H.264 video and AAC audio are supported (no HEVC/VP9).

### HLS Output

Segments MPEG-2 TS data and uploads via HTTP for HLS ingest (e.g., YouTube HLS).

```json
{
  "type": "hls",
  "id": "youtube-hls",
  "name": "YouTube HLS",
  "ingest_url": "https://a.upload.youtube.com/http_upload_hls?cid=xxxx&copy=0&file=index.m3u8",
  "segment_duration_secs": 2.0,
  "auth_token": "ya29.a0ARrdaM...",
  "max_segments": 5
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"hls"`. |
| `id` | string | Yes | - | Unique output ID. Cannot be empty. |
| `name` | string | Yes | - | Human-readable display name. |
| `ingest_url` | string | Yes | - | HLS ingest base URL. Must start with `http://` or `https://`. |
| `segment_duration_secs` | float | No | `2.0` | Target segment duration in seconds. Range: 0.5-10.0. |
| `auth_token` | string | No | `null` | Bearer token sent with each HTTP upload request. |
| `max_segments` | integer | No | `5` | Maximum segments in the rolling playlist. Range: 1-30. |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. `null` = each segment carries the full MPTS; `Some(N)` = each segment carries only program N as a rewritten single-program TS. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `audio_encode` | object | No | `null` | Optional per-segment audio re-encode. On any build carrying the default `media-codecs` feature each segment is remuxed **in-process** via libavcodec / FDK AAC — no `ffmpeg` binary is involved. Allowed `codec`: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `mp2`, `ac3` (`opus` is rejected on HLS-TS); HE-AAC v1/v2 additionally need the `fdk-aac` feature. Only a build with `media-codecs` compiled out pipes each segment through `ffmpeg -i pipe:0 -c:v copy -c:a {codec} -f mpegts pipe:1` and refuses to start when ffmpeg is missing. See the [`audio_encode` block](#the-audio_encode-block-phase-b) below. |

Segments are cut on the receive time of the packets that fill them. A
packet the flow makes itself carries none — the keepalive nulls it sends
while its input is silent, as it does at flow start, and the PSI a switch
injects — and neither starts a segment nor moves one on. Taken as the first
packet's time it dated the segment from the process's start, so the first
media packet cut it at once with nothing in it: no PAT / PMT, and with
`audio_encode` a Warning "segment 1 audio remux failed: no audio PID found
in segment; skipping" at every flow start (v0.111.0 too).

**Limitations:**
- Output only. Segment-based transport inherently adds 1-4 seconds of latency.

### CMAF / CMAF-LL Output

Publishes fragmented-MP4 (CMAF per ISO/IEC 23000-19) segments with HLS m3u8
and/or DASH .mpd manifests to an operator-supplied HTTP push ingest. Sibling
to the HLS output but with fMP4 segments — suitable for AWS MediaStore,
Fastly, Akamai MSL, and any CDN that accepts CMAF HTTP PUT ingest. Supports
H.264 / HEVC video passthrough or on-the-fly re-encoding, AAC audio
passthrough or re-encoding, Low-Latency CMAF via chunked transfer, and
ClearKey Common Encryption (`cenc` / `cbcs`) with optional Widevine /
PlayReady PSSH passthrough.

```json
{
  "type": "cmaf",
  "id": "cmaf-cdn",
  "name": "CMAF to CDN",
  "ingest_url": "https://ingest.cdn.example.com/live",
  "segment_duration_secs": 2.0,
  "max_segments": 5,
  "manifests": ["hls", "dash"],
  "low_latency": false
}
```

CMAF with DRM:

```json
{
  "type": "cmaf",
  "id": "cmaf-drm",
  "name": "CMAF with ClearKey",
  "ingest_url": "https://ingest.cdn.example.com/live",
  "segment_duration_secs": 2.0,
  "low_latency": false,
  "manifests": ["hls", "dash"],
  "encryption": {
    "scheme": "cenc",
    "key_id": "0123456789abcdef0123456789abcdef",
    "key": "fedcba9876543210fedcba9876543210",
    "pssh_boxes": []
  }
}
```

> **`encryption` and `low_latency` cannot be combined**, and the config is
> refused rather than started. The low-latency path writes its chunks through
> a builder that emits no `senc` / `saiz` / `saio` and applies no CENC
> transform, so an LL output with `encryption` set would put its media on the
> wire **in the clear** while the log said `CENC active` and every surface
> reported the output as encrypted. This example previously showed exactly
> that combination. Tracked as bilbycast-edge#135; when the chunks are
> encrypted the restriction goes away.

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"cmaf"`. |
| `id` | string | Yes | - | Unique output ID. Max 64 chars. |
| `name` | string | Yes | - | Human-readable display name. |
| `ingest_url` | string | Yes | - | CMAF ingest base URL. Must start with `http://` or `https://`. Artifacts are PUT to `{ingest_url}/init.mp4`, `{ingest_url}/seg-{00001}.m4s`, `{ingest_url}/manifest.m3u8`, `{ingest_url}/manifest.mpd`. |
| `segment_duration_secs` | float | No | `2.0` | Target segment duration in seconds. Range: 1.0-10.0. Segments cut on random-access points — on passthrough the source must emit one (an IDR, an H.264 intra picture carrying a recovery point of count 0, an HEVC IRAP; see [`cmaf.md`](cmaf.md#random-access-points)) at least every `segment_duration_secs`; with `video_encode` set, that is the configured `gop_size`, and an unset one tiles the segment at the source's measured frame rate (at most 2 s per GOP: 50 frames for 2 s segments at 25 fps, 60 at 29.97). |
| `max_segments` | integer | No | `5` | Rolling playlist window. Range: 1-30. |
| `dvr_window_secs` | float | No | - | Rolling playlist window expressed in **time**, for DVR / scrub-back. Supersedes `max_segments`: the entry count is derived as `ceil(dvr_window_secs / segment_duration_secs)`, so the window keeps its intended duration if segment length changes. Minimum `1.0`; rejected if it derives more than 21600 entries. The count is derived from the *target* duration, but segments close on the first IDR at or after it, so a source whose GoP does not divide `segment_duration_secs` holds a window somewhat longer than asked for. The playlist is a *sliding* window, so origin retention must be sized to match or clients will seek to evicted segments. |
| `manifests` | array | No | `["hls","dash"]` | Subset of `{"hls", "dash"}`, non-empty. Both manifests reference the same fMP4 segments — enable either or both. |
| `low_latency` | bool | No | `false` | Enable LL-CMAF: emits a moof+mdat chunk every `chunk_duration_ms` inside a single chunked-transfer PUT per segment, advertises parts via `#EXT-X-PART` (HLS) and `availabilityTimeOffset` (DASH). Target end-to-end latency <3 s with 500 ms chunks. |
| `chunk_duration_ms` | integer | No | `500` | LL-CMAF chunk duration in ms. Range: 100-2000. Ignored when `low_latency = false`. |
| `thumbnails` | object | No | `null` | Scrub-preview sprite sheets plus a WebVTT index, PUT beside the media. See [`thumbnails`](#the-cmaf-thumbnails-block) below. Off when omitted. |
| `encryption` | object | No | `null` | Common Encryption configuration. **Refused together with `low_latency = true`** — the LL path does not encrypt its chunks (bilbycast-edge#135). See [`encryption`](#the-cmaf-encryption-block) below. |
| `audio_encode` | object | No | `null` | Optional AAC re-encode. Allowed `codec`: `aac_lc`, `he_aac_v1`, `he_aac_v2`. With it set, the source audio is decoded and re-encoded to the configured profile: ADTS-carried AAC (stream_type `0x0F`) through the in-process AAC decoder (fdk-aac under the default `fdk-aac` feature, symphonia under the opt-in `aac-symphonia` feature without it); MP2, AC-3, E-AC-3 and LATM-carried AAC (`0x11`) through libavcodec, which needs the default `media-codecs` feature — a build without it drops those frames. Opus and AC-4 sources contribute no audio even with `audio_encode` set. When omitted, ADTS AAC passes through unchanged and every other source codec — LATM AAC included — contributes no audio: CMAF wants AAC on the wire and there is no transmux without a re-encode, so an MP2 / AC-3 / E-AC-3 / AAC-LATM source needs this block. |
| `video_encode` | object | No | `null` | Optional H.264 / HEVC re-encode; the operator's `gop_size` is honoured and segments cut on its IDRs (unset, the GOP tiles the segment at the measured source rate). The encoder opens at the source's measured frame rate unless `fps_num` / `fps_den` pin one. See [`video_encode`](transcoding.md#video_encode--h264--hevc-re-encoding) in `transcoding.md` for backends and fields. Either direction is supported — H.264 or HEVC in, H.264 or HEVC out, as the chosen backend dictates (the track is built as the family the encoder emits, so `x265` fed an H.264 source publishes HEVC) — when the matching `video-encoder-*` Cargo feature is compiled in. `codec` must name an explicit backend (`x264`, `x265`, `h264_nvenc`, `hevc_nvenc`, `h264_qsv`, `hevc_qsv`, `h264_vaapi`, `hevc_vaapi`, `h264_rkmpp`, `hevc_rkmpp`); the `h264_auto` / `hevc_auto` / `auto` aliases that other outputs resolve per-host are refused on a CMAF output. |
| `program_number` | integer | No | `null` | MPTS → SPTS program filter. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `auth_token` | string | No | `null` | Bearer token sent with every HTTP PUT / chunked PUT. |

#### The CMAF `thumbnails` block

Scrub-preview frames for a browser DVR player, packed into sprite sheets and
indexed by a WebVTT file. Published to the same ingest as the media so they age
out with it. See [`cmaf.md`](cmaf.md#thumbnail-track-thumbnails).

| Field | Type | Required | Default | Notes |
|---|---|---|---|---|
| `interval_secs` | integer | No | `2` | Seconds between preview frames. Range 1-30. Matching `segment_duration_secs` gives one frame per segment and no gap a drag can fall into. |
| `frames_per_sheet` | integer | No | `20` | Frames packed before a sheet is published. Range 1-200. **This is the lag of the newest preview**, not a size knob: a sheet only exists once full, so the most recent `interval_secs x frames_per_sheet` of the window has no picture. |
| `width` | integer | No | `160` | Preview frame width. Range 64-640, and refused if `width x 10` exceeds 4096 — sheets are ten frames wide and many mobile GPUs will not decode a wider image. |
| `height` | integer | No | `90` | Preview frame height. Range 36-360, and refused if `ceil(frames_per_sheet / 10) x height` exceeds 4096 — the same texture limit applies to the tall axis, which is the easier one to reach by accident because it grows with a field not named in pixels. |

**The sheet lag must fit inside the playlist window**, or the config is refused:
`interval_secs x frames_per_sheet` must be **less than** `dvr_window_secs` (or
`max_segments x segment_duration_secs` when no DVR window is set). Past that, the
first sheet describes only segments the playlist has already evicted, so the
scrub bar shows a preview nowhere — the exact symptom the track exists to
remove, and one with no operator-visible failure to warn on. Note the default
window is 5 x 2 s = 10 s, which is shorter than the default 40 s sheet lag: a
thumbnail track is a DVR feature and expects `dvr_window_secs` to be set with it.

```json
"dvr_window_secs": 3600.0,
"thumbnails": { "interval_secs": 2, "frames_per_sheet": 20, "width": 160, "height": 90 }
```

Requires `#EXT-X-PROGRAM-DATE-TIME` on the playlist, which the CMAF writer emits
unconditionally — the player maps a scrub position to a picture through wall
clock, having no timeline in common with the generator otherwise.

#### The CMAF `encryption` block

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `scheme` | string | Yes | - | Either `"cenc"` (AES-128 CTR, the CENC default) or `"cbcs"` (AES-128 CBC with 1:9 block pattern; required for Apple FairPlay). |
| `key_id` | string | Yes | - | Key ID — exactly 32 hex characters (16 bytes). Embedded in `tenc.default_KID` and the ClearKey `pssh`. |
| `key` | string | Yes | - | AES-128 content key — exactly 32 hex characters. This is a secret; clients receive the key via the ClearKey license flow or via your commercial DRM system's PSSH. |
| `pssh_boxes` | array | No | `[]` | Operator-supplied pre-built `pssh` box payloads (hex-encoded), one per additional DRM system (Widevine, PlayReady, FairPlay). Each entry is the complete `pssh` box starting at the 4-byte size field; fourcc is sanity-checked at validation. The edge wraps them verbatim into `moov`. |

When `encryption` is set, the edge:

1. Emits `encv` / `enca` sample entries that wrap `avc1` / `hvc1` / `mp4a` via a `sinf/frma/schm/schi/tenc` chain (ISO/IEC 23001-7 §8).
2. Subsample-encrypts each H.264 / HEVC sample — NAL length prefix + NAL header + 32 bytes of slice header are left clear; the rest of the VCL NAL payload is encrypted. Parameter sets and AUDs never reach the encryptor — the segmenter strips SPS / PPS / VPS / AUD from every fragment sample (`filter_frame_nalus_h264` / `_h265` in `src/engine/cmaf/nalu.rs`) and they ride in the init segment's `avcC` / `hvcC`, which is never encrypted. Of what remains, the only NAL type left fully clear is an H.264 SEI: `fully_clear` in `src/engine/cmaf/cenc.rs` allowlists SPS / PPS / AUD / SEI for H.264 but only VPS / SPS / PPS / AUD for HEVC, so every HEVC NAL in a fragment — prefix and suffix SEI (types 39 / 40) included — and any H.264 NAL outside that list takes the slice treatment above. For `cbcs` the encrypted span is rounded down to a multiple of 16 bytes.
3. AAC samples *would be* whole-encrypted with no subsample split — `encrypt_audio_sample` implements it and nothing calls it. **An encrypted output is video-only**: the track list is decided before "does this source have audio", so an encrypted output never declares an audio track it cannot fill, and no audio sample reaches this path.
4. Writes `senc` / `saio` / `saiz` into every `traf` with correctly back-patched offsets.
5. Emits a ClearKey `pssh` (system ID `1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`, version 1) into `moov`, plus any operator-supplied `pssh_boxes` verbatim.

**Limitations:**

- Output only. Standard-mode segment-based transport adds 1-4 s latency; LL-CMAF with 500 ms chunks targets <3 s glass-to-glass.
- Source must emit a random-access point (an IDR, an H.264 intra picture carrying a recovery point of count 0, an HEVC IRAP) at least every `segment_duration_secs` unless `video_encode` is set. A passthrough output with none for max(10 s, three segments) raises Warning `cmaf_no_random_access`, and a passthrough segment no random-access point closes is closed at 60 s or 48 MiB, its source's video dropped until the next one (see [`cmaf.md`](cmaf.md#a-segment-no-random-access-point-closes)): an intra-refresh encoder needs `video_encode`.
- `video_encode` requires the `media-codecs` feature plus a matching `video-encoder-x264` / `-x265` / `-nvenc` / `-qsv` / `-vaapi` / `-rkmpp` backend compiled in, named explicitly in `codec` — a CMAF output refuses `h264_auto` / `hevc_auto` / `auto` at validation, because the CMAF re-encoder does not resolve the aliases.
- Whip-style signaling is not needed — CMAF is stateless HTTP push.

See [`docs/cmaf.md`](cmaf.md) for the full reference, ingest compatibility notes, and performance tuning.

### WebRTC Output

Supports two modes: WHIP client (push to external endpoint) and WHEP server (serve viewers). The `webrtc` feature is enabled by default.

**WHIP Client mode** — push to an external WHIP endpoint:

```json
{
  "type": "webrtc",
  "id": "whip-push",
  "name": "Push to CDN",
  "mode": "whip_client",
  "whip_url": "https://whip.example.com/ingest/stream1",
  "bearer_token": "my-auth-token"
}
```

**WHEP Server mode** — serve browser viewers:

```json
{
  "type": "webrtc",
  "id": "whep-serve",
  "name": "Browser Viewers",
  "mode": "whep_server",
  "bearer_token": "viewer-auth-token"
}
```

Viewers POST an SDP offer to `/api/v1/flows/{flow_id}/whep` and receive an SDP answer carrying H.264 (level 5.1 advertised) and Opus only, on the viewer's own payload types. A viewer that offers **no H.264** is settled before the answer goes back. It is admitted and **sent audio only** when it offers Opus, the output has Opus to send it — an `audio_encode`, or an Opus-in-TS source passed through — and its audio m-line leads the offer's BUNDLE group. Otherwise it is refused **400**: no Opus offered, a `video_only` output, no Opus to send (no `audio_encode`, and a source whose audio is not Opus), or its video m-line first. A viewer that comes before the output has read its source's PMT (at output start, after a flow restart, while the source is not flowing), with no `audio_encode`, is refused 400 `source_audio_unknown` and may retry a moment later. Browsers put video first, and that m-line is the offer's BUNDLE tag, which an answer may not reject (RFC 8843 §7.3.3): Chrome cannot apply such an answer. Each case raises a Warning `webrtc_no_h264`, a refusal's cause in `details.reason`. Such a viewer used to get a 201 and then nothing at all. A viewer whose offer does not parse, or that the WebRTC stack cannot negotiate, is answered 400 with a short text reason (a bare 500 means the edge itself failed), and the output keeps serving the others — see [supported-protocols.md](supported-protocols.md#webrtc-whipwhep).

An answered viewer that does not complete ICE + DTLS is closed with a Warning `webrtc_setup_timeout` within **15–30 s**: at the 30 s deadline, or sooner when ICE gives up on the candidates its offer carried, 15 s after its answer (`details.reason` `ice_failed`). A viewer that leaves without a `DELETE` is let go when it closes its session (DTLS `close_notify`, which a browser's `pc.close()` sends) — at once — or, when it simply vanishes (a closed tab, a lost network), once ICE has not heard from it for 15 s and a 15 s grace has run: about 30 s. A viewer whose ICE checks resume within the grace is kept — a browser that was suspended or backgrounded, or a network back before the browser itself gave up (Chrome does so about 15 s into unanswered checks, for good) — and nothing is sent to a viewer while its ICE is down. Its audio and video are still encoded meanwhile, so one that comes back is sent both on one clock, and its keyframe request (PLI) is answered with an IDR when `video_encode` runs on libx264, NVENC, QSV or VAAPI; RKMPP ignores the request (see [codec-matrix.md](codec-matrix.md)), so its viewers wait for the encoder's next natural IDR. NVENC and QSV answer only with ffmpeg-video-rs#7 in the build: before it they coded a non-IDR intra picture, which a browser does not take as a keyframe, and were left to their next natural IDR like RKMPP. Until 2026-10 a viewer that left without a `DELETE` was sent the stream, its task and socket held, until the flow stopped, and one that never connected was held the same way.

In **WHIP client** mode the endpoint's answer must accept H.264, the only video the output sends. An answer that does not leaves nothing to publish: the output deletes the session's resource (`DELETE` to the answer's `Location`), raises a Warning `webrtc_no_h264`, and retries after its exponential backoff (1 s, doubling to 30 s). It used to connect over the audio alone and start over at once, without end. A handshake that fails (ICE or DTLS) is left the same way — resource deleted, publish retried after the backoff — where it used to go straight back to a new POST. A session that ends after connecting — the endpoint closes it, or the output's own ICE agent gives the endpoint up (a full agent, it does so about 24 s after the last answered check, and the session ends there: there is no grace on this side, since an ICE-Lite endpoint never re-creates the pair) — is published again after the backoff: 1 s after a session that lasted 10 s, doubling to 30 s across sessions that ended sooner, so an endpoint that accepts each publish and closes it is not published to once a second for good. Until 2026-10 an endpoint's close went unnoticed, and nothing was published again until the flow restarted. Every session the output opens is ended with a `DELETE` to the answer's `Location` (RFC 9725 §4.2) however it ends — an answer the output cannot use, a failed handshake, a session that ends, and the output stopping (a flow stop, its removal, a node shutdown). The output waits up to 2 s for the endpoint's reply (`WHIP_DELETE_BOUND`) inside its own task, so a stopping flow and a node shutting down wait for it and a dead endpoint costs a stop no more than that. Until 2026-11 a stopping output sent no `DELETE`, and the endpoint held the dead session until its ICE timed out — the relay's WHIP ingest about 15 s after an edge restart.

> **Upgrade order.** Upgrade every edge carrying a **WHIP client** output
> *before* the relay or edge it publishes into. An edge from before the
> 2026-10 codec set — any tree before the codec-fix merge `5f71c4c` (main
> through `8f4bf2c`), and every release up to v0.113.0 — panics on a current
> relay's or edge's answer (`Pt locked multiple times: 110`), and the output
> stops publishing until the flow restarts. A current WHIP output publishing
> into an old relay or edge works. See
> [supported-protocols.md](supported-protocols.md#webrtc-whipwhep).

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `type` | string | Yes | - | Must be `"webrtc"`. |
| `id` | string | Yes | - | Unique output ID. |
| `name` | string | Yes | - | Human-readable display name. |
| `mode` | string | No | `"whip_client"` | `"whip_client"` (push to endpoint) or `"whep_server"` (serve viewers). |
| `whip_url` | string | WHIP only | - | WHIP endpoint URL. Required for `whip_client` mode. |
| `bearer_token` | string | No | `null` | `whip_client` mode: sent to the WHIP endpoint as `Authorization: Bearer`. `whep_server` mode: when set, the flow's two `/whep` routes (the viewer's offer and its session `DELETE`) take this token and nothing else — no node JWT beside it, and one in its place is refused 401, whether `server.auth` is on or off; when unset, the node's own API auth applies (a valid JWT when `server.auth` is on, else open). |
| `max_viewers` | integer | No | unset | WHEP server mode only. Accepted and range-validated (1-100) but **not enforced today** — nothing outside validation reads it, so the WHEP server admits viewers without an admission cap. |
| `public_ip` | string | No | `null` | Public IP for ICE candidates (NAT traversal). |
| `accept_self_signed_cert` | boolean | No | **`true`** | `whip_client` mode only. **Defaults to ON — no TLS certificate validation** when pushing to an `https://` WHIP endpoint. Unlike the identically-named field in the [`manager` block](#manager-configuration), this one is **not** gated by `BILBYCAST_ALLOW_INSECURE=1` and nothing rejects it at validation time. Set `false` in production, or pin `cert_fingerprint`. |
| `cert_fingerprint` | string | No | `null` | SHA-256 of the expected WHIP server leaf certificate (colon-separated hex). When set, full CA-chain validation runs **and** the leaf must match — it overrides `accept_self_signed_cert`. |
| `webrtc_compatible` | boolean | No | `false` | Force a browser-safe H.264 encode (no B-frames, 8-bit 4:2:0, inline SPS/PPS per IDR). Also available on SRT outputs. Full rationale: [`transcoding.md`](transcoding.md#the-webrtc_compatible-output-flag-browser-safe-h264). |
| `video_only` | boolean | No | `false` | Only send video (audio omitted). Mutually exclusive with `audio_encode` — validation rejects the combination because an audio MID must be negotiated in SDP for the encoder to write to. |
| `program_number` | integer | No | `null` | MPTS program selector. `null` = lock onto the lowest program_number in the PAT (deterministic default); `Some(N)` = extract elementary streams from program N only. WebRTC is single-program by spec, so this only changes *which* program is sent. Must be `> 0`. See [MPTS → SPTS filtering](#mpts--spts-filtering). |
| `audio_encode` | object | No | `null` | Optional audio encoder. The only realistic codec for WebRTC is `opus`, and validation rejects anything else. When set, input AAC-LC is decoded in-process via the Phase A `AacDecoder`, encoded to Opus **in-process** via libopus / libavcodec (the default `media-codecs` feature), and written to the WebRTC audio MID via str0m. This is the marquee Phase A+B "AAC contribution → Opus distribution" path. MP2 / AC-3 / E-AC-3 / AAC-LATM sources and — since 2026-10 — a mono or stereo Opus-in-TS source are decoded and re-encoded through it too (an Opus source was dropped whatever the block said); without the block an Opus source passes through as it is. Requires `video_only=false`; no `ffmpeg` binary is needed on a default build. The encoder builds lazily on the first source audio frame after a viewer connects. See the [`audio_encode` block](#the-audio_encode-block-phase-b) below. |

**Audio:** Without `audio_encode`, an Opus source passes through: a
source carrying Opus in MPEG-TS (stream_type 0x06 + registration
descriptor `Opus`: a WHIP input's, or ffmpeg's `-c:a libopus -f mpegts`)
goes out on the WebRTC audio track as the Opus packets it carries
— no decode, no re-encode, each packet stamped on the 48 kHz RTP clock from
its PES's PTS plus the packets before it in that PES. Until 2026-10 it was
dropped (WHEP raised one Warning per process, WHIP nothing).
The Opus-in-TS `start_trim` / `end_trim` (the encoder's pre-skip on the
first packet, the padding on the last) are not applied — RTP has no way to
signal them, so a viewer hears the stream's few ms of priming, as from any
RTP Opus sender. Only one mono or stereo Opus stream goes: a source whose
PMT signals a multistream layout (more than two channels, or dual mono —
the Opus extension descriptor's `channel_config_code` other than 1 or 2) is
dropped with a Warning `opus_layout_unsupported`, once per session, with or
without `audio_encode` (the decoder here takes a single Opus stream). A
source that signals no layout (an edge's own muxer writes only the
registration descriptor) is taken as one stream. Any other source codec
leaves the output video-only without `audio_encode` (with a Warning
`codec_needs_encode` when the re-encode could carry it). Setting an
`audio_encode` block (codec: `opus`) enables
the marquee Phase A+B chain: AAC decoded in-process via Phase A's
`AacDecoder`, re-encoded as Opus in-process via Phase B's libopus /
libavcodec `AudioEncoder`, written to the str0m audio MID. See
[`audio-gateway.md`](audio-gateway.md#the-audio_encode-block--compressed-audio-egress-rtmp--hls--webrtc).

### The `audio_encode` block (Phase B)

Used by RTMP, HLS, WebRTC, and — since the Phase B extension — SRT,
UDP, RTP, and RIST TS outputs. Validation enforces a strict
codec×output matrix at config load time: RTMP allows AAC-LC / HE-AAC
v1 / HE-AAC v2; HLS and the TS outputs allow the same plus MP2 / AC-3;
WebRTC allows Opus only.

Every output that accepts `audio_encode` also accepts an optional
companion `transcode` block (channel shuffle / sample-rate /
bit-depth conversion applied to the decoded PCM *before* re-encoding).
When both blocks set the same field, `transcode` wins; `audio_encode`
fields are used as fallbacks for what `transcode` leaves unset; without a
block, `audio_encode.sample_rate` / `channels` alone are converted to —
the same stage, on every output (TS, RTMP, HLS, WebRTC, CMAF) and TS
input. CMAF honours the block since 2026-09 (it was accepted and
ignored). See
[`transcoding.md`](transcoding.md#transcode--channel-shuffle--sample-rate-conversion)
for the resolution rules, per-output coverage matrix, and worked
examples.

```json
{
  "codec": "opus",
  "bitrate_kbps": 96,
  "sample_rate": 48000,
  "channels": 2
}
```

| Field | Type | Required | Default | Description |
|---|---|---|---|---|
| `codec` | string | Yes | - | One of: `aac_lc`, `he_aac_v1`, `he_aac_v2`, `opus`, `mp2`, `ac3`. Must be valid for the parent output type per the matrix above. A seventh value, `s302m`, exists **only on the input side** — ST 2110-30, ST 2110-31 and `rtp_audio` inputs reuse this same block to wrap their PCM into TS, and -31 accepts *nothing else*. No output type accepts it. It refuses `bitrate_kbps` (302M is a lossless PCM wrap) and, when `sample_rate` is set at all, requires 48000. |
| `bitrate_kbps` | integer | No | per-codec default (AAC-LC=128, HE-AAC-v1=64, HE-AAC-v2=32, Opus=96, MP2=192, AC-3=192) | Output bitrate in kbps. Range 16..=512. |
| `sample_rate` | integer | No | input sample rate | Output sample rate (Hz). Allowed: 8000, 16000, 22050, 24000, 32000, 44100, 48000. **Opus is always carried at 48 kHz on the wire** regardless of this field. A rate other than the source's is resampled even without a `transcode` block, on every output (TS, RTMP, HLS, WebRTC, CMAF) and TS input; before 2026-09 the TS paths and HLS fed the decoded PCM to an encoder opened at this rate unconverted (a 48 kHz source through 44100 played 8.13 % slow, through 32000 33.3 %). Unset, the output rate is fixed at the source's first decoded frame and a later in-band rate change is converted to it (a splice to a 44.1 kHz source). PCM inputs (ST 2110-30, `rtp_audio`, MXL) refuse a value other than the input's at bring-up; the SDI input ignores it. |
| `channels` | integer | No | input channel count | Output channel count. Per-codec maximum: `aac_lc` 1-6 or 8 (7, 6.1, is refused: fdk-aac has no encoder mode for it, and it used to pass validation and fail at the first frame with a Critical `audio_encode` event; a `transcode` block's `channels` is held to the same set when it feeds an AAC encoder), `ac3` 1-6, `he_aac_v1` / `mp2` / `opus` 1-2, `he_aac_v2` exactly 2 (Parametric Stereo — mono and multichannel must use `aac_lc` / `he_aac_v1`), `s302m` 2, 4, 6 or 8. Out-of-range values are rejected at config load. On every output and TS input a count other than the source's is converted even without a `transcode` block (before 2026-09 RTMP refused it with a Critical `audio_encode` event, WebRTC dropped every frame, CMAF kept L / R of a 5.1 source) — the standard downmix for 5.1 / 7.1 / quad → stereo (ITU-R BS.775, Lt/Rt), the transcode stage's defaults for mono ↔ stereo, otherwise the channels in order with silence for any missing; before 2026-09 the PCM was truncated (5.1 → stereo kept L and R and lost the centre). The conversion follows the source's channel count as it changes in-band (a 5.1 ↔ 2.0 switch between programme and ads) — it used to be built once, and a 5.1 downmix silenced the output through the stereo stretch; unset, the output keeps the source's first channel count and a later change is converted to it. |
| `source_audio_pid` | integer | No | unset | Pin which source audio PID is re-encoded on a multi-track program. Unset = the first PID whose `stream_type` matches. A pin absent from the live PMT falls back to first-matching-codec audio and raises the Warning event `audio_source_pid_not_found` (also logged). The in-place transcoder is single-program: to produce e.g. an English and a French output, create one output per track, each with its own `program_number` filter, this pin, and its own `audio_encode`. RTMP, CMAF, WebRTC and HLS outputs honour it too (releases up to 0.116.0 ignored it there). Unset, RTMP / CMAF / WebRTC take the program's first audio stream the output can publish (the first of any codec only when there is none, which raises `audio_codec_unpublishable`; releases up to 0.116.0 took the first of any codec), and HLS the last one it can decode. A pin those outputs cannot use — absent, or a codec they cannot publish (AC-4 on all four, Opus-in-TS on RTMP and CMAF, and on a build without `media-codecs` anything but AAC on RTMP and CMAF and anything but Opus and AAC on WebRTC) — leaves the output on the stream it takes unset, with the same Warning whenever that stream is not the pin. See [`transcoding.md`](transcoding.md#source_audio_pid--pinning-the-source-track). |
| `ts_signalling` | string | No | `auto` | **`codec: "ac3"` on a TS output (SRT / RIST / UDP / RTP) or a TS-carrying input only.** How the re-encoded AC-3 is signalled in the output PMT: `dvb` = `stream_type 0x06` + "AC-3" registration + AC-3_descriptor (0x6A); `atsc` = `stream_type 0x81` + "AC-3" registration; `auto` follows the first source PMT the output sees (DVB evidence ⇒ `dvb`, otherwise `atsc`) and is then latched for the output's lifetime, so an input switch never flips it. Refused on any other codec, on HLS (its own AC-3 remux is always ATSC; an HLS output without `audio_encode` segments the flow as-is, so an ingress DVB-flavoured AC-3 transcode reaches it as `0x06` — pin `atsc` on the input if players need `0x81`) and on PCM inputs (ST 2110-30, `rtp_audio`; ST 2110-31, SDI and MXL audio from edge 0.113.0). Capability `audio-ts-signalling` (edge 0.113.0+; 0.112.0 honours the field and advertises `video-encode-scan`). The re-encoded AC-3 rides PES `private_stream_1` (0xBD) in both carriages. **Behaviour change**: a DVB source's AC-3 output used to be `0x81` with no descriptors; under `auto` it is now DVB carriage — set `atsc` to keep `0x81`. See [`transcoding.md`](transcoding.md) ("What the output PMT says"). |

**Encoding is in-process on every shipped build.** `aac_lc` /
`he_aac_v1` / `he_aac_v2` go to Fraunhofer FDK AAC (`fdk-aac`) and
`opus` / `mp2` / `ac3` to libavcodec + libopus (`media-codecs`); both
features are on by default and on all three release artefacts, so no
`ffmpeg` binary is consulted at any point. The ffmpeg-subprocess
backend — and the HLS "refuses to start when ffmpeg is missing in
PATH" behaviour — exists only on a build with those features compiled
out.

**AC-3 / E-AC-3 sources** (behaviour change, 2026-09) decode without
dynamic-range compression (`drc_scale` 0 — the compression used to be
baked into every re-encode) and with the zero-bit-mantissa dither seeded
per frame, on every path; an AC-3 re-encode carries the source's
`dialnorm` (it wrote -31 over a -24 dB programme: 7 dB louder on a
receiver that normalises to it). See
[`transcoding.md`](transcoding.md#ac-3--e-ac-3-sources-no-dynamic-range-compression-consistent-dither-dialnorm-carried).

**Failure modes:** the encoder is opt-in. When the input is
non-AAC-LC, the flow input cannot carry TS audio (PCM-only sources),
or the encoder spawn / restart cap is exhausted, the output emits a
Critical `audio_encode` event to the manager and audio is dropped
silently for the rest of the output's lifetime (video continues). See
[`events-and-alarms.md`](events-and-alarms.md#audio-encoder-audio_encode)
for the full event reference.

**HE-AAC v2 caveat:** `he_aac_v2` is a property of the binary, not of
anything installed on the host — with `fdk-aac` compiled in (the
default) the vendored Fraunhofer encoder handles it. Only on a build
without that feature does it fall back to a subprocess, which then
demands an ffmpeg built with `libfdk_aac` and refuses to start without
it. (HLS is stricter: on a `media-codecs` build with `fdk-aac` compiled
out it rejects HE-AAC v1/v2 outright rather than falling back.)

### Display Output (HDMI / DisplayPort + ALSA)

Decode the flow's video + audio and render to a **physical Linux
display connector** (HDMI / DisplayPort) plus an ALSA audio device.
Useful for stadium / OB-truck / MCR / gallery confidence monitors that
the operator wants the manager to control alongside every other
output.

```json
{
  "type": "display",
  "id": "disp-1",
  "name": "Green-room HDMI",
  "device": "HDMI-A-1",
  "audio_device": "hw:0,3",
  "program_number": null,
  "audio_track_index": 0,
  "audio_channel_pair": [0, 1],
  "scaling_mode": "match_source",
  "sync_mode": "vsync_to_display",
  "show_audio_bars": true
}
```

- **`device`** (required) — KMS connector name from
  [`HealthPayload.display_devices`](events-and-alarms.md#display-output-events-display).
  Validated against the canonical KMS pattern `^[A-Z][A-Z0-9-]{0,63}$`
  (e.g. `HDMI-A-1`, `DP-2`, `DVI-D-1`).
- **`audio_device`** — ALSA device id (`hw:N,M` / `plughw:N,M` /
  `default` / `sysdefault` / `pulse`). `null` mutes audio playback —
  the output renders video only. The manager UI populates this from
  the connector's enumerated `alsa_device` field; operators can
  override. Audio sample rate and channel count adapt per-frame to
  whatever the source decoder reports — AAC / MP2 / AC-3 / E-AC-3 at
  any rate the device's plug layer supports works without further
  configuration. Use `plughw:N,M` (not raw `hw:`) when your sink only
  speaks 48 kHz but the source might carry 44.1 / 32 / 96 kHz audio
  so ALSA's automatic resampler engages.
- **`program_number`** — MPTS program filter (1-based). `null` selects
  the lowest program in the active input's PAT.
- **`audio_track_index`** — 0-based index into the program's audio
  elementary streams (`0..=15`). Lets the operator pick `EN` over `ES`
  on dual-language broadcasts.
- **`audio_channel_pair`** — which two channels of the decoded
  multichannel audio drive the stereo ALSA sink. Default `[0, 1]` =
  L/R. Both indices must be `< 8` and not equal.
- **`scaling_mode`** — `"match_source"` (default) or `"monitor_native"`.
  `match_source` re-modesets the panel to the smallest connector mode
  that covers the source's `(width, height)` on the first decoded frame
  (and again on any source-shape change) — no scaling cost, tightest
  A/V timing. `monitor_native` holds the panel at its EDID-preferred
  mode and upscales the source via libswscale — the right pick for
  fixed-mode panels (HDCP-locked displays, signage) and most desktop
  monitors that handle their native mode best.
- **`sync_mode`** — only `"vsync_to_display"` in v1: the renderer
  paces to monitor vsync and dup/drops video to track the audio
  master clock. PTP-genlocked / PCR-master modes land in v2.
- **`show_audio_bars`** — `true` to render a per-PID, per-channel
  audio level meter strip across the bottom 12 % of the picture (peak
  + RMS bar with a 1.5 s peak-hold tick; green ≤ -18 dBFS, yellow
  -18 → -3 dBFS, red > -3 dBFS). Independent of `audio_track_index` —
  every audio PID in the active program is decoded and metered, even
  ones not routed to ALSA. Adds an independent multi-PID audio
  decoder pool (~15 resource-budget units per output, ~1-2 % CPU per
  PID at typical broadcast bitrates). Defaults `false`.

  **How the bars reach the panel matters on a zero-copy host.** The output
  first tries to program a dedicated KMS overlay plane, composed in hardware at
  no per-frame cost; `display_stats.bars_overlay_enabled` reports whether it
  got one. On a host with no drivable overlay plane the edge falls back to
  baking the bars on the CPU, which forces **every** zero-copy (VAAPI / RKMPP)
  surface through a per-frame GPU→CPU download so the primary dumb buffer can
  be blitted. `download_count` then climbs on every frame and `blit_us_avg`
  rises — exactly the reading that otherwise means "this host cannot do
  zero-copy", so check `bars_overlay_enabled` before drawing that conclusion.
  Sources above 1920×1080 skip the bake entirely (it would exceed the CPU-blit
  ceiling), so on a 4K zero-copy source bars are simply **absent** while the
  fallback is engaged. The output retries the overlay periodically and restores
  hardware composition on its own when one becomes available.

- **`hw_decode`** — which decoder this output opens. `"auto"` (the default,
  same as unset) picks the best backend this build has compiled in and this
  host probed, in the order **VAAPI ≻ NVDEC ≻ QSV ≻ RKMPP ≻ CPU**. `"cpu"`
  forces software libavcodec, which leaves hardware sessions free for
  transcode flows elsewhere on the node. `"nvdec"` / `"qsv"` / `"vaapi"` /
  `"rkmpp"` force one backend.

  **A forced backend the host cannot satisfy does not stop the output.** The
  broadcast invariant here is that a display output never goes dark for a
  hardware-availability reason: the edge emits the Warning
  `display_hw_decode_unavailable_falling_back` — with `reason` one of
  `feature_disabled` (not in this build), `driver_missing` (build has it, the
  probe found no usable driver) or `probe_unavailable` (the probe did not run)
  — and runs CPU so the picture stays on screen. Read `decoder_kind` on
  `display_stats` to tell the two CPU cases apart: it says `"cpu (hw
  unavailable)"` after a fallback and plain `"cpu"` when CPU is what you asked
  for or what `auto` resolved to.

  VAAPI and RKMPP additionally enable zero-copy DMA-BUF scanout, reported as
  `decoder_kind` `"vaapi-zerocopy"` / `"rkmpp-zerocopy"`. That label is
  **static**: it says which path was chosen, not whether the copy is actually
  being skipped this second. Watch `download_count` for that — and read
  `bars_overlay_enabled` first (see `show_audio_bars` above), because a
  CPU-baked audio meter forces a download on every frame on a host that is
  otherwise perfectly capable of zero-copy.

- **`mpeg2_cpu_decode`** — override the fleet-wide "MPEG-2 decodes on
  CPU" policy for this output. Unset (default) keeps it; `false` opts
  out so MPEG-2 uses the hardware backend; `true` forces CPU even on a
  backend that is otherwise exempt (NVDEC).

  MPEG-2 is pinned to CPU on every hardware backend except NVDEC. On
  **RKMPP** that is a capability fact — the vendored fork registers no
  MPEG-2 decoder at all. On **VAAPI** it is a conservative default
  rather than a measurement: a matched A/B on Intel iHD put CPU at
  27–29 fps / 2.3 drops-per-second against VAAPI's 27–30 / 2.0 —
  parity within noise — at a cost of roughly 15 points of process CPU.
  The pin is source-agnostic, so it also applies to an MPEG-2
  *contribution* feed on a monitoring wall, not just a media player.

  Set `false` only if you have measured this host. A backend that then
  fails MPEG-2 at run time is pinned back to CPU automatically and this
  field does **not** override that runtime-learned pin — so opting out
  can cost frames but cannot wedge the output.

- **`present_lead_ms`** — how far ahead of the panel the wall-clock pacer
  buffers, in milliseconds. Range `0..=1000`. Unset (default) resolves
  per **live decoder**: `200` on RKMPP, `0` — bit-for-bit unchanged — on
  every other backend.

  The pacer sleeps until each frame's due time, which absorbs arrival
  jitter perfectly right up until a frame arrives *after* its due time.
  Past that there is nothing left to sleep: the frame is presented
  immediately on top of the previous one and the next waits its full
  slot. That short/long pair is what an operator sees as stutter, and
  because every frame is still presented, no loss counter moves — which
  is why it went undiagnosed until `present_bucket` was added (issue
  #104). RKMPP's `receive_frame` blocks up to 17 ms and delivers in
  bursts; VAAPI's returns in ~1 µs and never triggers it.

  Lead time moves every target later, which in practice keeps
  `lead / frame_period` frames buffered ahead of the panel so a burst is
  served from that backlog. Measured on RK3568 at 25 fps, presents
  landing on target: 70 % at `0`, 68 % at `40`, 81 % at `80`, 98 % at
  `120`, 99.8 % at `200`. One frame period buys nothing — the elbow is
  ~120 ms and 200 ms saturates.

  The cost is exactly that much added display latency, and nothing else:
  the setting lives on the muted / video-only pacing branch, so there is
  no audio for the picture to fall out of sync with. Set `0` where a
  confidence monitor's latency matters more than its smoothness.

  Two limits worth knowing. It is **clamped at run time** to what the
  decode queue can hold (`MPSC_VIDEO_DEPTH / 3` frames) — a lead deeper
  than the queue does not buffer, it spills onto
  `frames_dropped_mpsc_full`. And it **does not apply to an output with
  an `audio_device`**: that path paces against the measured ALSA playout
  position, which has no anchor to seed, so an audio-enabled display
  output on RKMPP still has the fault.

- **`present_vblank_cadence`** — schedule frames onto whole vblanks
  instead of onto wall-clock instants. Boolean, **default off**.

  **Read once, when the display output starts.** Nothing re-reads it at run
  time, and the config diff *replaces* a changed output rather than patching it
  — `remove_output` followed by `add_output` — so pushing this field tears the
  display output down (DRM master released, ALSA closed) and rebuilds it. On a
  display output that is a visible modeset and decoder re-open, not a
  next-frame change. Toggle it in a maintenance window, not on air.

  `present_lead_ms` above fixes frames arriving late. This fixes a
  different fault that survives it: the panel and the source run on
  independent crystals — this fleet's panels sit between −54.69 and
  +64.32 ppm of nominal — so even a perfectly-paced target slides against
  the scanout raster. When it drifts near a vblank boundary,
  sub-millisecond scheduling noise decides which of two adjacent vblanks
  catches the flip, and the panel shows one frame for one vblank and the
  next for three. Nothing is late and nothing is dropped, so **every loss
  counter reads clean while the picture judders** (issue #112).

  With this on, each frame is held for the whole number of vblanks its
  cadence allocates — a flat 2,2,2 at 25p on a 50 Hz panel, a generated
  3,2,3,2 pulldown at 24p on 60 Hz. Crystal drift is *absorbed* rather
  than corrected, surfacing as one longer or shorter hold per beat
  period (roughly every ten minutes at 33 ppm) instead of a continuous
  sub-frame slide.

  **It declines to engage more often than it engages, by design.** All of
  the following must hold, and any one of them keeps the existing
  wall-clock path with no loss of behaviour:

  - The driver's flip clock has earned trust — a full measurement window
    completed and agreed with the mode's advertised refresh. A driver
    reporting a fabricated or stalled timebase is never scheduled against.
  - The rate pair is schedulable: panel ÷ source must land in `1.0..=16.0`.
    A source *faster* than the panel needs frame dropping, which is a
    different algorithm and is not implemented — 60p on a 50 Hz panel is
    declined.
  - **No audio clock is master.** The gate is the live pacing reference, not
    the config field: the resolver tests whether an ALSA playout position is
    currently driving the pacer, and disengages an already-engaged cadence the
    moment one comes up. So an output that has an `audio_device` configured
    *can* engage when audio never opened (`display_audio_device_invalid`, or
    `display_audio_open_failed` from a device that refused its parameters) or the
    source carries none. Audio is master on that path and holding frames on
    the vblank raster would fight it; locking video to the panel is only sound
    once audio is resampled to the same clock, which this does not do.
  - There is **headroom**: the per-frame **download + blit-and-present** cost
    must sit under 60 % of the frame period. Decode time is *not* part of this
    gate — that is the separate `decode_us_avg` counter. Where the budget is
    exceeded, holding a frame pushes the next decode past its slot and the
    queue sheds. Measured per 40 ms frame: RK3568 3 749 µs (9.4 %), bilby-bite
    10 750 µs (26.9 %), RK3588 13 891 µs (34.7 %) all engage; an Intel
    Gen9 NUC at 32 093 µs (80.2 %) is refused. Sampled over a rolling 40-frame
    window and **only while the cadence is disengaged**, because the blit
    timer spans the hold loop and an engaged frame's cost therefore includes
    its own hold — the same RK3588 reads 13 891 µs off and 39 536 µs on, so
    gating on an engaged sample would refuse the node this works best on.

  A **runaway guard** backs all of that at run time. A correct cadence
  sheds exactly zero frames, so any shedding that persists across two
  consecutive 2-second samples disengages the feature and reverts to
  wall-clock pacing, with an escalating cooldown that gives up entirely
  after three failures on one output. Watch `cadence_disengaged` — any
  non-zero value means this host could not hold frames and said so.

  Measured on RK3588 at 25p on a 50 Hz panel: presents on target 94.0 %
  off, 100.0 % on (71 of 72 five-second windows exact). On the Gen9 NUC
  the headroom precondition refuses and the node is untouched; forced on
  before that precondition existed it fell to 49.5 % on-target and
  24.999 → 19.988 fps with 441 dropped frames, which is what the guard
  and the precondition exist to prevent.

  Off by default pending fleet validation. Turn it on where you can see
  a panel and confirm the result.

**Build prerequisites.** `display` is Linux-only and gated on the
`display` Cargo feature (off by default). Schema is unconditional —
configs round-trip on every platform. On non-Linux / non-feature
builds the output is refused at start; `display_device_invalid` is in
the error's text only, not a code on the ack. Install:

```sh
sudo apt install libasound2-dev
cargo build --release --features display
```

**Mode selection.** Driven by `scaling_mode`:

- **`match_source`** (default). The display task opens the connector
  at its preferred mode, then re-modesets to the smallest connector
  mode whose dimensions are both ≥ source on the first decoded frame.
  A 1080p source on a 4K panel lands at 1080p (no CPU upscale spike),
  a 720p source lands at 720p. Refresh rate stays at the panel's
  preferred / native rate — desktop monitors that advertise low-rate
  EDID modes (24 / 25 / 30 Hz) typically can't drive them without
  flicker or sync loss, so we don't switch into them. The audio-master
  dup/drop logic in the display loop handles the source-fps-vs-panel-
  refresh cadence (every consumer media player on a 60 Hz monitor does
  it the same way). Mid-stream resolution changes and operator input
  switches re-arm the autodetect.
- **`monitor_native`**. The display task opens the connector at its
  preferred (panel-native) mode and **holds it** for the lifetime of
  the output. Source frames are upscaled to fill the panel via
  libswscale. Pick this on fixed-mode panels (HDCP-locked, signage)
  and most desktop monitors — modern panels handle their native mode
  significantly better than non-native ones (no scaler ghosting, no
  EDID-mode flicker). Cost: one libswscale upscale per frame in the
  display task; negligible at typical 1080p → 4K ratios.

The deprecated config fields `resolution` / `refresh_hz` are accepted
by the deserializer for backward-compat round-trip but ignored at
runtime — re-save the output via the manager UI to drop them.

**Codec coverage.** Video: H.264 + HEVC (software decode via
libavcodec — same backend as content-analysis). Audio: AAC family
(in-process via fdk-aac), MP2 / AC-3 / E-AC-3 (in-process via the new
`video-engine::AudioDecoder` libavcodec wrapper) — every common
broadcast audio codec works out of the box.

**A/V sync = audio is master.** The audio child task's blocking ALSA
write *is* the wall clock; the display task reads a lock-free
`AudioClock` per-frame and dup/drops video to keep the offset within
±1 frame period. ALSA xrun (`EPIPE`) → `prepare()` and continue
without nudging the anchor (clock pauses for the recovery window —
psychoacoustically less harmful than a fast-forward).

**Capacity.** Each running display output consumes 275 resource-budget
units (1080p30 baseline — 250 for the SW video decode, 5 for ALSA, 20
for the KMS render). 4K60 outputs scale to ≈1025 — comparable to a
4K60 SW transcode. See [Capacity & resource budget](#capacity--resource-budget).

**Limitations (v1, called out explicitly):**

- Software video decode only. Hardware decode (VAAPI / NVDEC) is
  scheduled for v2 behind the `display-vaapi` / `display-nvdec`
  Cargo features (placeholders today).
- HDMI hotplug rediscovery is startup-only. New connectors require
  an edge restart to appear in `display_devices`.
- Multichannel passthrough (5.1/7.1 LPCM over HDMI) is downmixed to
  the configured stereo `audio_channel_pair`. Full passthrough is
  v2.
- No HDR / colour-management / SCTE-104 / closed-caption rendering.
- One display output renders to a given connector at a time. **Multiple
  flows may configure outputs that target the same `(device,
  audio_device)` pair** — KMS / ALSA only let one writer hold the
  device at a time, so the per-edge `DisplayClaimRegistry` serialises
  them. **First to start wins** the slot; the others register as FCFS
  waiters and emit `display_output_waiting` (Info, `details` carry
  `holder_*` and `queue_position`). When the holder stops (manual
  stop, output removal, fatal error), the next live waiter is
  promoted automatically — `display_output_acquired` fires, and the
  modeset proceeds as a fresh `display_started`. Take-over is a few
  hundred milliseconds (KMS modeset + ALSA open). Useful for hot
  primary/backup confidence-monitor swaps where the operator just
  stops one flow and the next one already configured for the same
  HDMI takes over without manual reconfiguration. The static-config
  validator no longer rejects duplicates — it logs a `warn!` and
  lets the runtime queue handle it.

**Host prerequisites (NVIDIA / desktop systems).** Because the display
output programs the connector's CRTC directly, the host must satisfy a
few KMS/DRM conditions before a picture appears — most commonly
`nvidia-drm.modeset=1` on NVIDIA GPUs, and **no desktop compositor**
holding the DRM master (stop GDM / run headless). A compositor-held
master surfaces as a Warning `display_output_waiting` event carrying
`kms_error_code: display_master_busy`; a driver that stops posting
page-flip completions surfaces as the Warning `display_flip_timeout` event.
The full setup recipe (NVIDIA modeset, driver currency, stopping/
restoring the desktop, console/VT noise) lives in
[`docs/installation.md`](installation.md#local-display-output-display-feature-linux-only)
under *Host prerequisites (NVIDIA GPUs + desktop systems)*.

See [`docs/events-and-alarms.md`](events-and-alarms.md#display-output-events-display)
for the full event catalogue, including `display_mode_set_failed`,
`display_master_busy`, `display_flip_timeout`,
`display_audio_device_invalid`, `display_audio_open_failed`,
`display_frame_loss_sustained` / `display_frame_loss_recovered`,
`display_subscriber_lagged`.
(`display_device_unavailable`, `display_decoder_overload` and
`display_av_drift` appear in older revisions of this list but were never
implemented — see the catalogue.)

### SDI Output (Blackmagic DeckLink playout)

Decodes the flow and plays it out of a Blackmagic **DeckLink** SDI
connector — video plus embedded audio, scheduled on the card's own
clock. Same Cargo feature gate as the SDI input (`sdi-decklink`,
default off).

```json
{
  "type": "sdi",
  "id": "sdi-out1",
  "name": "SDI monitor",
  "device": "DeckLink Quad (2)",
  "mode": "Hi50",
  "pixel_format": "uyvy422",
  "audio_channels": 2,
  "audio_offset_ms": 0,
  "program_number": null
}
```

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `type` | string | — | Always `"sdi"`. |
| `device` | string | — | **Required**, non-empty. Same namespace as the input's. On 8-port Quad cards mind the connector-pair routing — a sub-device playing out while its own connector carries an input emits on its *pair partner's* connector ([`sdi.md`](sdi.md)). |
| `mode` | string | — | **Required**, and explicit: a 4-character DeckLink mode FourCC (`"Hi50"`, `"Hp25"`, …). `"auto"` is **rejected at validation** — playout has nothing to auto-detect from. Must match the decoded video's raster; mismatched frames are dropped with `sdi_playout_raster_mismatch` rather than displayed garbled. |
| `pixel_format` | string | `"uyvy422"` | Only `"uyvy422"` (8-bit); anything else is rejected at config load. 10-bit playout is not implemented. |
| `audio_channels` | u8 | `2` | `0` / `2` / `8` / `16`; `0` = video-only. The flow's audio is decoded (AAC / MP2 / AC-3 / E-AC-3), interleaved to this channel count and lip-synced to video on the shared playout clock. Fixed **48 kHz** — a non-48 kHz track is dropped with an alarm (no resampler yet). Opus and AC-4 are not handled; those flows play out video-only. |
| `program_number` | u16 | *(lowest in PAT)* | MPTS down-select, like every other output. `0` is rejected (reserved for the NIT). |
| `audio_offset_ms` | i32 | `0` | Operator A/V-sync trim, validated to `-1000..=1000`. **Positive delays audio** (plays later — corrects audio-early); **negative advances it**. Applied as a constant shift to each scheduled audio block's card time; the drift-free sample counter is untouched, so the trim never accumulates. Use it to null a residual lip-sync offset measured on a real reference monitor. |

Only **8-bit 4:2:0/4:2:2** decoded video can be packed to UYVY422; a
4:4:4 or 10-bit source drops frames with
`sdi_playout_chroma_unsupported` rather than displaying corrupted
colour. An unsupported `mode`/`device` is **fatal** for the output (a
retry cannot fix a config problem); a device that vanishes mid-run
re-opens with backoff.

Cost model: **275 units** (CPU decode, 1080p-class) — the same weight
as a display output. Full pipeline, telemetry, loopback-verification
notes and the genlock caveat: [`docs/sdi.md`](sdi.md#sdi-output-playout).

### MXL Outputs (`mxl_video` / `mxl_audio` / `mxl_anc`)

Publish the flow onto the same-host MXL shared-memory bus — the egress
mirror of the [MXL inputs](#mxl-inputs-mxl_video--mxl_audio--mxl_anc).
Same `mxl` Cargo feature gate (default off) and the same **PTP-mandatory**
constraint. As with the inputs, the **video** bridge is implemented and
the **audio** bridge is a known TODO.

```json
{
  "type": "mxl_video",
  "id": "mxl-out1",
  "name": "MXL program out",
  "domain_path": "/dev/shm/mxl-domain",
  "flow_name": "program-video",
  "width": 1920,
  "height": 1080,
  "frame_rate_num": 30000,
  "frame_rate_den": 1001,
  "clock_domain": 0
}
```

| Field | Type | Default | Notes |
|-------|------|---------|-------|
| `type` | string | — | `"mxl_video"`, `"mxl_audio"` or `"mxl_anc"`. |
| `id` / `name` | string | — | Standard output identity. |
| `active` | bool | `true` | Whether the engine spawns it. |
| `domain_path` | string | — | **Required.** MXL domain directory on tmpfs/ramfs. |
| `flow_name` | string | — | **Required.** libmxl flow name to publish onto. |
| `clock_domain` | u8 | *(inherits flow)* | PTP clock domain `0..=127`. |

`mxl_video` adds `width` / `height` / `frame_rate_num` /
`frame_rate_den` (it decodes the flow's TS and produces V210 grains);
`mxl_audio` adds `channels` + `packet_time_us`; `mxl_anc` carries only
the domain reference + `clock_domain`. See
[`mxl-integration-plan.md`](mxl-integration-plan.md) for the essence path
detail.

### Bonded Output

Sends a media flow over the bilbycast multi-path bonding stack —
the Rust replacement for appliances like Peplink/SpeedFusion in
broadcast contribution paths. Multiple network paths are
aggregated for throughput and failover.

```json
{
  "type": "bonded",
  "id": "out-bonded",
  "name": "Bonded send",
  "bond_flow_id": 42,
  "paths": [
    { "id": 0, "name": "lte-0", "transport": { "type": "udp", "remote": "203.0.113.10:5500" } },
    { "id": 1, "name": "lte-1", "transport": { "type": "udp", "remote": "203.0.113.10:5501" } }
  ],
  "scheduler": "adaptive",
  "encryption_key": "<64 hex chars>"
}
```

`bond_flow_id` and `paths` are required and must match the receiver end;
addresses are per-leg, inside `paths[].transport`. `encryption_key` is the
shared 64-hex-char (32-byte) AEAD key — there is no `remote_addr` or `psk`
field on a bonded output. The key covers UDP and relay legs; it cannot
cover a RIST leg, so a keyed bond with one is refused on every write route
and, held in a config already, does not start (Critical
`bond_rist_leg_unencrypted`).

The full Bonded protocol — path adapters, link selection, latency
budget, FEC — is covered in [`bilbycast-bonding/CLAUDE.md`](../../bilbycast-bonding/CLAUDE.md)
and [`docs/bonding.md`](bonding.md). The bonded receiver at the
other end uses the matching [Bonded Input](#bonded-input).

---

## Flow Assembly (PID bus — SPTS / MPTS from N inputs)

A flow can optionally carry an `assembly` block that tells the runtime to stop forwarding one input verbatim and instead **build a fresh MPEG-TS from elementary streams pulled off any of the flow's inputs**. The same broadcast channel that a passthrough flow uses then carries the assembled TS, so every existing output type consumes it unchanged — UDP, RTP (with or without 2022-1 FEC / 2022-7), SRT (incl. bonded / 2022-7), RIST (incl. ARQ), RTMP/RTMPS, HLS, CMAF / CMAF-LL (incl. ClearKey CENC), WebRTC WHIP/WHEP. RTMP and WebRTC demux one program out by default (lowest `program_number` in the PAT, or the output-level `program_number` override).

Flows without an `assembly` block — or with `assembly.kind = passthrough` — run exactly as before. Existing configs are unaffected.

### Three operating modes (pick one per flow)

Flows can run in one of three modes — all coexist in the same edge build, all use the same outputs:

| Mode | When to pick it | Output PIDs on input switch | Input-switcher (`ActivateInput`) behaviour |
|---|---|---|---|
| **Passthrough** (`assembly = null` or `kind = "passthrough"`) | One input is "live" at a time; you want the receiver to see whatever PIDs that input declared, byte-for-byte. | **Change** — receivers see new PMT versions and re-tune. `TsContinuityFixer` injects PSI and sets DI to keep the cutover seamless; the CC jump at the cut is left to the receiver. | Flips which input's bytes are forwarded to outputs. Classic switcher behaviour. |
| **Assembly without Switch slots** (`kind = "spts" \| "mpts"`, slots use `pid` / `essence` / `hitless`) | You want a fresh PMT layout — unified output PIDs (e.g. always video on `0x100`) — built from one input or from a 2022-7 redundant pair. Every referenced input runs concurrently and contributes ES simultaneously. | **Stay unified** — every slot's `out_pid` is fixed by the assembly. | No-op for the data path. Every input contributes ES simultaneously regardless of which is "active". |
| **Assembly with Switch slots** (`kind = "spts" \| "mpts"`, one or more slots use `switch`) | You want operator-driven N-input switching with **unified output PIDs** — receivers stay locked across switches. All N legs — one an input — subscribe concurrently (warm) so cutover is instant. | **Stay unified** — the slot's `out_pid` is fixed; only the source leg flips. PMT version bumps mod 32 + DI=1 on the next PCR for the affected `out_pid` so receivers re-anchor STC without re-tuning. | Flips the active leg of every Switch slot whose leg list contains the named input. Slots without that input as a leg are silent. |

The three modes can be mixed within an MPTS — one program can run as passthrough-style explicit `pid` slots, another can use `hitless` for redundancy, a third can use `switch` for operator-driven multi-cam. PIDs always behave per the slot source type.

### `assembly.kind`

| Kind | What it builds | Program count | PCR requirement |
|------|----------------|---------------|-----------------|
| `passthrough` | No assembly. Forwards the active input's bytes. Runtime-equivalent to `"assembly": null`. | must be empty (`programs = []`) | must be absent |
| `spts` | Single-program TS synthesised from selected ES slots. | exactly one program | flow-level *or* program-level `pcr_source` required (program-level wins) |
| `mpts` | Multi-program TS with fresh PAT listing every program and one synthesised PMT per program. | one or more programs, unique `program_number` per program | every program needs an effective `pcr_source` (its own, or the flow-level fallback) |

### Minimal SPTS example — mixing video from input A with audio from input B

```json
{
  "id": "mixed-feed",
  "name": "Mixed Feed",
  "input_ids": ["cam-a", "mic-b"],
  "output_ids": ["udp-out", "srt-out"],
  "assembly": {
    "kind": "spts",
    "pcr_source": { "input_id": "cam-a", "pid": 256 },
    "programs": [
      {
        "program_number": 1,
        "service_name": "Mixed",
        "pmt_pid": 4096,
        "streams": [
          { "source": { "type": "pid", "input_id": "cam-a", "source_pid": 256 }, "out_pid": 256, "stream_type": 27,  "label": "Video (cam A)" },
          { "source": { "type": "pid", "input_id": "mic-b", "source_pid": 257 }, "out_pid": 257, "stream_type": 15,  "label": "Audio (mic B)" }
        ]
      }
    ]
  }
}
```

`cam-a` and `mic-b` must share a master clock: two ST 2110 or MXL inputs on one PTP domain, or two WebRTC / WHEP inputs. Any other two inputs run on clocks of their own, and a program that would play them together is refused (`pid_bus_master_clock_mismatch`).

### Minimal MPTS example — two programs from three inputs

```json
"assembly": {
  "kind": "mpts",
  "pcr_source": { "input_id": "cam-a", "pid": 256 },
  "programs": [
    {
      "program_number": 1,
      "service_name": "Studio 1",
      "pmt_pid": 4096,
      "pcr_source": { "input_id": "cam-a", "pid": 256 },
      "streams": [
        { "source": { "type": "pid", "input_id": "cam-a", "source_pid": 256 }, "out_pid": 256, "stream_type": 27 },
        { "source": { "type": "essence", "input_id": "mic-a", "kind": "audio" }, "out_pid": 257, "stream_type": 15 }
      ]
    },
    {
      "program_number": 2,
      "service_name": "Studio 2",
      "pmt_pid": 4112,
      "pcr_source": { "input_id": "cam-b", "pid": 256 },
      "streams": [
        { "source": { "type": "pid", "input_id": "cam-b", "source_pid": 256 }, "out_pid": 272, "stream_type": 36 },
        { "source": { "type": "pid", "input_id": "cam-b", "source_pid": 257 }, "out_pid": 273, "stream_type": 15 }
      ]
    }
  ]
}
```

### Slot `source` — where the bytes come from

Every slot in a program's `streams[]` has a `source` picked from four variants:

- **`"pid"`** — explicit PID off a named input: `{ "type": "pid", "input_id": "...", "source_pid": 256 }`. Use when the operator knows the exact upstream PID (picked from the input's live PSI catalogue, or published in a written spec).
- **`"essence"`** — first ES of a given kind off a named input: `{ "type": "essence", "input_id": "...", "kind": "video" | "audio" | "subtitle" | "data" }`. Useful when the upstream input is single-program and the operator just wants "its video" / "its audio" without binding to a specific PID. Resolves at flow start against the input's PSI catalogue (Phase 2); re-resolves on `UpdateFlowAssembly`.
- **`"hitless"`** — pre-bus merger over two carriers of the same ES: `{ "type": "hitless", "primary": { <slot source> }, "backup": { <slot source> }, "mode": …, "stall_ms": …, "reorder_window": …, "path_differential_ms": … }` (all four optional). Both legs publish onto the bus independently and a merger task republishes one stream. A leg whose input the flow is not running (an input the flow does not list yet, or a saved member an edit took back out because it could not bind) is taken by the merger once the flow starts that input: an `add_input`, or an `update_flow` / `update_config` that changes the flow's roster otherwise and so brings back a member saved but not running, starts it with the slot's leg list unchanged (an edit that leaves the roster as it is retries no input; one that cannot bind is taken back out, as any input is). A backup leg's input joins with nothing on air changed. On a `primary_preference` slot a primary's takes the slot back from its backup at its first packet, as on any primary recovery: a cut (mid-PES, at no random-access point). A `seq_aware` slot prefers neither leg, forwarding whichever leg's copy of each datagram comes first, so a primary's joins the merge as a backup's does, with nothing on air changed where the legs carry the same stream. A leg whose input failed to bind when the flow started is not taken this way: the input is still a member to the flow, so no edit retries it and `add_input` refuses it `input_already_member`, and it comes back only with a restart. Up to 0.119.0 the running flow refused such an input (`hitless_leg_change_requires_restart`), and the slot ran without that leg until the flow restarted; an edge that takes it advertises the capability `hitless_leg_hot_add`. A roster edit that adds a leg's input to the saved flow, or removes one, restarts the flow. `mode: "primary_preference"` (the default) forwards the primary verbatim and flips to the backup when no primary packet has arrived for `stall_ms` (20–5000, default 200); primary traffic resumption brings it back. `mode: "seq_aware"` is SMPTE 2022-7 merging on each packet's upstream RTP sequence number, so both legs must reach the PID bus carrying one: an `rtp` (FEC-decoded too) or `rist` input with no ingress transcode (`audio_encode` / `video_encode`), `program_number`, `pid_overrides` or `pid_map`, and either owned by an assembled flow or set `passthrough_clock: true` — a flow with no `assembly` regenerates its inputs' PCR and PTS, which rewrites the stream. SRT, UDP and every other input carry none. Any other leg is refused (`hitless_seq_aware_leg_unsequenced`), on config save, on a hot swap, and on any flow create / update, input create or update, or `add_input` that would leave one (an input create because a flow can name a leg not yet defined) — whichever flow's slot the leg is on, since the flow that owns a leg's input decides whether its clock is regenerated (an edit is refused only over the legs it involves); an edge taking a whole config that has such a slot — at load, on `POST /api/v1/config/reload` or `PUT /api/v1/config`, or in a manager `update_config` push (a manager replaying the config it cached before the upgrade, say) — switches it to `primary_preference` (dropping its `reorder_window` and `path_differential_ms`) with a Warning instead of refusing the config, or to start, since it never merged — an unsequenced primary reached the output beside the merged backup, every packet twice, and an unsequenced backup never took over. The load and the reload write the repaired config back to `config.json` at once, so the file says what runs from the moment the Warning is raised. Should such a leg reach a running seq-aware merger regardless, the merger falls back to primary preference for the rest of its life — forwarding the primary and failing over to the backup after `stall_ms` without it — with a Warning event, and the flow's health carries a Warning `hitless_seq_aware_leg_unsequenced` (the slot in `assembly_health.unsequenced_hitless_slots`) for as long as it runs. Every TS packet of a datagram carries that datagram's sequence number — a video PID has seven to a 1316-byte datagram — so the merger tells them apart by their order among the datagram's packets of the PID and merges packet by packet: each is forwarded once, in order within its datagram. A packet is forwarded from whichever leg brings it first once its datagram's earlier packets have gone. Without `path_differential_ms` a packet past a gap in its datagram's packets is dropped, and the rest of that datagram comes only from a leg that brings the missing packet — so a datagram neither leg has from its start is lost from the gap on; with `path_differential_ms` such packets are held, and released past the gap once their hold expires. It fills a datagram one leg lost from the other while the gap is within `reorder_window` sequence numbers of the newest datagram — a multiple of 64 in 64–4096, default 1024 (≈ 0.4 s at 2400 datagrams/s). `path_differential_ms` (5–2000) holds each packet that long and releases in sequence order at constant latency, so a slower leg has that long to deliver; the gap must still be inside `reorder_window`. A sparse PID — SCTE-35, a packet every few seconds — carries consecutive cues on datagrams any distance apart in sequence number, and a step that lands, modulo 65 536, between half the sequence space and `reorder_window` short of a whole lap reads as too far behind the window — about half the steps. Such a cue also steps back that far from its leg's previous cue, which a leg that only lags the other never does, and the merger takes it as the stream having moved, and forwards it, once it has accepted nothing for its stale time, or when the other leg's copy breaks that leg's sequence at the same number with none of the first copy's leg's packets accepted between. The stale time is a second past how far one leg lags the other by configuration — the difference between the legs' receive holds: an `rtp` leg's de-jitter setpoint when de-jitter runs on it (its `ingress_dejitter_ms`, or the node's `tuning.ingress_dejitter_ms`, which switches it on), else its `ingress_delay_ms`, plus its own `redundancy.path_differential_ms`; a `rist` leg's `buffer_ms`, 1000 when unset — plus the slot's `path_differential_ms` when that is set, which budgets what the legs' networks add on top; a second for two unbuffered legs held alike. So with both legs up a cue goes out at its second copy, provided both legs brought the cue before it and no other cue reaches the merger between its two copies; with one leg up, a cue in that band less than the stale time after the last one forwarded is dropped. The same rules re-anchor after an outage both legs lost or a source restart. A leg that only lags never moves the merger while it lags by less than the stale time: when the other leg fails it takes over from where it is, with a gap and nothing played twice. That covers every lag the legs' configuration sets — a leg whose input an input-host flow owns included, its hold read from the node config like one on the slot's own flow — not one the edge cannot see: networks differing by more than the second the stale time leaves (by more than the slot's `path_differential_ms` and that second, when it is set). Each leg's hold is the one its input last started with, whichever flow owns it, and a running merger follows it: an edit to a hosted leg's input reaches the slot's merger as soon as the host flow applies it, and a node `tuning.ingress_dejitter_ms` pushed after an RTP leg started counts from that input's next start, as the input does. (Until 2026-10-31 the holds were read from the config when the slot's flow started or swapped its plan: a hosted leg's edit waited for the next of those, and a plan swap after a tuning push could restart the slot's merger on air.) With one leg up, a moved stream — a source restart, or an outage both legs lost long enough to read as one — is followed only once nothing has been accepted for the stale time, so the lag lengthens that blackout: 6 s with a RIST backup at `buffer_ms` 5000 down, about 31 s at 30000, as against the second with no lag. That is inherent: a lagging leg that has gone silent at the merger may still have old-stream packets in its input's buffer, and the merger sees only what that buffer releases, not whether the input is still receiving. (An SRT 2022-7 input knows when a leg's socket is gone and drops to a second then; a PID-bus leg has no such state.) A leg lagging past the stale time that way can step the output back when the other leg fails — its first packet, or its first after an outage of its own of half the sequence space, taken for a moved stream once the other leg has been silent for the stale time — and, after a source restart, play the old stream's last packets a second time. The hold keeps at most 84 000 TS packets of the PID (≈ 126 Mbit) and drops what arrives past that, so the PID's rate times the hold must stay below it — under about 63 Mbps at the 2000 ms maximum. Without `path_differential_ms` a filled datagram is forwarded when it arrives, after any later ones the other leg already delivered. `reorder_window` is refused on a primary-preference slot, whose merger merges on no sequence number and has no window (an edge taking a whole config that carries one — the same four routes — drops it with a warning instead of refusing it, written back like the seq-aware repair). Each leg must be a `pid` source — the routes that write an assembly refuse an `essence` leg (`pid_bus_hitless_leg_not_pid`, see [Refused when written](#refused-when-written-not-at-load)), and one a `config.json` already holds fails its flow's start — and a Hitless nested inside another Hitless is rejected.
- **`"switch"`** — operator-driven N-input switch (1..=64 legs): `{ "type": "switch", "legs": [ { "type": "pid"|"essence", "input_id": "...", ... } ], "initial_input_id": "..." }`. All legs (one an input) subscribe concurrently (warm) so cutover is instant; the assembler forwards bytes only from the leg whose `input_id` matches the flow's currently-active input. **One leg an input:** a Take names an input, not a leg, so the routes that write an assembly refuse a slot with two legs on one input (`pid_bus_switch_legs_share_input`); to carry two PIDs of one input, use two slots. Such a slot held from before still starts, and only its first leg on that input, in the order of `legs`, ever goes out, with a Warning of that code (up to 0.119.0 every leg on the input went out onto the one `out_pid` at once). **One codec a slot:** a Take is refused, nothing switched, where a slot it would move has a leg whose input's PMT gives it another codec than the slot's PMT names (`pid_bus_take_stream_type_mismatch`; HTTP 409 on `POST /api/v1/flows/{flow_id}/activate-input`). The `stream_type` bytes are compared as they are, so MPEG-1 and MPEG-2 audio (`0x03` / `0x04`), H.264 and HEVC, or AAC ADTS and LATM (`0x0F` / `0x11`) count as two codecs; a DVB private ES (`0x06`) is judged by its descriptors, DVB AC-3, E-AC-3 and AAC counting as `0x81`, `0x87` and `0x11`. A leg whose input's PMT has not been read yet is not judged. Up to 0.119.0 such a Take went ahead and fed the other codec under the slot's `stream_type`. A Take waits at most 3 s for the assembler's answer, and with none is refused, nothing switched (`pid_bus_assembler_unresponsive`); the `active` flags are saved only for a Take the running flow made. The Switcher's `ActivateInput` (PGM/PVW/Take) flips every Switch slot whose leg list contains the named input — slots without that input as a leg are silent. **Output PIDs stay unified across switches** (the slot's fixed `out_pid`); PMT version bumps mod 32 and DI=1 fires on the next PCR for that `out_pid` so receivers stay locked without re-tuning. CC remains monotonic on `out_pid` because only the active leg writes packets through the rewriter. Legs are flat (`{ "type": "pid", ... }` or `{ "type": "essence", ... }`); Switch nested inside Hitless and Switch nested inside another Switch are both type-system rejected. The active leg survives flow restart via `flow.active_input_id`; if the saved active input is no longer in the leg list, the slot silently falls back to `initial_input_id`. **Clocks:** the legs may be on different master clocks (two encoders, say), because only one of them plays, as long as the whole program follows every Take: give all its slots legs on the same inputs and one `initial_input_id`. A program a Take would split — a Switch slot beside a slot that stays where it is: pinned, Hitless, or without that leg — is refused (`pid_bus_master_clock_mismatch`). A Take between two clocks is always a `pmt_bump` cut (a `pes_aligned` one raises `pes_splice_degraded`, reason `independent_clocks`) and holds the program for the new input's first PCR on the leg of the slot that carries the program's — on that leg's PID, or on the PID the input's PMT names as its PCR PID where that is another, which goes out on the slot's `out_pid` (`pid_bus_take_no_pcr`; up to 0.118.0 each of that slot's legs had to be the PID its input sends its PCR on). Where the input's PMT names no PCR PID for the leg, nothing is held: the program goes out without a PCR (`pid_bus_program_no_pcr`), where up to 0.119.0 it stayed off air until the next Take or swap. While a `pes_aligned` splice waits for its commit, the program stays on the old leg's clock: where the slot carries the program's PCR, the PCRs of the old leg's packets the splice no longer sends go out alone, as adaptation-field-only packets, and the new leg's first PCR at the commit carries `discontinuity_indicator` (up to 0.119.0, where the old leg carried the PCR in its own packets rather than on a PID of its own, the `PCR_PID` carried none for as long as the splice waited, up to its `splice_budget_ms`). An edge that accepts legs on different clocks advertises the capability `pid_bus_switch_clocks` (after 0.117.0).

Example Switch slot — three-camera multicam bus on a single video PID:

```json
{
  "out_pid": 256,
  "stream_type": 27,
  "source": {
    "type": "switch",
    "legs": [
      { "type": "essence", "input_id": "cam-a", "kind": "video" },
      { "type": "essence", "input_id": "cam-b", "kind": "video" },
      { "type": "essence", "input_id": "cam-c", "kind": "video" }
    ],
    "initial_input_id": "cam-a"
  }
}
```

To drive it: build a Switcher preset for each camera (single `activate_input` action targeting this flow + that camera's input id) and Take. The Switcher integration is unchanged — preset shape `(node_id, flow_id, input_id)` is reused verbatim; only the edge-side semantics widen to flip Switch slot active legs in addition to the legacy passthrough behaviour.

### PCR rules

- **SPTS** — needs exactly one PCR reference. Either set `FlowAssembly.pcr_source` at the top of the assembly, or set `pcr_source` on the one program. If both are set, the program-level wins. The referenced `(input_id, pid)` must resolve to a concrete slot (or an Essence slot's input) in the program, otherwise flow bring-up emits `pid_bus_pcr_source_unresolved` and the flow fails to start. A source whose PCR rides a PID of its own needs no slot for that PID: name the slot that is to carry the program's PCR (the video, usually), and the PCR on the PID the input's PMT names goes out on that slot's `out_pid` (see "A PCR on a PID of its own goes out with the program" below).
- **MPTS** — every program needs an effective PCR — its own `pcr_source`, or the flow-level fallback. Validation emits an error at config-save time if any program has neither. Per-program PCR enforces the H.222.0 rule that a program's `PCR_PID` must be one of its own ES PIDs.
- The chosen PCR rides onto the assembled TS in that slot's packets; the synthesised PMT's `PCR_PID` field points at the slot's `out_pid`.

### Input requirements — what can feed the bus

Every input referenced by any slot must either already produce MPEG-TS on the broadcast channel, or be configured so the runtime can wrap it into TS before publishing to the bus.

**Inputs that produce TS natively (always eligible):**
SRT, UDP, RTP (with `is_raw_ts: true`), RIST, RTMP (after the built-in FLV→TS muxer), RTSP, WebRTC WHIP/WHEP, ST 2110-20, ST 2110-23, Bonded, TestPattern.

**PCM / AES3 inputs that become TS when `audio_encode` is set on the input:**
- ST 2110-30 (L16/L24 PCM) — set `audio_encode.codec` to `aac_lc` / `he_aac_v1` / `he_aac_v2` or `s302m`.
- `rtp_audio` — same codecs as ST 2110-30.
- ST 2110-31 (AES3 transparent) — **only** `s302m` is valid (validator enforces; the 337M sub-frames ride through the 302M wrap bit-for-bit).

Without `audio_encode` set, an assembly referencing one of these inputs fails bring-up with `pid_bus_spts_input_needs_audio_encode`.

**Inputs that have no current path to TS:**
- ST 2110-40 (ancillary data) — wrapping ANC into TS is deferred; referencing one emits `pid_bus_spts_non_ts_input`.

**Codec support on the decoded-ES cache** (what `audio_encode.codec` actually does at runtime): `aac_lc`, `he_aac_v1`, `he_aac_v2`, `s302m`. `mp2` and `ac3` parse and validate successfully but fail loudly at flow bring-up with `pid_bus_audio_encode_codec_not_supported_on_input` until the matching TsMuxer wrappers land.

### Validation rules (config-save + WS command time)

All rejected at `AppConfig::validate()` → `validate_flow_assembly()` with a clear `context:` error. None of these conditions can slip past to runtime:

- **Passthrough** must have empty `programs` and no `pcr_source`.
- **SPTS** must have exactly one program.
- **MPTS** must have at least one program, all with unique `program_number` and unique `pmt_pid`.
- Every referenced `input_id` must be in `flow.input_ids`.
- `program_number` must be `> 0` (0 is reserved for the NIT).
- `pmt_pid` and `out_pid` must be in `0x0010..=0x1FFE` (reserved PIDs and the NULL PID are refused).
- Every `out_pid` must be unique in the transport stream, across its programs, and must not equal any program's `pmt_pid`.
- `service_name` ≤ 128 chars; slot `label` ≤ 256 chars.
- SPTS: flow-level `pcr_source` or the one program's `pcr_source` must be set.
- MPTS: every program's effective `pcr_source` (own or flow-level fallback) must be set.
- When `pcr_source` resolves concretely, it must hit one of that program's slots (Pid match) or one of its Essence-slot inputs.
- **Hitless** nested inside a Hitless is rejected.
- **Switch** slot rules:
  - `legs` length 1..=64 (`pid_bus_switch_empty_legs` / `pid_bus_switch_too_many_legs`).
  - Every leg's `input_id` must be in `flow.input_ids`.
  - No two legs may share the same identity — `(input_id, source_pid)` for `pid` legs, `(input_id, kind)` for `essence` legs (`pid_bus_switch_duplicate_leg`).
  - `initial_input_id` must equal exactly one leg's `input_id` (`pid_bus_switch_initial_leg_unknown`).
  - When every leg is `essence`-typed, all `kind` values must agree (`pid_bus_switch_legs_kind_mismatch`).
  - Switch nested inside Hitless is rejected (`pid_bus_switch_nested_in_hitless`); Switch nested inside Switch is type-system impossible.
- Non-TS inputs without `audio_encode` (or with a non-runtime `audio_encode.codec`) are rejected at flow bring-up with a specific `pid_bus_*` error code (see Event reference).

### Size limits — 42 programs, 33 streams a program

The assembler sends the PAT and each PMT in one TS packet, so a section must fit the 180 bytes that leaves (188 less the 4-byte header, the pointer field and the 3 bytes ahead of `section_length`):

- **42 programs** in an assembly (`kind = "mpts"`): the PAT holds 4 bytes a program.
- **33 streams** in a program: its PMT holds 5 bytes a stream. A descriptor a stream carries through from its source is kept only while the PMT still fits; the assembler writes none of its own.

An assembly past either is refused `pid_bus_psi_too_large`, naming the program count or the program and its stream count, by every route that writes one — before anything is saved, acked or started: `POST /api/v1/flows`, `PUT /api/v1/flows/{flow_id}/assembly`, and the manager's `create_flow` and `update_flow_assembly` (on `command_ack.error_code`). `PUT /api/v1/flows/{flow_id}`, `PUT /api/v1/config` and the manager's `update_flow` and `update_config` refuse one the edit adds or changes; a flow it holds unchanged is taken, as at load, so such a flow can still be renamed or disabled without being fixed first. A `config.json` that already holds such a flow still loads and the node starts: that flow alone is refused at its start, with a Critical `pid_bus_psi_too_large` event, and every other flow starts. Such a flow never sent a picture: up to 0.118.0 the assembler's thread panicked writing past the packet, and the flow showed as running with nothing on its outputs.

### Refused when written, not at load

Three more shapes are refused by the same routes in the same way as `pid_bus_psi_too_large` above, judged after it program by program — each slot in turn (a Hitless slot with an `essence` leg, a Switch slot with two legs on one input), then that program's `pcr_source` — the first found answering. The message names the program and slot and ends with the code in brackets.

- **A Hitless slot with an `essence` leg** (`pid_bus_hitless_leg_not_pid`): the merger reads a PID. Held in `config.json`, its flow is refused at its start with a Critical of that code.
- **A Switch slot with two or more legs on one input** (`pid_bus_switch_legs_share_input`): a Take names an input, not a leg, so it could not say which of them to carry. A slot the flow already holds with the same legs, on the same program and `out_pid`, is not judged, so a flow holding one can still be edited and swapped. Held in `config.json`, its flow starts, and only the first of those legs goes out, with a Warning of that code.
- **A program whose `pcr_source`** (its own, else the assembly's) **names an input that no slot of the program reads but a Hitless leg** (`pid_bus_pcr_source_unresolved`): a Hitless slot carries its merger's output, so the PCR source resolves to no slot. Held in `config.json`, its flow is refused at its start.

Up to 0.119.0 every route took all three.

### Runtime behaviour

- The assembler subscribes to the per-ES bus (`(input_id, source_pid) → EsPacket`), rewrites each 188-byte TS packet's PID to the configured `out_pid`, stamps a per-out-PID monotonic continuity counter, bundles 7 TS packets into MTU-safe 1316-byte RTP packets, and publishes them onto the flow's existing broadcast channel — exactly where a passthrough forwarder would.
- PAT and PMT are **synthesised** on a 100 ms cadence. When the PAT set changes, `PAT.version_number` bumps mod 32. When a program's slot composition, `pcr_source`, `program_number` or `pmt_pid` changes, that program's `PMT.version_number` bumps mod 32 — both counters advance monotonically across swaps to avoid the phantom-version collision bug `TsContinuityFixer` already handles for passthrough switching. A PMT that changes takes the version after the last one sent for its program number and the last one sent on its PID, so one that moves, or a program that goes and comes back, neither steps back nor repeats.
- PCR rides onto the TS in the referenced slot's source packets. An output that has had one program since the flow started has it regenerated, together with the PES timestamps. One of several programs, and one that has had several since the flow started, has it as the source sent it.
- A 10 ms safety-net flush keeps partially-filled bundles shipping during sparse periods (audio-only idle, keyframe gaps, etc.) so downstream sockets never see multi-second silence.
- Backpressure: slot fan-ins are `broadcast::Receiver<EsPacket>`. Slow consumers get `RecvError::Lagged(n)` and drop — the demuxer side never blocks.
- **Slots on another flow's input** — an input-host flow (`output_ids: []`) owning an input that assembled flows read — go silent while that flow is stopped (`pid_bus_slot_stalled`) and come back when it starts again, with no plan swap: the assembled flow takes the input's demuxer and its PMT as the input comes up. At boot, and on `PUT /api/v1/config`, `POST /api/v1/config/reload` and the manager's `update_config`, the enabled flows they start go in `config.json` order (`update_config` starts only those it adds or enables, or restarts for a change, having first stopped those it disables, and starts one whose assembly reads an input the push moves to another flow once that flow has taken it on, see [Flow Configuration](#flow-configuration)), save that a flow owning an input another enabled flow's assembly reads starts ahead of that flow (where flows read each other's inputs in a cycle, one of them first). So an assembled flow finds the input running at its start: an `essence` slot on it is resolved against its PMT (waiting up to 3 s for one), and a `pcr_source` on it is sampled from the start. Up to 0.119.0 flows started in file order (`update_config` in no set order), a flow started ahead of its host held nothing of the input until its next plan swap or restart, and a passthrough host's restart left the slots silent the same way.

### Runtime swaps (`UpdateFlowAssembly`)

The assembly plan is **hot-swappable**. A manager `UpdateFlowAssembly` WS command, or a direct `PUT /api/v1/flows/{flow_id}/assembly` REST call on the edge, replaces the running plan without tearing the flow down:

- What the swap does not edit plays on as it was, wherever the new plan has it: a slot is known by its `out_pid`, a program by its slots or its `program_number`. A program that only changes its place in the plan, or has programs dropped or added around it, keeps its PMT version, its Switch slots stay on the leg a Take put them on, a PES-aligned splice pending in one of them goes on, its Hitless slots keep their merger on the leg it forwards, and one held for a PCR stays held. One that is only renumbered keeps all of that but the PMT version, which bumps. Up to 0.117.0 legs, splices, mergers and PMT versions were kept by the program's place in the plan, so a swap that moved a program put its Switch slots back on their initial leg and stepped its PMT version back.
- A slot that keeps its source keeps its bus fan-in task, whatever else of it changes: no packet gap, unless it is new to a program that waits for a PCR (below), from another program or on another `out_pid`. A source no slot read before gets a fan-in of its own. The fan-in of a source no slot reads any more is cancelled: the packets it had queued go out ahead of the swap's PSI, on the plan they were for, and nothing of it after.
- A Switch slot keeps the leg it is on as long as it has it, and a splice pending in it goes on as long as it has both the splice's legs. Any other splice ends: the slot lands on the leg it was going to if only that is left. A Switch slot that is new to its program starts where the program's other Switch slots are, if it has that leg, and otherwise on its initial one. One from another program is new to it too, unless the program has no Switch slot of its own from before the swap: there the Switch slots from one other program keep the legs they are on.
- Per-program `PMT.version_number` bumps for any program whose composition, PCR source, number or PMT PID changed.
- `PAT.version_number` bumps when the list of programs changed (one added, removed, renumbered, moved to another place or another PMT PID).
- The next PCR of a slot that plays another source, and of one the program's PCR moves to, carries `discontinuity_indicator`. The others' do not, with one exception. The edge regenerates the clock of an output of one program; the first swap that gives it a second one ends that until the flow restarts: each program goes out on its source's clock. The next PCR of the program that was there steps to that clock and carries the flag, and what it sends ahead of that PCR is on that clock already.
- PSI is re-emitted immediately on swap so receivers see the new PMT before any packet lands on a new `out_pid` — prevents ffprobe from briefly seeing TS bytes on an unknown PID.
- **A program whose PCR the swap takes to another input waits for that input's first PCR**, on the slot that carries the program's: nothing the swap takes to another clock, or adds to the program, goes out until then, normally for less than one PCR interval (40 ms or less). A PES ahead of it would be stamped on the clock of the input before. A slot of the program that stays on its input, or goes to one known to share its clock, plays on without a gap (an audio slot while only the video moves), except one that was held already: a Take between two clocks holds the whole program. A Hitless slot stays with both legs on the inputs they were on, whatever else it is set to. Otherwise it plays the leg on air, and its primary once the swap gives it another leg, and is judged by those two inputs: another backup under a primary on air does not make it wait. Unless the program still waits for a PCR, from a Take or from an earlier swap (a wait that held nothing back lasts until a PCR comes), there is no wait between inputs known to share a clock (two of the flow's own on one PTP domain, or both on the host's clock), to another PID of the same input (an input counts as one clock, so a swap between two programs of one MPTS input does not wait), or when the slot that carries the PCR keeps its input and only others move. The clock of another flow's input is not known: every swap that takes the PCR to or from one waits, a Node Bus Swap between two of them included. A Hitless slot cannot carry a program's PCR, so moving a slot to or from one is never the reason for a wait.
- **A PCR on a PID of its own goes out with the program.** Many encoders and most broadcast muxes send the PCR on a PID no slot reads. Where the PMT of the input that lists the slot's PID names another PID as its PCR PID, the edge reads that PID as well and sends each PCR there, with its `discontinuity_indicator` and nothing else of the packet, as an adaptation-field-only packet on the `out_pid` of the slot that carries the program's PCR — the program's `PCR_PID`, which stays what it was, so the PAT and PMT do not change and the 42-program / 33-stream limits are untouched. It does so for each leg of that slot and sends the PCR of the leg on air, so a Take carries the new leg's clock with it, and a swap waits for it as it would on the slot's own PID. Where the slot's own PID carries the PCR as well, that goes out as it always did, and the PID the PMT names only once the slot's own have stopped for 200 ms — not both, save that the first PCR after a swap onto such an input may be the PMT's PID's, the slot's own taking over from their first. One such source does not go out right, nor did it up to 0.118.0: one on an input that an input-host flow owns and regenerates the clock of (its default, without `passthrough_clock: true`). That flow's clock rewriter regenerates the PCR only on the PID the PMT names and moves the timestamps of every PES onto its master clock, the slot's included, so the PCRs on the slot's PID reach the assembled flow still on the source's clock, and, being the slot's own, they are the ones that go out, under timestamps on another clock, which receivers cannot present (and where they pause for 200 ms, the program's PCR moves to the PMT's PID's, on the other clock, and back). Set `passthrough_clock: true` on that input (the host flow's own outputs then carry the source's clock as it came): its PCRs and its timestamps then reach the bus on one clock. An input the assembled flow owns itself is not affected: an assembled flow passes its inputs' clock to the bus as it came and regenerates it on its output. It follows the input's PMT as the edge reads it: a PMT first read after the flow's start or the swap, or one that moves the PCR, is followed within 100 ms — while the input runs on: an input that restarts (its flow restarting, another flow's input included, or an edit that restarts it) is read afresh, and the assembled flow is handed the new reading as the input comes back: another flow's input when that flow starts it again, one of its own when the edit puts it back, and an input added to the running flow when it joins. Up to 0.119.0 the flow went on from the PMT it read before until its next plan swap or restart, and did not read a joined input's at all until then. Up to 0.118.0 such a program went out with no PCR at all, and a swap to such an input did not wait (edge#233); a slot on the PCR PID, of `stream_type` 6, named as the program's `pcr_source`, was the way round it, and still works. An edge that carries it advertises the capability `pid_bus_pcr_feed` (after 0.118.0).
- **There is no wait for a PCR that is not to come.** Where the PMTs of the input that list the slot's PID name no PCR PID (0x1FFF), the program goes out without a PCR and does not wait, with a Warning `pid_bus_swap_no_pcr` at once. Any swap that takes the PCR to such a PID raises it, one to another slot on the same input included. The edge reads a PMT again when its version changes, so a source that moves its PCR under the same version is judged by the PMT before. Where the edge has not read the PMT, or the PCR does not come where the PMT puts it, the wait has an end: what waits goes out without a PCR 2 s after the first packet that was held, with the same Warning. A Take to such a leg holds nothing either, and ends a wait for the leg before: the program goes out without a PCR, which `pid_bus_program_no_pcr` reports 1–2 s in (`pcr_pid: null`); so does a `pes_aligned` splice's commit or fall-back cut to it. A wait for an input whose PMT is read only later (another flow's input that was not running), or changes, to name no PCR PID ends then, a swap's with `pid_bus_swap_no_pcr`. Where the PMT names a PCR PID, the wait after a Take has no end (`pid_bus_take_no_pcr`), and a swap that leaves the program where the Take put it does not give it one.
- **A program whose ES goes out with no PCR on its `PCR_PID` for 1 s** (judged across two 1 s scans, so a source coming back is not reported in the moment between its first ES and its first PCR) is reported, once an episode, with a Warning `pid_bus_program_no_pcr` naming where its input has the PCR by its PMT, cleared by Info `pid_bus_program_pcr_restored` at the next PCR there — not while a swap or a Take holds the program for its new leg's PCR, which have events of their own. The assembled output's clock rewriter reports its own fallback to the source clock (`clock_rewrite_no_pcr`) against the flow.
- Persists to `config.json` only once the swap has gone through (see the next point), and only while the flow still runs on the runtime the swap swapped: a swap overtaken by an `UpdateFlow` / `UpdateConfig` that restarted the flow onto another plan, or by a stop, is refused `pid_bus_assembly_swap_superseded` (HTTP 409) and saves nothing, so `config.json` keeps the plan that runs. A no-op swap (new assembly deserialises byte-equal to current) is a silent short-circuit.
- Waits at most 3 s on the flow's assembler — for room in its command queue, then for its word that the new plan is on air. Past that the swap fails with a Warning `pid_bus_assembler_unresponsive`. With no room in the queue nothing changed and nothing is saved, and the command fails with that code. A stalled assembler that already took the plan puts it on air when it resumes, and nothing withdraws it, so the plan is saved as the flow's all the same and the command fails with `pid_bus_assembly_unconfirmed` instead: to undo it, send the previous plan.
- Transitions across the passthrough boundary (passthrough ↔ spts/mpts) are **not hot-swappable** — those require a full `UpdateFlow` round-trip because the plumbing on the flow changes (bus + assembler spawn vs. direct broadcast).

### Interaction with output-level PID remap (`pid_map`)

Assembly owns the PID layout of the TS it produces (`out_pid` per slot, `pmt_pid` per program, whatever the PCR slot got assigned). An output's `pid_map` (see [TS output PID remapping](#ts-output-pid-remapping-pid_map)) applies **after** the assembly on the way out, so you can publish one assembled PID layout and then re-label it per output if an external downstream has hard-coded PID expectations. Not recommended as the default path — pick `out_pid` values that already match downstream expectations in the assembly.

### Monitoring

Once running, an assembled flow exposes:

- **Flow-card badge** — `SPTS ASSEMBLED` / `MPTS ASSEMBLED` (cyan) in the manager UI.
- **Assembled Output section** on the flow card — one sub-table per program listing each slot's `out_pid`, `stream_type`, resolved `kind`, source label (or Hitless(A/B)), live bitrate, packets, CC errors, PCR discontinuity counters from `FlowStats.per_es[]`.
- **Per-output PCR trust** — `p50 / p99` columns on the Outputs table, fed by `OutputStats.pcr_trust`.
- **Flow-rollup PCR trust** — `FlowStats.pcr_trust_flow` (Samples, p50 / p95 / p99 / Max / Window p95) rendered at the bottom of the flow card.
- **Events** — most `pid_bus_*` codes ride as events; the [Event reference](events-and-alarms.md#pid-bus--flow-assembly-flow) names the few that are only on a `command_ack` or in the message of a `validation_error`. Their severity is mixed: Critical for a bring-up or hot-swap refusal, Warning for runtime slot health and a stalled assembler, Info for `pid_bus_slot_recovered`. They carry structured `details` (`error_code`, `input_id`, `input_type`, `program_number`, ...) so the manager UI can highlight the offending form field on Create/Update modals without parsing the error string.

---

## MPTS → SPTS filtering

All outputs — and the thumbnail generator — accept an optional `program_number` selector for down-selecting an MPTS (Multi-Program Transport Stream) input to a single program. Whether the filter rewrites TS bytes or just picks which elementary streams to extract depends on the output type.

### Behaviour matrix

| Output | `program_number = null` (default) | `program_number = N` |
|--------|-----------------------------------|----------------------|
| **UDP / RTP / SRT / HLS** (TS-native) | full MPTS passthrough (current behaviour) | PAT rewritten to a single-program form; only program N's PMT, ES, and PCR PIDs survive. FEC (2022-1) and hitless redundancy (2022-7) operate on the filtered bytes. |
| **RTMP / WebRTC** (re-muxing) | lock onto the lowest `program_number` in the PAT (deterministic — replaces the old "first PMT seen" race) | extract elementary streams from program N's PMT only |
| **Thumbnail generator** (`thumbnail_program_number` on `FlowConfig`) | ffmpeg picks the first program it finds | TS is pre-filtered so ffmpeg only sees program N |

### Rules

- **`program_number` is per-output.** One flow can run three outputs in parallel — one forwarding full MPTS to an archive, one filtered to program 1, and another to program 2 — all sharing the same broadcast channel.
- **`program_number = 0` is rejected** at config load and on manager commands. Program number 0 is reserved for the NIT in the MPEG-TS specification and never identifies a real program.
- **Disappearing programs** (selected program not in the PAT, or a PAT version bump removes it): the output emits nothing until the program reappears. The filter automatically recovers on the next PAT that re-advertises the target.
- **A PMT of any length is read.** A PMT can take two or more TS packets: a dozen streams with language, AC-3, teletext or subtitle descriptors are enough. The filter collects it whole before it decides which PIDs pass. Through v0.119.0 it read the first packet only, so an audio, subtitle or SCTE-35 stream listed past it was dropped, with no alarm, while the forwarded PMT still named it.
- **SPTS inputs** are unaffected — there's only one program, so `program_number = 1` (or whatever it is) filters to the same stream that was already there.

### Example — 2-program MPTS fanning out to three destinations

```json
{
  "inputs": [
    {
      "id": "mpts-in", "name": "MPTS Source",
      "type": "udp", "bind_addr": "0.0.0.0:5020"
    }
  ],
  "outputs": [
    {
      "type": "udp", "id": "archive", "name": "Archive full MPTS",
      "dest_addr": "10.0.0.5:6000"
    },
    {
      "type": "udp", "id": "prog1-viewer", "name": "Program 1 → ffplay",
      "dest_addr": "127.0.0.1:6001",
      "program_number": 1
    },
    {
      "type": "rtmp", "id": "prog2-rtmp", "name": "Program 2 → CDN",
      "dest_url": "rtmp://live.example.com/app",
      "stream_key": "my-key",
      "program_number": 2
    }
  ],
  "flows": [
    {
      "id": "mpts-flow", "name": "Dual-program feed",
      "thumbnail_program_number": 1,
      "input_ids": ["mpts-in"],
      "output_ids": ["archive", "prog1-viewer", "prog2-rtmp"]
    }
  ]
}
```

The archive receives the full MPTS. The `prog1-viewer` UDP output sends only program 1 as a rewritten SPTS (PAT lists one entry, program 1's PMT + ES PIDs). The RTMP output publishes program 2's elementary streams. The manager UI thumbnail shows a frame from program 1.

---

## TS output PID remapping (`pid_map`)

Every TS-carrying output (`udp`, `rtp`, `srt`, `rist`, `hls`, `bonded`) accepts an optional `pid_map` that rewrites PIDs on the way out. Each entry is `source → target`; the PAT / PMT CRCs are recomputed so downstream decoders see a consistent stream. Use when a downstream system has hard-coded PID expectations that don't match the upstream layout (or the assembly's `out_pid` values).

```json
{
  "id": "srt-to-legacy",
  "type": "srt",
  "mode": "caller",
  "remote_addr": "203.0.113.10:9000",
  "pid_map": { "256": 2064, "257": 2068, "4096": 1001 }
}
```

### Rules (validated at config load and on WS command)

- Maximum 256 entries.
- Source and target PIDs must be in `0x0010..=0x1FFE` (reserved PIDs 0x0000–0x000F, PAT/CAT, and the NULL PID 0x1FFF are refused).
- A source PID cannot map to itself (no-ops are rejected to keep intent explicit).
- Source PIDs must be unique; target PIDs must be unique — so two different sources can never collide on the wire.
- Applies to the whole TS stream on that output, including PSI PIDs. If you remap a PMT PID, set the `pmt_pid` on the corresponding assembly program to the *source* value — the `pid_map` rewrites it on egress.
- Works equally on passthrough flows (rewrites upstream PIDs) and assembled flows (rewrites the assembly's `out_pid` values). For assembled flows, prefer picking the right `out_pid` in the assembly — `pid_map` is an escape hatch for downstream constraints you can't change.

## Per-program PID pinning (`pid_overrides`)

Where `pid_map` is a mechanical source→target rewrite of the whole TS,
`pid_overrides` is **role-keyed**: it says which PID the *video*, the *audio*,
the *PMT* and the *PCR* of a given program should land on. That is what lets a
downstream decoder stay locked while the switcher cuts between inputs whose
upstream layouts differ. Every input type carries the field except `bonded`,
`mosaic` and the ANC-only `st2110_40` / `mxl_anc`; on the output side validation
reads it on `rtp`, `udp`, `srt`, `rist`, `rtmp`, `webrtc` and `rtp_audio` only —
`hls`, `bonded`, `display`, `sdi`, ST 2110 and MXL outputs have no such field,
and the one a `cmaf` output does carry is parsed and then ignored.

**The JSON key is the `program_number` as a decimal string**, not a bare
integer — `"1"`, `"2"`. A key that does not parse as a `u16` is rejected with
`pid_overrides key must be a u16 program_number (0-65535)`.

```json
"pid_overrides": {
  "1": {
    "pmt_pid": 4096,
    "video_pid": 256,
    "audio_pid": 257,
    "pcr_pid": 256
  },
  "2": {
    "pmt_pid": 4112,
    "video_pid": 512,
    "audio_pids": { "600": 513, "601": 514 }
  }
}
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `pmt_pid` | integer | unchanged | PID the program's PMT is emitted on. |
| `video_pid` | integer | unchanged | PID the program's video PES is emitted on. |
| `audio_pid` | integer | unchanged | PID the program's audio PES is emitted on. Singular — used by the synthetic-TS path (test pattern, media player, replay, slate, PCM encode), which only ever emits one audio ES. On a TS-passthrough multi-audio program it still remaps the **first** audio PID. |
| `audio_pids` | object | unchanged | Source-PID → target-PID map for multi-language / multi-track programs, keyed by the **source** audio PID. Honoured by the passthrough rewriter and ignored by the synthetic-TS path. An entry here **wins over `audio_pid`** for the same source PID. Entries naming a PID absent from the live PMT are inert. |
| `pcr_pid` | integer | rides video (or audio if no video) | PID the PMT declares as the PCR carrier. |

**Rules (validated at config load and on WS command):**

- Every PID — including both sides of an `audio_pids` entry — must be in `0x0010..=0x1FFE`. `0x0000`–`0x000F` and the NULL PID `0x1FFF` are refused.
- Program `0` is refused: it is the NIT, not a program.
- `pmt_pid` may not collide with `video_pid` or `audio_pid`, and `video_pid` may not collide with `audio_pid`.
- `pcr_pid` may alias the video or an audio PID — that is the normal pattern — but **not** the PMT PID, and it must name a PID the muxer actually emits PCR on. PCR is written into a video (or audio-only) PES adaptation field; it is never synthesised onto a standalone PID, so a `pcr_pid` naming neither would advertise a PCR PID carrying no PCR (a TR 101 290 PCR_error, and a stream no receiver can clock).
- On a synthetic-TS **input** — one that always emits a single SPTS program 1 (`rtmp`, `rtsp`, `webrtc`, `whep`, `test_pattern`, `sdi`, ST 2110-20/-23, `mxl_video`, plus a PCM input once `audio_encode` turns it into a TS carrier) — the map may hold **at most one** entry, keyed `"1"`; any other key is refused with a pointer to Flow Assembly for multi-program output. The **output** side is not narrowed the same way: `validate_output` always passes the multi-program rule, so an `rtmp` or `webrtc` output that can only ever emit program 1 still accepts a map keyed `"2"` — which then matches nothing.

An `audio_pids` entry whose source PID stops appearing in the PMT raises the
manager's `pid_overrides_stale_audio_pid` alarm rather than failing the flow.

---

## SMPTE 2022-1 FEC Configuration

Forward Error Correction parameters used by `fec_decode` (on RTP inputs) and `fec_encode` (on RTP outputs).

```json
{
  "columns": 8,
  "rows": 8
}
```

| Field | Type | Required | Range | Description |
|-------|------|----------|-------|-------------|
| `columns` | integer | Yes | 1-20 | L parameter: number of columns in the FEC matrix. |
| `rows` | integer | Yes | 4-20 | D parameter: number of rows in the FEC matrix. |

The FEC matrix protects `columns x rows` media packets with up to `columns + rows` parity packets: one per column (the XOR of its D packets) and one per row (the XOR of its L packets). A single lost packet is rebuilt from the parity of its column or its row, and a rebuilt packet can complete another column or row in turn. Larger matrices cost less bandwidth but take longer to repair a loss.

Common configurations:
- `5 x 5` -- 40 % overhead, short repair delay
- `8 x 8` -- 25 % overhead; the largest matrix every column and row of which carries FEC
- `4 x 8` (`columns: 4`, `rows: 8`) -- column FEC repairs a burst of up to 4 consecutive losses on a 2022-7 input with `path_differential_ms` (a single-leg input repairs only last-row losses; see below)

What the encoder protects, and what it does not:
- **The datagrams as sent.** FEC is computed over each RTP datagram the output actually puts on the wire: its sequence number and the bytes after its 12-byte RTP header. A packet sits in the matrix at its sequence number minus the matrix's base, on the encoder exactly as on the decoder. Every RTP output, single-leg and 2022-7, numbers what it sends itself — under one SSRC of its own, raw TS it wraps and RTP it re-wraps alike — so the numbers it protects are contiguous; the encoder still leaves a column and row without FEC for a sequence number that never went out, and without further FEC in the open matrix for one sent a second time with other bytes, since a receiver may hold either copy (a step back into a matrix whose every packet has already gone out sends no further FEC at all). Until 2026-10 a 2022-7 output forwarded an RTP-framed flow's datagrams with their upstream header — an upstream's gaps and restarts in its numbering — while wrapping the raw-TS keepalives it sent in the same stream under its own SSRC and numbers, so a receiver saw two SSRC and sequence spaces interleaved.
- **Only the first 8 columns and 8 rows.** The FEC header names its column or row in 3 bits, so a column or row from 8 up gets no FEC of its own: with `columns` or `rows` above 8, a packet in column 8 or later is protected only by its row, one in row 8 or later only by its column, and one in both is not protected at all. The output logs a warning at start when it is configured that way, except with `columns: 1`, which sends no row FEC and so loses nothing to the limit. `10 x 10` therefore sends 16 parity packets per 100, not 20.
- **`columns: 1` sends column FEC only.** A one-packet row's parity is a copy of that packet, which a receiver that has already closed the matrix would publish a second time.
- **A column or row of mixed packet sizes gets no FEC.** The parity is padded to its longest packet and carries no length recovery, so a shorter packet would be rebuilt with a trailing run of zero bytes. Every datagram the output builds from TS is 1316 bytes after its header, raw TS and RTP alike: the output re-cuts the flow's TS into seven-packet datagrams ([RTP Output](#rtp-output)), so a datagram `program_number`, `pid_map` or `pid_overrides` thinned, a Take's PSI and a slate's loop-splice remainder all go out inside full ones. Only an RTP payload that is not whole TS packets (an essence) goes out at its own size. Until 2026-11 RTP was re-wrapped as it arrived, and each of those went out short. On a 2022-7 output fed RTP, such groups lose all protection, including the rebuild of a group's longest packet that came out exact before.
- **A late packet gets no FEC.** A datagram whose sequence number is behind the open matrix's base by less than a whole matrix goes out unprotected and leaves the open matrix as it was; it used to start a new matrix at itself, which left the open one's columns and rows without FEC. A step back of a whole matrix or more still starts a new matrix. Every RTP output now numbers its datagrams itself, in the order it sends them, so no output of this edge meets a late packet; the rule is the placement the decoder applies too.
- **Bilbycast's own framing.** FEC datagrams travel on the media port behind a `BCFE` magic and a 10-byte header with no length, timestamp or mask recovery. Only a bilbycast RTP input with `fec_decode` reads them; a third-party SMPTE 2022-1 decoder does not.

**A receiver that starts mid-stream.** An input with `fec_decode` that starts while its sender is already running (a node or flow restart, an upgrade, `add_input`) discards any FEC that arrives before its first media packet: a parity is sent right after the last packet it covers, so one received before any media covers only packets sent before the receiver started. Kept, it was applied to the first matrix the receiver opened and published rebuilt packets with bytes never sent, or a real packet a second time (edge#214). The first matrix can therefore lose a packet without repair.

**A packet that arrives late.** A received datagram behind the open matrix by less than a whole matrix (`columns` x `rows` datagrams) is taken as reordered, not as a new stream (edge#214). It is published like any other received datagram (a single-leg input drops it, without reaching the decoder, when FEC already rebuilt and published it). If it is the open matrix's own first datagram, delayed behind its second (a matrix whose first datagrams were lost or delayed opens late), the decoder moves the matrix back onto it: only before any FEC for that matrix has arrived, only by fewer than `columns` - 1 datagrams (so never with `columns` of 2 or less), and only when the datagrams the matrix holds still fit. Otherwise — a straggler from the previous matrix, or a matrix already settled — it is left out of the matrix. Before, any datagram behind the open matrix started a new one there, dropping the open matrix's datagrams and the FEC still to come for them: a reorder across a matrix boundary, or the late original of a datagram FEC had already rebuilt, cost the next matrix its repairs. A late datagram that arrives after FEC for the open matrix has arrived also discards the FEC the decoder holds for groups still missing two or more datagrams: it may be the first of a sender re-sending a few numbers back under the same SSRC, whose second copies of those numbers would otherwise be combined with FEC computed over the first. Such a re-send whose late datagrams are all lost can still rebuild a packet from the other copy, as one landing inside the open matrix can.

**A sender that restarts.** An RTP output picks a new random SSRC and sequence number each time it starts (a flow or node restart, an upgrade). A datagram under another SSRC than the decoder follows starts a new matrix at its own number wherever it lands, keeping no datagram, FEC or header of the old stream's, and a single-leg input judges the order of the new stream's repairs afresh. Until 2026-10-31 a restart whose new number landed within a matrix behind or ahead of the open one had its datagrams filed among the old stream's, and its FEC, realigning the matrix, rebuilt packets from both: bytes never sent, published when they were ahead of everything already published. A FEC datagram carries no SSRC, so one of the old stream's that the link delivers after the restarted sender's first datagram is still applied to the new matrix; a restart takes far longer than a reorder lasts.

**A completed matrix takes nothing more.** Once every datagram of a matrix has arrived or been rebuilt, the decoder closes it: a datagram under one of its numbers arriving after that (a duplicate, or the first of a sender restarting a few numbers back) is published but filed nowhere, and FEC for that matrix is ignored, until a datagram past it, or FEC naming another base, opens the next. It used to file such a datagram into the emptied matrix, where, with two columns, a restarting sender's second copy and the row FEC sent after the original rebuilt a packet from bytes never sent, with no loss at all. A header-only datagram, or a second copy of a datagram, no longer counts towards completing a matrix: a duplicated header-only datagram used to complete it with a datagram still missing, before the FEC that repairs it arrived. FEC naming another base inside the matrix's window realigns the matrix and drops the FEC held for the old base, which against the new layout would rebuild from another group's parity. And a rebuilt datagram's RTP header (the timestamp is a best-effort fill, as the framing carries no timestamp recovery) is taken from the newest datagram filed in the matrix, never from a late one left out of it.

**Where a repaired packet lands.** Column FEC follows the last row of its column, so a loss outside the last row is rebuilt up to (rows - 1) x columns datagrams after newer ones (about 60 ms at 8 x 8 and 10 Mbit/s). A **2022-7 RTP input with `path_differential_ms`** at least that long releases repairs in sequence order, so every repair reaches its outputs. A **single-leg RTP input** publishes a rebuilt packet only when it is ahead of every packet it has already published: a late one is withheld (it stays in the matrix, where it can still help rebuild others) and is not counted in `packets_recovered_fec`, because a datagram out of order is worse downstream — continuity errors, and a PCR that steps back — than the loss it repairs. On a single-leg input, therefore, FEC repairs in practice a single loss in the last row of the matrix (about 1 in `rows` of them), and a received datagram FEC has already rebuilt and published is dropped when it arrives, however late within the matrix's span (one under that sequence number with other bytes — a sender that restarted a few numbers back — is new content, and is published). Releasing every repair in order would need a single-leg input to hold each packet back for the matrix's span, which it does not do; a 2022-7 input with `path_differential_ms` is the way to get full repair today. The same in-order rule applies to an RTP input with `fec_decode` used as a leg of a seq-aware Hitless slot in a Flow Assembly: it is a single-leg input, so its late repairs are withheld even when the slot's `path_differential_ms` could have put them in order. A 2022-7 input without `path_differential_ms` publishes repairs as they come, late or not.

**History and upgrade order.** Before edge#206 the encoder computed FEC over the flow's broadcast items — the input's sequence numbers and bytes — rather than the datagrams it sent, so `fec_encode` protected nothing except on a 2022-7 output fed RTP, and there only while upstream numbering had no gaps. Now that FEC repairs real losses, upgrade every edge receiving with `fec_decode` **before** the edges sending with `fec_encode`: an older single-leg receiver publishes every repair the moment it is rebuilt, out of order. An older sender feeding a new receiver behaves as before (its FEC rarely lines up and is mostly ignored).

---

## SMPTE 2022-7 SRT Redundancy

Both SRT input and SRT output support SMPTE 2022-7 hitless redundancy via a second SRT leg. The parent SRT config defines leg 1; the `redundancy` block defines leg 2.

For input: packets from both legs are merged using RTP sequence numbers, providing seamless failover if one path fails. When the sequence numbers jump — a burst both paths lost, or the source restarting on a new initial sequence number — the merger re-anchors on the new ones: at once for a jump forward of up to half the sequence space, and for a larger jump, or a restart onto numbers behind the old, once it has accepted nothing for the stale time or when both legs' sequences break at the same new number. Such a restart also steps each leg's numbers back that far from its own previous packet, which a leg that only lags the other never does: its numbers run on from one packet to the next, across its own losses and reordering. So a leg that only lags never moves the merger while it lags by less than the stale time: when the other leg fails it takes over from where it is, with a gap and nothing played twice. The stale time is a second past the difference between the legs' receive latencies (`recv_latency_ms`, else `latency_ms`; 2.38 s at 120 ms and 1 500 ms), since TSBPD delivers the later leg that much behind the other — each leg's latency as libsrt negotiated it once the leg has connected, which is larger when its sender asked for more — and a second while only one leg is connected, since a leg whose socket is gone delivers nothing of the old stream and comes back carrying only what its sender sends from then on. A restart is then followed cleanly, and the packets of a lagging leg that cannot be judged against its previous one — its first, and its first after an outage of its own of half the sequence space or more — are taken for a moved stream only once the other leg has been silent for the stale time, when that leg is no longer a window behind. The networks' differential past that second is not counted: the edge cannot see it. (Until 2026-10-31 a sender asking a leg for more latency than the edge did put it further behind by a lag the stale time did not count either, and with one leg down a moved stream waited out the legs' latency difference as well as the second.) A raw-TS payload carries no sequence number the legs share, so it runs active-leg failover instead: the edge forwards one leg and switches to the other when the forwarded leg falls silent for 50 ms. Which of the two the pair runs is settled once, from the first datagram either leg delivers that is not NULL packets alone (see [SRT Input](#srt-input), Payload format), so a sender's idle keepalive arriving first does not put an RTP pair into failover.

Each input leg is accepted (listener) or dialled (caller / rendezvous) on its own from the start, so either leg alone carries the input — neither waits for the other. When a leg is lost (`Redundant leg {n} lost`) it is re-acquired about 1 s later, a listener leg re-accepting on its listener and a caller leg re-dialling with the usual back-off (up to 30 s between attempts), while the other leg carries on in the same merger. Only a loss that leaves neither leg connected raises `Both redundant legs lost` and starts the merger afresh. A listener leg that has had no caller 15 s into its first acquisition raises a Warning, `SRT input 2022-7 leg {n} did not connect within 15s; still trying`, and keeps waiting; a caller leg that cannot reach its peer latches `SRT input connection failed` after five attempts instead, a Warning while the other leg is connected. A listener leg that has delivered nothing 3 s plus its TSBPD delay after the other leg first delivered since its accept — the other leg still delivering, which says the source is not silent — is taken for a stale accept (a caller that gave up the connection while it waited in the listener's queue, which keeps accepting while the leg is attached): it raises `SRT input 2022-7 leg {n} stale connection detected`, is dropped and accepts the next caller at once. Nothing is judged while the other leg is down or silent, so a healthy leg of a silent source is never dropped; a stale accept then breaks on the idle timeout as before. A queued connection libsrt has already given up is closed on accept with no event. Until 2026-10 a stale accept held the leg until the idle timeout (30 s by default). Until edge#182 each connect cycle waited on leg 1 with no timeout before leg 2 was tried at all, gave leg 2 one 15 s attempt per cycle, and redialled a lost leg only once both were gone, so a leg 1 down at start kept the input off air on a healthy leg 2, and a leg 1 lost after leg 2 had blipped took it off air.

**Known limitation without `path_differential_ms` — a leg that runs ahead with a hole is not hitless.** Unbuffered, the SRT input's merger forwards each packet as it arrives, and each leg's TSBPD takes in its own path delay, so a leg with the shorter path, or the lower `recv_latency_ms`, delivers ahead of the other by that difference — and a freshly connected leg can sit a few milliseconds ahead on its new connection's own time base. When such a leg comes back while the trailing leg carries, or skips packets it could not recover in time (a fresh connection starts on a 100 ms RTT estimate, so its first retransmissions can miss a short latency and libsrt drops them as too late), the merger forwards past the gap at once and fills it from the trailing leg as those packets arrive, so for about the lead the output interleaves two stream positions — CC errors and a PCR step back, which the muxer-mode clock rewriter may turn into a discontinuity. A lead of 1024 packets or more (the merger's window) is skipped instead. Neither shows in the stats: the interleaved packets are each delivered once, and a skip counts toward `packets_lost` only as far as the legs' own drops confirm it, which a leg that has just come back has none of — so `packets_lost` stays 0 and no event names the glitch beyond the leg's connected Info. With receive latencies set apart on purpose (say 120 ms and 1 500 ms, which the merger otherwise follows cleanly), every return of the lower-latency leg repeats it, over about the latency difference (1.38 s there). A trailing leg returning re-joins behind and is hitless. **With `path_differential_ms` set above the lead, both are merged hitlessly**: a returning leading leg, and the holes a fresh leg's too-late drops leave, are filled from the trailing leg in sequence order, provided its copies arrive within the hold and within the 1024-number window — so a lead of 1024 packets or more is still skipped, however long the hold, and the deliberately split receive latencies above are merged only at low rates (under about 8 Mbit/s for their 1.38 s; see the next paragraph); release then follows the earlier leg, so a returning leading leg brings the output forward by its lead in one in-order burst. Without the field, keep the legs' paths and receive latencies matched; before edge#182 this happened once per connect cycle, when leg 2 attached, and now at every return of the leading leg, which before did not come back at all while the other leg was up.

**Holding the legs: `path_differential_ms` (input only).** Set on an SRT input's `redundancy` block (5–2000 ms, the same field as on the RTP input), it makes the pair's merger hold every packet that long from its first arrival on either leg and release in sequence order, so the output runs that much later, constantly, and a leg that brings a sequence number late still fills the gap the other left, as long as it arrives within the hold and within 1024 sequence numbers of the newest packet. Unset, the merger forwards each packet as it first arrives, as before. Set it above how far one leg's packets reach the edge behind the other's: the difference between the legs' receive latencies (`recv_latency_ms`, else `latency_ms`) plus the difference between their paths' delays, with headroom. That lag must also stay under 1024 packets, the merger's window: a copy further behind the newest packet fills nothing, and a returning leading leg whose lead is that long is skipped, however long the hold. At a 1.38 s lag (legs at 120 ms and 1 500 ms) that is about 740 packets a second, some 8 Mbit/s of seven-packet RTP/TS; a re-attached leg's lead of a few milliseconds is inside it at any ordinary rate. The hold keeps at most 12 000 packets, so the packet rate times the hold must stay below that too — under about 63 Mbit/s at the 2000 ms maximum, 126 Mbit/s at 1000 ms. Past it the merger drops what arrives (`buffer_overflow_dropped`, and `packets_lost`) until its oldest packets release, a burst every hold. A shorter hold still releases in order, but the later leg's copies then arrive after their packets have gone and fill nothing (they count in `late_duplicates`, which is no loss, while they come within 2048 sequence numbers of the newest release, or the merger's window when longer; further back the merger can no longer tell them from loss and counts them in `late_dropped`, as it does a gap fill that comes too late), so the later leg only covers the earlier one failing outright. `buffered_hitless.max_observed_path_diff_us` measures the skew either way, so a reading above the hold is the figure to raise it past. A packet a leg brings only after the hold has released past its sequence number is lost, and counts in `packets_lost` as sequence-gap loss (`packet_loss`), since the leg that brought it dropped nothing. With the field set, the stale time above is a second past the latency difference and the hold together. The merger's stats appear on the input as `buffered_hitless`, as on the RTP input — the active input's (on an assembled flow, only while the assembly plays from it), read live (`max_observed_path_diff_us` is measured between a packet's two copies whether or not the first was still held, so it can read above the hold; the manager shows them on the input's SMPTE 2022-7 Buffered Merger card) — from the first packet that shows the legs carry RTP until both legs are lost, the counts carried across. When both legs are lost, what the merger holds still goes out at its own release time — the legs delivered it before the loss — ahead of anything the legs bring back, and the merger starts afresh on the next packet. Should that packet not be RTP (raw TS, which passes no hold), whatever is still held goes out at once, in sequence order, ahead of it: a burst of at most `path_differential_ms` less the time from the last packet before the loss to that one. A raw-TS payload has no sequence number to hold on, so the field does nothing there: the `redundancy_failover_mode` Warning carries `details.path_differential_ms` and says so. An SRT output refuses the field, since it merges nothing. Edges advertise `srt-path-differential` when they honour it; an older edge accepts the field and ignores it.

Each leg reports its own SRT stats — `srt_stats` is leg 1, `srt_leg2_stats` leg 2, each with that leg's own `pkt_recv_drop_total`. A packet one leg drops is no loss while the other leg delivers it, so the input's `packets_lost` counts what the pair lost. With RTP that is the packets neither leg delivered (a gap still unfilled 1024 sequence numbers later), named by cause: what both legs' SRT dropped too late is reported as `srt_recv_dropped`, whose remedy is more latency; what was missing from both legs upstream of SRT is ordinary sequence loss (`packet_loss`), which latency will not fix — look at the source feeding both senders. A leg connected but delivering nothing explains nothing, so while one leg is silent the other leg's own drops are the pair's. A gap of a whole window or more counts only as far as the legs' drops around it confirm it, so a long burst on both paths is counted and a source restart is not. Upstream loss is reported a couple of seconds after it happens: each leg has two polls to show drops for it first, ten seconds at most whatever one leg's stats do. A leg's drops are held until a window and a half of either leg's packets has passed them, five minutes at most, so below about 5 packets a second (some 50 kbps) loss SRT dropped can still be reported as upstream loss — until 2026-10-31 that held below about 34 packets a second, where drops were held no longer than 30 s. libsrt's counters name no sequence number, so the matching is by count and moment: two events within the same couple of seconds can swap labels, and a source restart there can be counted as a burst of at most the drops pending then; the total is right whatever the label. When both legs are lost, what the merger's window still waited for (gaps the later leg would have filled) is counted as lost, and the pair's loss waiting for the legs' polls is counted then and there rather than waiting for polls that may never come. With raw TS, the drops of the leg being forwarded count, as `srt_recv_dropped`.

For output: packets are duplicated and sent on both legs simultaneously.

Each output leg is accepted or dialled on its own from the start too, and never gives up: there is no leg-1-first acquisition and no 15 s give-up. A leg that has not connected 15 s into its first acquisition raises a Warning `srt` event, `SRT output '{id}' 2022-7 leg {n} did not connect within 15s; still trying` (`details.other_leg` `carrying` / `down`), and keeps trying while the other leg carries. Each leg reports its own SRT stats: `srt_stats` is leg 1 and `srt_leg2_stats` leg 2, each present while its leg is connected, and each attach raises an Info `srt` event — `SRT output '{id}' connected` for leg 1, `SRT output '{id}' 2022-7 leg 2 connected` for leg 2. When one leg's send fails the output raises a Warning `redundancy` event, `SRT output '{id}' 2022-7 leg {n} lost; reconnecting` (`error_code: redundancy_output_leg_lost`), that leg's stats disappear, and the leg is re-acquired about 1 s later (a caller leg then backs off up to 30 s between attempts) while the other leg carries on. `details.other_leg` says whether the other leg is `carrying` or `down`, decided from what both legs did with the same payload, so two legs lost together both read `down`; a loss that leaves neither leg attached also raises `SRT output '{id}' disconnected`. A caller (or rendezvous) leg that cannot reach its peer raises `SRT output '{id}' 2022-7 leg {n} cannot reach its peer — {n} consecutive connection attempts failed, still retrying` (`error_code: srt_output_peer_unreachable`, as on a single-leg caller output) at its fifth consecutive failed attempt and every twentieth after, counted afresh on every acquisition: a Warning while the other leg is attached, a Critical otherwise. Leg 1's attempts are the output's `connect_failed` count while leg 2 is not attached, so an output leg 2 carries reads `idle`, not `connect_failed`, when its flow has nothing to send. A listener leg judges each caller it attaches by the ACKs to its own first datagrams, as a single-leg listener output that cannot probe does: none within 3 s of the first one sent, and it raises `SRT output '{id}' 2022-7 leg {n} stale connection detected`, drops that caller and accepts the next at once, while the other leg carries on. That matters because a leg re-accepts after every loss and its listener keeps accepting callers while the leg is attached (up to 16 queued): a connection whose caller gave up meanwhile is no longer sent into until the idle timeout, and one libsrt has already given up is closed on accept with no event. Until 2026-10 the legs did neither. `packets_sent` and `bytes_sent` count each packet once: by leg 1 while it is connected, else by leg 2, so an output carried by leg 2 alone still reads `active`. Counting moves back to leg 1 when it re-attaches, and around that moment a few packets still queued on leg 2 are counted by neither leg (stats only). With no leg attached the output stays subscribed and discards what it receives without counting it as drops, so it reads `waiting`. The `delay` buffer is resolved once at start, before the output subscribes and before either leg is acquired, so a `target_frames` delay's frame-rate wait (up to 5 s) holds no connected leg silent. Until edge#182 leg 1 was accepted or dialled first with no timeout, leg 2 got one 15 s attempt per connect cycle, and a lost leg stayed down until both legs had gone and the pair reconnected, leg 1 first.

```json
{
  "redundancy": {
    "mode": "listener",
    "local_addr": "0.0.0.0:9001",
    "remote_addr": null,
    "latency_ms": 500,
    "passphrase": "encryption-key",
    "aes_key_len": 32
  }
}
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `mode` | string | Yes | - | SRT mode for leg 2: `"caller"`, `"listener"`, or `"rendezvous"`. |
| `local_addr` | string | Yes | - | Local bind address for leg 2. |
| `remote_addr` | string | Conditional | `null` | Remote address for leg 2 (required for caller/rendezvous). |
| `latency_ms` | integer | No | `120` | SRT latency for leg 2. |
| `passphrase` | string | No | `null` | AES encryption passphrase for leg 2 (10-79 characters). |
| `aes_key_len` | integer | No | `16` | AES key length for leg 2 (16, 24, or 32). |
| `crypto_mode` | string | No | `null` | Cipher mode for leg 2: `"aes-ctr"` or `"aes-gcm"`. |
| `path_differential_ms` | integer | No | `null` | **SRT input only** (refused on an SRT output). Hold, 5–2000 ms, during which the pair's merger keeps each packet from its first arrival before releasing in sequence order; unset forwards each packet at once. Set it above the legs' receive-latency difference plus their path-delay difference; that lag must stay under 1024 packets, and the rate times the hold under 12 000 packets. Does nothing on a raw-TS payload. See [Holding the legs](#smpte-2022-7-srt-redundancy) above. |

Legs can use different SRT modes, different ports, different latency values, and even different encryption settings (though using the same settings is recommended for simplicity).

### Sender pacing (`max_bw`) under 2022-7

When the edge is the **SRT sender** on a 2022-7 pair, both legs share the same process, the same `srt-io` I/O thread, and the same upstream packet stream — so any sender-side drop correlates across legs and the hitless merger has no other copy to recover from. libsrt's live-mode *send pacer* (enabled when `max_bw = 0`) uses an internal input-bandwidth estimator that is conservative during the first ~1 second of a new session. A bursty upstream (`ffmpeg -re` file read, a camera emptying a kernel buffer on session start, an RTSP source after reconnection) can outrun that estimator and cause libsrt to drop packets from its own send buffer past `send_drop_delay` — the receiver never sees them, logs `RCV-DROPPED N packet(s). Packet seqno %X delayed for ~700 ms`, and with FEC on top the gap can exceed the FEC matrix and trip libsrt's `SRT.pf: FEC: IPE` internal program error on the receiver.

Current bilbycast-edge defaults `max_bw = -1` (unlimited send pacing) in the libsrt wrapper (`bilbycast-libsrt-rs`). This is the right setting for a forwarding gateway, where the upstream already paces correctly and libsrt adding its own pacing on top only creates warm-up drops. If you are operating on a shared WAN link and need an explicit per-link bitrate cap, set `max_bw` on the SRT endpoint config (both legs individually). Do **not** leave legs on the old libsrt default of `0` under 2022-7 — it is the single most common cause of correlated startup loss on a dual-leg bonded/redundant SRT pair.

### Raw TS 2022-7: active-leg failover, not hitless merge

When the upstream payload is **raw MPEG-TS** (no RTP header) the two legs share no sequence number — each SRT connection numbers its packets from its own initial sequence number, and a TS packet carries only a 4-bit continuity counter per PID — so an SRT input pair does not merge them at all. It runs **active-leg failover**: it forwards one leg (the first to deliver once the pair has started, or started afresh after losing both legs), drops what the other leg delivers, and switches to the other leg only once the forwarded leg has delivered nothing for 50 ms, staying there until that leg falls silent in turn. What follows from that:

- **A packet the forwarded leg loses is not filled from the other leg.** What libsrt drops too late on the forwarded leg is lost (`packets_lost`, reported as `srt_recv_dropped`), however cleanly the other leg delivered it; only an outage of 50 ms or more fails over.
- **A failover is not hitless.** The output is silent for at least the 50 ms, and the other leg's stream picks up wherever it has got to: with the legs' delays matched about 50 ms of the stream is skipped, more if the other leg runs ahead, and some is repeated if it runs more than 50 ms behind. Each switch counts in `redundancy_switches`.
- **`path_differential_ms` holds nothing on raw TS**, and the `redundancy_failover_mode` Warning, raised once when the pair settles on raw TS (see the event), says so.

For a hitless merge and per-packet gap fill, have the sender wrap the TS in RTP (SMPTE ST 2022-2), so the merger can key on the RTP sequence number both legs carry. Until 2026-05 raw TS went through the sequence merger keyed on a per-leg packet counter, which deduplicated only while the two legs' counters stayed aligned and let duplicate TS packets through once one leg lost a packet the other delivered; this section described that until 2026-10.

---

## Native libsrt SRT Bonding (Socket Groups)

SRT inputs and outputs also support **native libsrt socket-group bonding** via an inline `bonding` block. Unlike `redundancy` (two independent SRT sessions merged at the app layer), bonding is the libsrt wire protocol — the peer sees a single bonded session and speaks the group handshake, making it interoperable with `srt-live-transmit grp:BROADCAST://` / `grp:BACKUP://`, Haivision socket groups, and any other libsrt peer.

```json
{
  "type": "srt",
  "mode": "caller",
  "latency_ms": 200,
  "bonding": {
    "mode": "broadcast",
    "endpoints": [
      { "addr": "203.0.113.10:9000", "local_addr": "192.168.1.2:0" },
      { "addr": "203.0.113.11:9000", "local_addr": "192.168.2.2:0" }
    ]
  }
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `mode` | string | Yes | `"broadcast"` (all members active, libsrt dedups) or `"backup"` (primary/failover). |
| `endpoints` | array | Yes | 2–8 member entries. |
| `endpoints[].addr` | string | Yes | Caller mode: remote peer address. Listener mode: the list is advisory — the parent `local_addr` is the single bind (libsrt group handshake is multiplexed on one listener). |
| `endpoints[].local_addr` | string | No | Caller-only: the source address this member binds (its IP, and its port when non-zero) — use it to pin each leg to a different NIC. **Wins over `interface_binding`.** `0.0.0.0:0` / `[::]:0` means unbound. A source of the other address family than `addr` is not applied: the member connects unbound and a one-shot Warning `srt_bond_source_not_applied` says so. Prefer port `0`: two members bound to the same fixed `ip:port` share one libsrt multiplexer. |
| `endpoints[].interface_binding` | object | No | Caller-only, loose only: when `local_addr` is unset, the member binds the primary IPv4 of this NIC as its source. **Resolved again on every connect and member re-add**, so a DHCP or cellular address change is followed. A NIC missing when the input/output starts aborts it (Critical, as on every SRT surface); one that disappears later leaves the member down and retried. Against an IPv6 peer the member connects unbound, with `srt_bond_source_not_applied`. See [Per-NIC Interface Binding](#per-nic-interface-binding). |
| `endpoints[].weight` | integer | No | Backup-mode priority; **lower is preferred**. Ignored in broadcast. Default 0 = equal (and 0 is the most preferred value). libsrt's own weight runs the other way (greater is preferred, 0–32767), so the edge hands libsrt the members' **rank**: the lowest configured weight gets the highest libsrt weight, equal weights stay equal, and any value up to 65535 keeps its order. |

**Rules:**
- `bonding` and `redundancy` are **mutually exclusive** on the same SRT input/output — bonding replaces the app-layer 2022-7 with the wire-native group handshake.
- Bonding is **only supported on the libsrt backend**. The pure-Rust `bilbycast-srt` backend does not expose socket groups.
- Bonded outputs compose with every other per-output stage: `program_number`, `audio_encode` (with optional companion `transcode`), `video_encode`, output `delay`, and `transport_mode: "audio_302m"`. The bonded path reuses the same forward-loop pipeline as the single-socket path — the only change is that packets land on `SrtGroup::send()` (caller mode) or on the accepted group-aware listener socket.
- Every SRT option on the parent (latency, encryption, stream_id, packet_filter, MSS, payload_size, retransmit algo, etc.) applies to **all** members uniformly.
- `rendezvous` mode does not support bonding (libsrt's group handshake has no rendezvous variant). Validation rejects the combination.

**Member recovery (caller mode).** libsrt removes a member whose link breaks — after the peer idle timeout (`peer_idle_timeout_secs`, 30 s by default), which is therefore how long a dead link takes to be noticed — and never brings it back itself. The edge does: on its 1 s stats poll it re-adds any member that is missing or broken, with the same source and weight, backing off 1 s, 2 s, 4 s … up to 30 s, and back to immediate once the member is live again. A member that could not be reached when the group first connected is retried the same way, and a member whose NIC is missing is left out of a connect attempt rather than failing it (unless no member is left). The re-added member joins the running group in place, so the healthy members — and the media — are never interrupted.

Re-adding happens **only while at least one member is still Idle or Running**. When every member is down, the group is torn down and redialled whole, exactly as before (`SRT bonded input disconnected, reconnecting` / `SRT bonded output '{id}' disconnected`): libsrt counts a member that is still handshaking as healthy, so a member added to a group with no live link would keep the dead group from ever being declared failed. The remaining window — the last live member breaks while a re-added one is still handshaking — is bounded by one connect timeout.

Redundancy loss is reported: a Warning `srt_bond_member_down` once the group has run below its configured member count for `max(connect timeout + 2 s, 5 s)` while at least one member is live, naming each down member with its source and the last error, and an Info `srt_bond_member_restored` once every member is back. One pair per episode, carried across a whole-group reconnect. See [`events-and-alarms.md`](events-and-alarms.md#srt-srt).

**Listener mode** cannot re-add a member — only the remote caller can, by re-connecting it into the same group. The edge raises the same Warning / Info pair, once per episode, when an accepted bonded session runs below the most members it has had. Each accepted session is tracked on its own: a session that drops and is re-accepted starts afresh, and a warning raised before the drop gets no restored.

**Upgrading: source binding and weights are now applied.** Before this release, `local_addr`, `interface_binding` and `weight` on bonding endpoints were accepted and silently ignored: every member left by the host's default route, and libsrt chose the backup-mode primary. Now:

- Each member really binds its source. This is loose binding: the kernel still routes by its table, not by the source address. On a multi-homed host **without source-based policy routing**, a member pinned to a NIC that is not the kernel's egress for its peer may never connect (an upstream that filters foreign source addresses, BCP 38, drops it). If **every** member is pinned that way, the whole bond can fail to connect — a configuration that "worked" over the default route before stops completely. Check each pinned member before upgrading with `ip route get <peer> from <source>`, and add a source rule where the egress is wrong (`ip rule add from <source> table <n>` plus a default route via that NIC's gateway in table `<n>`). Such a member's `last_error` reads *the handshake did not complete from source … (no answer, or the peer rejected it)*, in `srt_bond_member_down` while another member is live, and — when every member is affected, so the group connects and then fails whole, again and again, and no member event can fire — in the `members` list of the whole-group `SRT bonded input disconnected, reconnecting` / `SRT bonded output '{id}' disconnected` Warning. A peer refusing the members (a passphrase or stream id it does not accept) reads the same, since libsrt's member listing carries no reject reason.
- An explicit `local_addr` must now be an address of this host. One that is not — a typo, or a static IP the DHCP server or cellular carrier has since changed — leaves that member unable to open its socket; before, it was ignored. If **every** member is like that the bond does not connect at all: the bonded input raises `SRT input connection failed` naming the source (*could not open or bind a socket on source … — is that address assigned to this host?*), and a bonded caller output raises a Critical `srt_bond_connect_failed` whose `details.error` carries the same text, with each member's source in `details.members`, and reads `connect_failed` (up to v0.118.0 the output raised nothing for it and only logged it). Check before upgrading with `ip -br addr | grep <source-ip>`; prefer `interface_binding` where the address can change, since it is resolved again on every connect.
- In **backup** mode with distinct weights, the configured primary (lowest weight) is now enforced: once it is up libsrt switches to it, and a re-added higher-priority member takes over again when stable.

**Per-leg stats** are surfaced via `srt_bonding_stats` on the input/output snapshot, present while the group is connected and absent while it reconnects or waits for a caller:
```json
{
  "srt_bonding_stats": {
    "mode": "broadcast",
    "aggregate": { "state": "connected", "recv_rate_mbps": 9.7, "pkt_recv_drop_total": 0, ... },
    "members": [
      { "endpoint": "203.0.113.10:9000", "socket_status": "connected",
        "member_status": "running", "weight": 0, "stats": { "rtt_ms": 18.2, ... } },
      { "endpoint": "203.0.113.11:9000", "socket_status": "connected",
        "member_status": "running", "weight": 0, "stats": { "rtt_ms": 24.6, ... } }
    ]
  }
}
```

`member_status` values: `running` (active), `idle` (standby backup), `pending` (negotiating), `broken`.

`weight` on a **caller** group is the configured weight of the member's endpoint (lower is preferred). On a **listener** group it is the weight the remote caller sent in the group handshake, which is libsrt's (greater is preferred) — from a bilbycast caller, the rank described above (0–7), not its configured number.

libsrt's group stats carry only the group's unique packet and byte counters and its drops, so RTT and latency are read per member; the aggregate's rates are measured on its unique bytes. On a bonded **input**, `aggregate.pkt_recv_drop_total` counts the packets no member delivered in time, and those reach `packets_lost` and the `srt_recv_dropped` health reason as a single-socket input's drops do. A member's own drop counter does not: on a broadcast group a member skips packets another member already delivered.

**Testing interop:** see `testbed/flow-groups/srt-bonding.sh` (`./testbed/flows.sh srt-bonding`). Drives `srt-live-transmit` group callers against bonded edge listeners and vice versa.

---

## SRT Connection Modes

| Mode | Initiator | `remote_addr` required | Use case |
|------|-----------|----------------------|----------|
| `caller` | This endpoint connects to a remote listener | Yes | Sending to a known destination. Most common for outputs. |
| `listener` | This endpoint waits for incoming connections | No | Accepting streams from remote callers. Most common for inputs (ingest servers). |
| `rendezvous` | Both sides connect simultaneously | Yes | NAT traversal. Both sides must use rendezvous mode and know each other's address. |

### `local_addr` semantics by mode

`local_addr` means different things depending on `mode`:

- **listener / rendezvous** — the **listen address** the endpoint binds (required).
- **caller** — the **source socket** the endpoint binds *before* connecting to `remote_addr` (bind-then-connect). It is **not** the destination. Leave it unset / `"0.0.0.0:0"` so the OS picks an ephemeral source port; pin it only when you must source from a specific interface/port (a firewall pinhole, multi-homed host). `interface_binding` resolves to a pinned source IP with an ephemeral port automatically.

**Co-locating a caller with an egress tunnel.** A common topology sends an SRT *output* (caller) into a co-located IP tunnel: the tunnel's egress leg binds e.g. `0.0.0.0:9001` and the SRT output's `remote_addr` is `127.0.0.1:9001`. In that setup leave the SRT output's `local_addr` ephemeral — do **not** set it to `127.0.0.1:9001`. Pinning the caller's *source* port to the tunnel's port makes the caller bind a port the tunnel already owns (and, if also equal to `remote_addr`, dial itself), so the stream never establishes — the edge logs `SRT caller connecting 127.0.0.1:9001 -> 127.0.0.1:9001` and the output sits at `bitrate_bps: 0`. Validation now rejects `local_addr == remote_addr` for callers and flags a pinned `local_addr` that collides with a tunnel (or any other bind) as `port_conflict`.

---

## CLI Argument Overrides

Command-line arguments override values from the config file. This is useful for deployment automation and containerization.

```
bilbycast-edge [OPTIONS]

Options:
  -c, --config <PATH>          Path to configuration file [default: ./config.json]
  -p, --port <PORT>            Override API listen port
  -b, --bind <ADDRESS>         Override API listen address (legacy single-address)
      --bind-addrs <ADDRS>     Override API dual-stack listeners, comma-separated
                               (e.g. 0.0.0.0,[::]); outranks --bind
      --monitor-port <PORT>    Override monitor dashboard port
  -l, --log-level <LEVEL>      Log level: trace, debug, info, warn, error [default: info]
      --print-setup-token      Print the one-shot /setup bearer token and exit
      --print-capabilities     Print compiled-in features + advertised capabilities and exit
  -h, --help                   Print help
  -V, --version                Print version
```

| Argument | Config field overridden | Example |
|----------|----------------------|---------|
| `--port` | `server.listen_port` | `--port 9443` |
| `--bind` | `server.listen_addr` (legacy single address) | `--bind 127.0.0.1` |
| `--bind-addrs` | `server.listen_addrs` — **takes precedence over `--bind` and over both config fields** | `--bind-addrs 0.0.0.0,[::]` |
| `--monitor-port` | `monitor.listen_port` | `--monitor-port 9091` |
| `--log-level` | (runtime only, not in config) | `--log-level debug` |
| `--print-setup-token` | (none — reads `secrets.json`, prints, exits) | `--print-setup-token` |
| `--print-capabilities` | (none — loads no config, opens no socket, runs no probe) | `--print-capabilities` |

**`--print-capabilities`** answers "what is actually in this binary?". It
prints one token per line and exits before config load, socket bind and every
boot probe, so it is safe on a build runner or a headless host — the release
workflow's `Verify binary` step depends on exactly that. It prints two
different truths:

- `feature <name>` — a Cargo feature **compiled in**. This is the question a
  release-artefact assertion has to ask, and the reason the flag exists: every
  `*-full` binary before v0.103.0 shipped without SDI while its notes claimed
  otherwise, and every one of those builds was green.
- `capability <name>` — the capability list evaluated **cold**. Probe-gated
  bits (`display`, `sdi-decklink`, the `video-decoder-*` set) are absent here
  even when compiled in, because their boot probe has not run. The live list a
  node advertises is on its health tick.

The log level can also be set via the `RUST_LOG` environment variable, which takes precedence over the `--log-level` argument when set. Supports fine-grained filtering (e.g., `RUST_LOG=bilbycast_edge=debug,tower_http=info`).

**Examples:**

```bash
# Use a specific config file
bilbycast-edge --config /etc/bilbycast/production.json

# Override port for containerized deployment
bilbycast-edge --config config.json --port 443 --bind 0.0.0.0

# Debug logging
bilbycast-edge --config config.json --log-level debug

# Fine-grained logging via environment
RUST_LOG=bilbycast_edge=debug,tower_http=info bilbycast-edge --config config.json
```

---

## Config Persistence Behavior

bilbycast-edge automatically persists configuration changes to disk when inputs, outputs, or flows are modified through the API. Operational config (including user parameters like SRT passphrases, RTSP credentials, RTMP keys) goes to `config.json`, infrastructure secrets go to `secrets.json`:

- **Create/Update/Delete input** (`POST/PUT/DELETE /api/v1/inputs[/{id}]`) -- Modifies the top-level `inputs` array and saves. An update to an input of a running flow is saved only once the flow has restarted on it; a refused one (409 / 500) is not saved.
- **Create/Update/Delete output** (`POST/PUT/DELETE /api/v1/outputs[/{id}]`) -- Modifies the top-level `outputs` array and saves.
- **Create flow** (`POST /api/v1/flows`) -- Appends the new flow and saves.
- **Update flow** (`PUT /api/v1/flows/{id}`) -- Replaces the flow in-place and saves.
- **Delete flow** (`DELETE /api/v1/flows/{id}`) -- Removes the flow and saves.
- **Add output** (`POST /api/v1/flows/{id}/outputs`) -- Assigns an existing output to the flow by ID and saves.
- **Remove output** (`DELETE /api/v1/flows/{id}/outputs/{oid}`) -- Unassigns the output from the flow and saves.
- **Replace config** (`PUT /api/v1/config`) -- Replaces the entire config and saves. An infrastructure secret the body leaves out — as `GET /api/v1/config` returns it — keeps the node's own value, within a block the body keeps (leaving out the `manager` block, a tunnel or an uplink removes its secrets with it); one the body names `null` is removed — except that a tunnel the body adds or changes is validated as on `POST /api/v1/tunnels`, so a relay tunnel left without its `tunnel_encryption_key`, or a direct one without its `tunnel_psk`, is refused 400. See [api-reference.md](api-reference.md#put-apiv1config).
- **Get config** (`GET /api/v1/config`) -- Returns the config with infrastructure secrets stripped. User parameters (passphrases, credentials, keys) are included in the response.

### Atomic writes

All config saves use an atomic write strategy: both `config.json` and `secrets.json` are written to temporary files (`.json.tmp`), then atomically renamed to the target paths. This prevents corruption if the process is interrupted during a write. A save that fails — a full disk part way through the write, or a rename that is refused — removes its temporary file rather than leaving it beside the file it never replaced. `secrets.json` is written with `0600` permissions (owner-only) on Unix.

### Default config

If the config file does not exist when bilbycast-edge starts, an empty default configuration is used:

```json
{
  "version": 2,
  "server": {
    "listen_addr": "127.0.0.1",
    "listen_addrs": ["127.0.0.1", "[::1]"],
    "listen_port": 8080
  },
  "inputs": [],
  "outputs": [],
  "flows": []
}
```

A fresh node is therefore reachable **only from the host itself** until you set
`server.listen_addrs` (or start it with `--bind-addrs 0.0.0.0,[::]`). That is
deliberate — see [Server Configuration](#server-configuration). It does not
affect managing the node: the manager link is an outbound WebSocket from the
edge.

### Reloading from disk

Use `POST /api/v1/config/reload` to re-read both `config.json` and `secrets.json` from disk. This is useful after manual edits or after deploying new config files via external tooling (e.g., Ansible, Chef).

---

## Common Configuration Scenarios

### Minimal: RTP receive and forward (no auth)

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "inputs": [
    {
      "id": "rtp-in",
      "name": "RTP Receive",
      "type": "rtp",
      "bind_addr": "0.0.0.0:5000"
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "out-1",
      "name": "Forwarded Output",
      "dest_addr": "192.168.1.50:5004"
    }
  ],
  "flows": [
    {
      "id": "passthrough",
      "name": "RTP Passthrough",
      "enabled": true,
      "input_ids": ["rtp-in"],
      "output_ids": ["out-1"]
    }
  ]
}
```

### Multicast receive with FEC and trust boundary filters

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "inputs": [
    {
      "id": "mcast-in",
      "name": "Multicast with FEC and Trust Boundary",
      "type": "rtp",
      "bind_addr": "239.1.1.1:5000",
      "interface_addr": "10.0.0.100",
      "fec_decode": {
        "columns": 8,
        "rows": 8
      },
      "allowed_sources": ["10.0.0.1"],
      "allowed_payload_types": [33],
      "max_bitrate_mbps": 50.0,
      "tr07_mode": true
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "local-out",
      "name": "Local Multicast Output",
      "dest_addr": "239.1.2.1:5004",
      "interface_addr": "10.0.0.100",
      "fec_encode": {
        "columns": 8,
        "rows": 8
      },
      "dscp": 46
    }
  ],
  "flows": [
    {
      "id": "multicast-feed",
      "name": "Multicast with FEC and Trust Boundary",
      "enabled": true,
      "input_ids": ["mcast-in"],
      "output_ids": ["local-out"]
    }
  ]
}
```

### SRT bidirectional with 2022-7 redundancy

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "inputs": [
    {
      "id": "srt-in",
      "name": "SRT Redundant Input",
      "type": "srt",
      "mode": "listener",
      "local_addr": "0.0.0.0:9000",
      "latency_ms": 500,
      "passphrase": "my-secure-passphrase-1234",
      "aes_key_len": 32,
      "redundancy": {
        "mode": "listener",
        "local_addr": "0.0.0.0:9001",
        "latency_ms": 500,
        "passphrase": "my-secure-passphrase-1234",
        "aes_key_len": 32
      }
    }
  ],
  "outputs": [
    {
      "type": "srt",
      "id": "srt-out",
      "name": "SRT Redundant Output",
      "mode": "caller",
      "local_addr": "0.0.0.0:0",
      "remote_addr": "203.0.113.10:9000",
      "latency_ms": 500,
      "passphrase": "output-passphrase-1234567",
      "aes_key_len": 32,
      "redundancy": {
        "mode": "caller",
        "local_addr": "0.0.0.0:0",
        "remote_addr": "203.0.113.11:9000",
        "latency_ms": 500,
        "passphrase": "output-passphrase-1234567",
        "aes_key_len": 32
      }
    }
  ],
  "flows": [
    {
      "id": "srt-redundant",
      "name": "SRT with Hitless Redundancy",
      "enabled": true,
      "input_ids": ["srt-in"],
      "output_ids": ["srt-out"]
    }
  ]
}
```

### Multi-output: RTP to SRT, RTMP, and HLS simultaneously

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "inputs": [
    {
      "id": "mcast-in",
      "name": "Multicast Source",
      "type": "rtp",
      "bind_addr": "239.1.1.1:5000",
      "interface_addr": "192.168.1.100"
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "local",
      "name": "Local Playout",
      "dest_addr": "192.168.1.50:5004"
    },
    {
      "type": "srt",
      "id": "remote-srt",
      "name": "Remote Site SRT",
      "mode": "caller",
      "local_addr": "0.0.0.0:0",
      "remote_addr": "203.0.113.10:9000",
      "latency_ms": 300
    },
    {
      "type": "rtmp",
      "id": "twitch",
      "name": "Twitch",
      "dest_url": "rtmp://live.twitch.tv/app",
      "stream_key": "live_xxxxxxxxxxxx"
    },
    {
      "type": "hls",
      "id": "youtube-hls",
      "name": "YouTube HLS",
      "ingest_url": "https://a.upload.youtube.com/http_upload_hls?cid=xxxx",
      "segment_duration_secs": 2.0
    }
  ],
  "flows": [
    {
      "id": "multi-output",
      "name": "Multi-Output Fan-Out",
      "enabled": true,
      "input_ids": ["mcast-in"],
      "output_ids": ["local", "remote-srt", "twitch", "youtube-hls"]
    }
  ]
}
```

### Full production config with TLS + auth + monitoring

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8443,
    "tls": {
      "cert_path": "/etc/bilbycast/cert.pem",
      "key_path": "/etc/bilbycast/key.pem"
    },
    "auth": {
      "enabled": true,
      "jwt_secret": "K7nXp2qR8vF3mBwYd0hL5jZ1tA6gCeHsN9uIoP4xWkQrJfMaVbDcEiGyTlUwSzO",
      "token_lifetime_secs": 3600,
      "public_metrics": true,
      "nmos_require_auth": true,
      "token_rate_limit_per_minute": 10,
      "clients": [
        {
          "client_id": "ops-admin",
          "client_secret": "admin-secret-change-me",
          "role": "admin"
        },
        {
          "client_id": "grafana",
          "client_secret": "grafana-read-secret",
          "role": "monitor"
        }
      ]
    }
  },
  "monitor": {
    "listen_addr": "0.0.0.0",
    "listen_port": 9090
  },
  "inputs": [
    {
      "id": "rtp-in",
      "name": "Main RTP Input",
      "type": "rtp",
      "bind_addr": "239.1.1.1:5000",
      "interface_addr": "10.0.0.100",
      "fec_decode": {
        "columns": 8,
        "rows": 8
      }
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "local-playout",
      "name": "Local Playout",
      "dest_addr": "10.0.0.50:5004",
      "dscp": 46
    },
    {
      "type": "srt",
      "id": "remote-site",
      "name": "Remote Site",
      "mode": "caller",
      "local_addr": "0.0.0.0:0",
      "remote_addr": "203.0.113.10:9000",
      "latency_ms": 500,
      "passphrase": "secure-transport-key-1234",
      "aes_key_len": 32
    }
  ],
  "flows": [
    {
      "id": "main-feed",
      "name": "Main Program Feed",
      "enabled": true,
      "input_ids": ["rtp-in"],
      "output_ids": ["local-playout", "remote-site"]
    }
  ]
}
```

### IPv6 multicast configuration

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "inputs": [
    {
      "id": "ipv6-in",
      "name": "IPv6 Multicast Input",
      "type": "rtp",
      "bind_addr": "[ff7e::1]:5000",
      "interface_addr": "::1"
    }
  ],
  "outputs": [
    {
      "type": "rtp",
      "id": "ipv6-out",
      "name": "IPv6 Output",
      "dest_addr": "[ff7e::2]:5004",
      "interface_addr": "::1"
    }
  ],
  "flows": [
    {
      "id": "ipv6-mcast",
      "name": "IPv6 Multicast Flow",
      "enabled": true,
      "input_ids": ["ipv6-in"],
      "output_ids": ["ipv6-out"]
    }
  ]
}
```

## SMPTE ST 2110

bilbycast-edge supports the broadcast-audio, broadcast-data, and
uncompressed-video subsets of SMPTE ST 2110:

- **Phase 1** (audio / data):
  - **ST 2110-30** — linear PCM L16/L24.
  - **ST 2110-31** — AES3 transparent for Dolby E and similar.
  - **ST 2110-40** — RFC 8331 ancillary data including SCTE-104,
    SMPTE 12M timecode, CEA-608/708 captions.
- **Phase 2** (uncompressed video):
  - **ST 2110-20** — RFC 4175 uncompressed video. Inputs decode from
    the wire and encode into H.264/HEVC MPEG-TS via an in-process
    encoder (`x264`/`x265`/`h264_nvenc`/`hevc_nvenc`/`h264_qsv`/`hevc_qsv`); outputs decode
    the flow's source TS and RFC 4175-packetize onto the wire. Pixel
    formats: **YCbCr-4:2:2 at 8-bit and 10-bit** (other formats are
    rejected by validation). Requires a `video-encoder-*` feature at
    build time for inputs; the `media-codecs` feature (default on)
    is enough for outputs.
  - **ST 2110-23** — a single uncompressed video essence split across
    N ST 2110-20 sub-streams. Partition modes: `two_sample_interleave`
    (2SI) and `sample_row`.
- **Deferred**: ST 2110-22 (JPEG XS) is not yet supported; integration
  is tracked under Phase 2 follow-up work.

PTP integration is best-effort and reads from an external `ptp4l`
daemon's management Unix socket — no PTP daemon ships in the edge. SMPTE
2022-7 Red/Blue dual-network operation is opt-in via the `redundancy`
block on each ST 2110 input/output. The full architecture and NIC list
live in [`docs/st2110.md`](st2110.md); the NMOS surface area
(IS-04/IS-05/IS-08, BCP-004, mDNS-SD) is documented in
[`docs/nmos.md`](nmos.md).

### Flow-level fields

| Field | Type | Required | Purpose |
|-------|------|----------|---------|
| `clock_domain` | u8 | No | IEEE 1588 PTP domain (0–127). Setting this on a flow makes the edge spawn a `PtpStateReporter` and surface lock state through `FlowStats.ptp_state`. |
| `flow_group_id` | string | No | Logical bundle id; multiple essence flows on a single edge can share a group so the manager treats them as one unit. |

Both fields are optional and backward-compatible — existing configs
deserialize unchanged.

### ST 2110-30 / -31 audio input

```json
{
  "id": "st2110-30-in",
  "name": "Studio A — stereo",
  "type": "st2110_30",
  "bind_addr": "239.0.0.10:5000",
  "interface_addr": "10.0.0.5",
  "sample_rate": 48000,
  "bit_depth": 24,
  "channels": 2,
  "packet_time_us": 1000,
  "payload_type": 97,
  "redundancy": {
    "addr": "239.1.0.10:5000",
    "interface_addr": "10.1.0.5"
  }
}
```

A flow referencing this input would set `clock_domain` and `flow_group_id` at the flow level:

```json
{
  "id": "studio-a-stereo",
  "name": "Studio A — stereo",
  "enabled": true,
  "clock_domain": 0,
  "input_ids": ["st2110-30-in"],
  "output_ids": []
}
```

`type: "st2110_31"` uses an identical struct — only the depacketizer
label changes. AES3 transparency preserves user bits, channel status,
validity, and parity.

### ST 2110-30 / -31 audio output

```json
{
  "type": "st2110_30",
  "id": "monitor-out",
  "name": "Loopback to monitor",
  "dest_addr": "239.2.0.10:5000",
  "interface_addr": "10.0.0.5",
  "dscp": 46,
  "sample_rate": 48000,
  "bit_depth": 24,
  "channels": 2,
  "packet_time_us": 1000,
  "payload_type": 97,
  "redundancy": {
    "addr": "239.3.0.10:5000",
    "interface_addr": "10.1.0.5"
  }
}
```

#### Optional `transcode` block

Every audio output (`st2110_30`, `st2110_31`, `rtp_audio`) accepts an
optional `transcode` field for per-output sample-rate / bit-depth /
channel-routing conversion. The transcoder runs lock-free between the
broadcast subscriber and the RTP send loop, and is invisible when
omitted (the existing byte-identical passthrough path runs unchanged).

```json
{
  "type": "st2110_30",
  "id": "monitoring-stereo",
  "name": "Surround → stereo monitor",
  "dest_addr": "239.2.0.10:5000",
  "sample_rate": 48000,
  "bit_depth": 24,
  "channels": 2,
  "packet_time_us": 1000,
  "payload_type": 97,
  "transcode": {
    "channels": 2,
    "channel_map_preset": "5_1_to_stereo_bs775"
  }
}
```

The full feature set, all six channel-routing presets, IS-08 hot
reload, validation rules, and worked use cases (monitoring downmix,
WAN contribution, talkback, third-party SRT decoder interop) live in
**[`audio-gateway.md`](audio-gateway.md)** — read that for the deep
dive.

### `rtp_audio` input/output (no PTP, generic PCM/RTP)

`rtp_audio` is wire-identical to ST 2110-30 but with no PTP requirement,
no NMOS `clock_domain` advertising, and a relaxed sample-rate set
(32 / 44.1 / 48 / 88.2 / 96 kHz). Use it for radio contribution feeds
over the public internet, talkback between studios that don't share a
PTP fabric, and ffmpeg / OBS / GStreamer interop.

Input definition in the top-level `inputs` array:

```json
{
  "id": "perth-receive-in",
  "name": "Sydney → Perth contribution receiver",
  "type": "rtp_audio",
  "bind_addr": "0.0.0.0:5004",
  "sample_rate": 48000,
  "bit_depth": 24,
  "channels": 2,
  "packet_time_us": 4000,
  "payload_type": 97
}
```

Output definition in the top-level `outputs` array:

```json
{
  "type": "st2110_30",
  "id": "perth-monitor",
  "name": "Perth monitor multicast",
  "dest_addr": "239.20.0.10:5004",
  "sample_rate": 44100,
  "bit_depth": 16,
  "channels": 2,
  "packet_time_us": 1000,
  "payload_type": 97,
  "transcode": {
    "sample_rate": 44100,
    "bit_depth": 16,
    "channels": 2
  }
}
```

Flow wiring them together:

```json
{
  "id": "perth-receive",
  "name": "Sydney → Perth contribution",
  "input_ids": ["perth-receive-in"],
  "output_ids": ["perth-monitor"]
}
```

`rtp_audio` outputs share the `transcode` block exactly with ST 2110-30
outputs and additionally support `transport_mode: "audio_302m"` to
emit SMPTE 302M LPCM in MPEG-TS wrapped as RFC 2250 RTP/MP2T
(payload type 33).

### SMPTE 302M LPCM in MPEG-TS over SRT / UDP / RTP-MP2T

SRT, UDP, and `rtp_audio` outputs accept an optional
`transport_mode: "audio_302m"` field. When set (and the upstream input
is an audio essence), Bilbycast runs the per-output transcode + 302M
packetizer + TsMuxer pipeline and emits 7×188-byte MPEG-TS chunks
over the chosen transport. This is the standard broadcast contribution
format for lossless audio, interoperable with `ffmpeg -c:a s302m`,
`srt-live-transmit`, and broadcast hardware decoders that consume
SMPTE 302M LPCM in MPEG-TS.

Example: send a stereo AES67 feed to a third-party SRT decoder as 302M:

```json
{
  "type": "srt",
  "id": "playout-feed",
  "name": "Studio → playout decoder",
  "mode": "caller",
  "local_addr": "0.0.0.0:0",
  "remote_addr": "playout-decoder.example.com:9000",
  "latency_ms": 200,
  "transport_mode": "audio_302m"
}
```

The `audio_302m` mode is mutually exclusive with `packet_filter` (FEC),
`program_number`, and SMPTE 2022-7 redundancy on SRT — the validator
rejects all three combinations at config load time. See
[`audio-gateway.md`](audio-gateway.md) for the full pipeline,
constraint rationale, and the four runnable interop test scripts in
`testbed/audio-tests/302m-interop/`.

### ST 2110-40 ancillary input/output

Input in the top-level `inputs` array:

```json
{
  "id": "anc-in",
  "name": "ANC input (timecode + SCTE-104)",
  "type": "st2110_40",
  "bind_addr": "239.0.0.20:5000",
  "interface_addr": "10.0.0.5",
  "payload_type": 100
}
```

Output in the top-level `outputs` array:

```json
{
  "type": "st2110_40",
  "id": "anc-out",
  "name": "ANC loopback",
  "dest_addr": "239.2.0.20:5000",
  "dscp": 46,
  "payload_type": 100
}
```

Flow:

```json
{
  "id": "anc-flow",
  "name": "ANC (timecode + SCTE-104)",
  "enabled": true,
  "clock_domain": 0,
  "input_ids": ["anc-in"],
  "output_ids": ["anc-out"]
}
```

### ST 2110-20 uncompressed video input

Mandatory `video_encode` block — the ingress pipeline depacketizes RFC
4175, pushes raw frames into a blocking worker that feeds the encoder,
then muxes the H.264/HEVC output into MPEG-TS for the flow.

```json
{
  "id": "stadium-cam-in",
  "name": "Stadium camera (uncompressed 1080p60)",
  "type": "st2110_20",
  "bind_addr": "239.0.0.30:5000",
  "interface_addr": "10.0.0.5",
  "width": 1920,
  "height": 1080,
  "frame_rate_num": 60,
  "frame_rate_den": 1,
  "pixel_format": "yuv422_10bit",
  "payload_type": 96,
  "video_encode": {
    "codec": "x264",
    "bitrate_kbps": 15000,
    "preset": "veryfast",
    "profile": "high"
  },
  "redundancy": {
    "addr": "239.1.0.30:5000",
    "interface_addr": "10.1.0.5"
  }
}
```

### ST 2110-20 uncompressed video output

```json
{
  "type": "st2110_20",
  "id": "monitor-uncompressed",
  "name": "Uncompressed monitor feed",
  "dest_addr": "239.2.0.30:5000",
  "interface_addr": "10.0.0.5",
  "width": 1920,
  "height": 1080,
  "frame_rate_num": 60,
  "frame_rate_den": 1,
  "pixel_format": "yuv422_10bit",
  "payload_type": 96,
  "dscp": 46,
  "payload_budget": 1428
}
```

The output decodes the flow's source H.264/HEVC TS in an in-process
blocking worker (`VideoDecoder` → `VideoScaler` → pgroup pack), then
RFC 4175-packetizes onto the wire (Red + optional Blue). `payload_budget`
is the per-datagram byte budget for RTP payload (defaults to `1428`
which is safe for 1500-byte MTU; raise for jumbo frames). No
`video_encode` block is allowed on the output — the decode step is
implicit.

### ST 2110-23 multi-stream video

ST 2110-23 binds N ST 2110-20 receivers/senders that carry partitions
of one video essence. The reassembler / partitioner lives in
[`src/engine/st2110/video.rs`](../src/engine/st2110/video.rs).

Input:

```json
{
  "id": "uhd-multi-in",
  "name": "UHDTV1 (4 sub-streams, 2SI)",
  "type": "st2110_23",
  "partition_mode": "two_sample_interleave",
  "width": 3840,
  "height": 2160,
  "frame_rate_num": 60,
  "frame_rate_den": 1,
  "pixel_format": "yuv422_10bit",
  "sub_streams": [
    { "bind_addr": "239.0.0.40:5000", "payload_type": 96 },
    { "bind_addr": "239.0.0.41:5000", "payload_type": 96 },
    { "bind_addr": "239.0.0.42:5000", "payload_type": 96 },
    { "bind_addr": "239.0.0.43:5000", "payload_type": 96 }
  ],
  "video_encode": {
    "codec": "hevc_nvenc",
    "bitrate_kbps": 40000
  }
}
```

Output:

```json
{
  "type": "st2110_23",
  "id": "uhd-multi-out",
  "name": "UHDTV1 sender (4 × 2SI)",
  "partition_mode": "two_sample_interleave",
  "width": 3840,
  "height": 2160,
  "frame_rate_num": 60,
  "frame_rate_den": 1,
  "pixel_format": "yuv422_10bit",
  "sub_streams": [
    { "dest_addr": "239.2.0.40:5000" },
    { "dest_addr": "239.2.0.41:5000" },
    { "dest_addr": "239.2.0.42:5000" },
    { "dest_addr": "239.2.0.43:5000" }
  ],
  "dscp": 46,
  "payload_budget": 1428
}
```

Each sub-stream accepts its own `redundancy` block for independent
2022-7 Red/Blue duplication.

### Validation limits

| Field | Allowed values |
|-------|----------------|
| `sample_rate` (ST 2110-30/-31 wire) | `48000`, `96000` |
| `bit_depth` (ST 2110-30 wire) | `16`, `24` |
| `bit_depth` (ST 2110-31 wire, AES3) | `24` |
| `channels` | `1`, `2`, `4`, `8`, `16` |
| `packet_time_us` | `125`, `250`, `333`, `500`, `1000`, `4000` |
| `payload_type` | `96`–`127` |
| `clock_domain` | `0`–`127` |
| `dscp` | `0`–`63` (default `46` / EF) |
| ST 2110-20/-23 `pixel_format` | `"yuv422_8bit"`, `"yuv422_10bit"` |
| ST 2110-20/-23 `width` / `height` | `64`–`8192`, even |
| ST 2110-20/-23 `frame_rate` | `1`–`240` fps (num/den) |
| ST 2110-20/-23 `payload_budget` | `512`–`8952` bytes |
| ST 2110-23 `sub_streams` length | `2`–`16` |
| ST 2110-23 `partition_mode` | `"two_sample_interleave"`, `"sample_row"` |
| `rtp_audio.sample_rate` | `32000`, `44100`, `48000`, `88200`, `96000` |
| `rtp_audio.bit_depth` | `16`, `24` |
| `transcode.sample_rate` | `32000`, `44100`, `48000`, `88200`, `96000` |
| `transcode.bit_depth` | `16`, `20`, `24` |
| `transcode.channels` | `1`..=`16` |
| SRT/UDP/`rtp_audio` `transport_mode` | `"ts"` (default — UDP/SRT), `"rtp"` (default — `rtp_audio`), `"audio_302m"` |

ST 2110-20/-23 inputs **require** a `video_encode` block — the config
is rejected otherwise — because ingress is always a pixel-to-compressed
conversion. ST 2110-20/-23 outputs reject `video_encode` entirely
because the decode step is implicit. Encoder backends obey the same
Cargo-feature opt-in gate as existing `video_encode` outputs: the
default `cargo build` has no software video encoders, so it accepts
the config but the encode worker logs an error and drops frames at
runtime. The `*-linux-full` release binary (built with the
`video-encoders-full` composite) has all three encoders compiled in.

When `transport_mode == "audio_302m"`:

- SRT output rejects `packet_filter`, `program_number`, and `redundancy`
- UDP output rejects `program_number`
- The upstream input must be an audio essence (`st2110_30`, `st2110_31`,
  or `rtp_audio`); other input types fall back to passthrough TS with a
  warning

Combining `allowed_sources` with `redundancy` is rejected by validation
because the merger path doesn't expose per-packet `src` and we won't
silently bypass the source filter on the dual-leg path.

### Flow groups (essence bundles)

A flow group binds multiple per-essence flows into a single logical unit
sharing a PTP `clock_domain`. The schema lives at the top level of the
config:

```json
{
  "version": 2,
  "server": { "...": "..." },
  "inputs": [ "..." ],
  "outputs": [ "..." ],
  "flow_groups": [
    {
      "id": "studio-a-program",
      "name": "Studio A program",
      "clock_domain": 0,
      "flow_ids": ["studio-a-stereo", "anc-flow"]
    }
  ],
  "flows": [ "..." ]
}
```

Each flow named in `flow_ids` must exist elsewhere in the same config.
The manager UI renders flow groups as visual containers in the topology
view (deferred — see `docs/st2110.md`).

### WAN bridge (ST 2110 → SRT)

A flow with a ST 2110-30/-31/-40 input and an SRT output passes RTP
packets through the broadcast channel unchanged, so the WAN bridge mode
is just a normal flow definition — no special configuration needed.
Receivers on the far side rebuild the multicast group from the RTP
stream.


## Content Analysis (in-depth)

Per-flow opt-in to richer transport / audio / video analysis on top
of the always-on TR-101290 + media_analysis + thumbnails layer. Three
independent tiers:

- **Lite** — compressed-domain only (<1 % CPU / core). GOP cadence
  (IDR count + interval), full SPS/VUI signalling decode (aspect
  ratio with SAR→DAR math, colour primaries / transfer / matrix /
  range, HDR family, MaxFALL / MaxCLL, AFD), SMPTE timecode via
  `pic_timing` SEI, CEA-608 / 708 caption presence, SCTE-35 cue
  decode (splice_insert + time_signal PTS), Media Delivery Index
  (RFC 4445 — NDF from IAT spread, MLR from TS CC discontinuities).
- **Audio Full** — decoded-audio EBU R128 loudness (M / S / I +
  LRA), true peak (dBTP), hard-mute, clipping, silence per PID
  (~5–10 % CPU / core). Three ingress paths:
  - **MPEG-TS / AAC** (`stream_type = 0x0F` / `0x11`): ADTS framing
    + fdk-aac decode → R128.
  - **PCM-RTP** (ST 2110-30 PM/AM L16/L24, generic RtpAudio):
    direct interleaved-sample unpack → R128. No decoder needed; the
    cleanest signal path because the wire is already linear PCM.
  - **AES3 over RTP** (ST 2110-31): 32-bit subframe extraction
    (24-bit audio bits 27..4) → R128.

  All three paths share the same per-flow state machine + event
  emission and produce the same wire shape (`audio_pids[]`). The
  snapshot's top-level `ingress` field reports `"ts"` / `"pcm"` /
  `"aes3"` so the manager UI can label the ingest mode. MP2 / AC-3 /
  E-AC-3 PIDs inside MPEG-TS now decode in-process via the FFmpeg
  audio bridge (`media-codecs` feature, default on) and run the
  full R128 / true-peak / mute / clip pipeline alongside AAC; their
  snapshot reports `codec_decoded: true`.
- **Video Full** — YUV pixel-domain metrics on decoded frames
  (~10–25 % CPU / core): YUV-SAD freeze against the previous frame,
  3×3 Laplacian-variance blur, 8×8 boundary-gradient blockiness
  (Wang / Sheikh style), letterbox / pillarbox row / column
  detection, SMPTE-bars column-uniformity heuristic, and a
  freeze + mid-brightness slate flag. Decode runs under
  `tokio::task::block_in_place` via
  [`video_engine::VideoDecoder`] (H.264 / H.265 only).

All tiers are broadcast subscribers — **they cannot add jitter or
backpressure to the data path.** Dropping a tier off mid-flight
cancels its task within one packet.

### Schema

```json
{
  "flows": [
    {
      "id": "remote-monitor-1",
      "name": "Remote monitor flow",
      "input_ids": ["srt-ingest"],
      "output_ids": [],
      "content_analysis": {
        "lite": true,
        "audio_full": false,
        "video_full": false,
        "video_full_hz": null
      }
    }
  ]
}
```

| Field | Default | Notes |
|---|---|---|
| `lite` | `true` | Cheap compressed-domain checks. TS-input only — no-op on PCM / ANC / WebRTC inputs. |
| `audio_full` | `false` | Opt-in, moderate CPU. PMT-announced audio PIDs only. |
| `video_full` | `false` | Opt-in, heavy CPU. PMT-announced video PIDs only. |
| `video_full_hz` | `null` (= 1.0) | Override the Video Full sample rate. Clamped to `(0.0, 30.0]`. Values above 5 Hz scale CPU proportionally. |

Omitting `content_analysis` is equivalent to `{ "lite": true,
"audio_full": false, "video_full": false }` — legacy flows get Lite
analysis automatically when the active input is TS-carrying.

### Monitor-only / triage deployment

A flow with `input_ids: [...]`, `output_ids: []`, and the
content-analysis tiers you care about on is a **monitor-only flow**
— the edge ingests, runs TR-101290 + content analysis, publishes
stats / events / thumbnails to the manager, and produces zero egress
traffic. This is the recommended shape when deploying a remote-site
edge purely for broadcast-engineer triage.

### Events

See [`events-and-alarms.md`](events-and-alarms.md#content-analysis-events)
for the full list of categories (`content_analysis_scte35_pid`,
`content_analysis_scte35_cue`, `content_analysis_caption_lost`,
`content_analysis_mdi_above_threshold`,
`content_analysis_audio_silent`, `content_analysis_video_freeze`).
Each event carries a structured `details.error_code` matching its
category.

### Metrics / wire shape

See [`metrics.md`](metrics.md#content-analysis-metrics-phase-1-3)
for the full `FlowStats.content_analysis` JSON shape the manager
dashboards consume.


## Replay (recording + playback)

Phase 1 of the in-edge replay server. Gated by the `replay` Cargo
feature (default on). Two surfaces: a `recording` flow attribute that
captures the flow's broadcast channel to disk continuously, and a
`replay` input type that pumps a previously-recorded clip back onto a
flow's broadcast channel paced by PCR.

### Storage root

Resolved at runtime, in order:

1. `BILBYCAST_REPLAY_DIR` env var (operator override)
2. `$XDG_DATA_HOME/bilbycast/replay/`
3. `$HOME/.bilbycast/replay/`
4. `./replay/`

Each recording lives at `<replay_root>/<recording_id>/` (defaults to
the flow id; override via `RecordingConfig.storage_id`):

```
000000.ts  000001.ts  ...  NNNNNN.ts
recording.json   ← schema_version, recording_id, created_at_unix, segment_seconds, current_segment_id
                   (+ anchor_wall_us / anchor_pts_90khz once the first index entry lands, and
                    recent_wall_us / recent_pts_90khz re-sampled every 60 s while the writer runs)
index.bin        ← timecode → byte-offset (24 B / IDR)
clips.json       ← named (in_pts, out_pts) ranges
.tmp/            ← in-flight segment writes; atomic rename on roll
```

### Recording (flow attribute)

```json
"flows": [{
  "id": "record-flow",
  "name": "Record live SRT to disk",
  "enabled": true,
  "input_ids": ["live-srt-in"],
  "output_ids": [],
  "recording": {
    "enabled": true,
    "storage_id": "record-flow",
    "segment_seconds": 10,
    "retention_seconds": 86400,
    "max_bytes": 53687091200,
    "pre_buffer_seconds": null,
    "filmstrip_seconds": null
  }
}]
```

| Field | Default | Notes |
|---|---|---|
| `enabled` | `true` | When `false` the configuration is kept but no writer is spawned at all (`engine::flow` filters on it before `spawn_writer`), so `start_recording` / `stop_recording` — and therefore a routine's `start_recording` action — answer `replay_recording_not_active` ("has no recording configured"). To arm later from a routine keep `enabled: true`: with no `pre_buffer_seconds` the writer starts `Armed` at flow start and records until a `stop_recording`, after which the task stays alive in `Idle` and `start_recording` re-arms it; or set `pre_buffer_seconds` so the writer starts in pre-buffer mode and `start_recording` opens the session with the pre-roll as its head. The toggle is read at flow start: changing it on a running flow restarts the flow (`flow_fields_requiring_restart`) |
| `storage_id` | `null` (= flow id) | Subdirectory under the replay root. ASCII alphanumerics plus `_` and `-` only, 1–64 chars — narrower than a media filename: no `.` and no space. When unset the flow id is used as the directory name, checked only for being a single path component: a flow id that contains `/` or `\`, or is `.` / `..`, is refused at validation (config load and `configure_recording` alike), so such a flow must set `storage_id` explicitly — while a dotted flow id such as `stadium.cam1` is still accepted as the default directory, even though an explicit `storage_id` may not contain a `.`. One recording per running flow: a flow whose recording resolves to a directory another running flow's recorder is writing in is not recorded if that flow is still writing in it 30 s later, and raises `recording_start_failed` with `replay_recording_in_use` — a recording moved from one flow to another by one push is handed over, in whichever order the push restarts the two |
| `segment_seconds` | `10` | Wall-clock segment roll cadence. Range `[2, 60]` |
| `retention_seconds` | `86400` (24h) | Oldest-first prune by mtime. `0` = unlimited |
| `max_bytes` | `53687091200` (50 GiB) | Oldest-first prune by total size. `0` = unlimited (still subject to disk) |
| `pre_buffer_seconds` | `null` | When set, the writer auto-arms in `PreBuffer` mode and rolls segments to disk with retention pinned at this value, so an operator pressing Start later picks up the last `N` seconds of pre-roll. `null` = no pre-buffer (writer starts in `Armed` mode the moment it spawns). Range `[1, 300]` when set. `RecordingStats.armed` stays `false` while in pre-buffer so the manager UI distinguishes pre-roll from a live recording session |
| `filmstrip_seconds` | `null` (= off) | Filmstrip-thumbnail cadence in seconds. When set, a sibling drop-on-lag broadcast subscriber decodes one frame every `N` seconds and writes a 160-px-wide JPEG to `<recording_dir>/thumbs/<pts_90khz>.jpg` (staged in `.tmp/` and renamed, so a SIGKILL leaves no half-file), which the manager `/replay` page renders as the scrubber strip. Range `[1, 30]`. Independent of the live `FlowConfig.thumbnail` boolean — that one goes to the manager over WS, this one goes to disk. The `replay-filmstrip` capability is advertised by any `replay` build whether or not this field is set, and nothing in the manager actually tests it: the flow form shows this field on the plain `replay` bit (with the rest of the Recording sub-section), and the `/replay` page fetches `…/replay/filmstrip` unconditionally, dropping back to a strip-less timeline only when the manager reports `supported: false` after an `unknown_action` ack from an edge that predates the `list_filmstrip` command |

The writer is a sibling subscriber on the flow's broadcast channel —
drop-on-lag with a Critical `replay_writer_lagged` event mirrors the
slow-consumer pattern in `engine::output_udp`. Disk I/O lives behind
a queue bounded at 32 MiB to a dedicated writer task, which hands each
finished segment to a closer task that fsyncs and renames them in order;
the broadcast subscriber never blocks on `write_all`. See
[`replay.md`](replay.md#architecture).

### Replay (input type)

```json
"inputs": [{
  "id": "replay-in",
  "name": "Replay (clip playback)",
  "type": "replay",
  "recording_id": "record-flow",
  "clip_id": null,
  "start_paused": true,
  "loop_playback": false
}]
```

| Field | Default | Notes |
|---|---|---|
| `recording_id` | (required) | The on-disk recording to read from |
| `clip_id` | `null` | Optional — when set, only that clip's `[in_pts, out_pts]` range plays. Otherwise the whole recording is available |
| `start_paused` | `true` | When `true`, the input idles on flow start until a `play_clip` command starts playback (`cue_clip` only pre-loads a clip and leaves the input paused). When `false`, playback begins immediately at the configured `clip_id` start or the beginning of the recording |
| `loop_playback` | `false` | When `true`, restart at the beginning on EOF |
| `passthrough_clock` | `false` | Opt out of muxer-mode PCR + PES PTS/DTS regeneration on the replayed TS — see [RTP Input](#rtp-input) |

Playback runs forward only — there is no reverse — but not only at
1.0×: `play_clip` and `set_speed` take a `speed` in `(0, 1.0]` for slow
motion, with PCR and PES PTS/DTS rewritten so the receiver's clock
still advances at wall-clock rate (`set_speed` re-anchors on the next
PCR so the change is continuous; 1.0× keeps the zero-rewrite fast
path). An out-of-range value is refused with the message
`replay_invalid_speed` — that is also the `command_ack.error_code` on
`set_speed`, but on `play_clip` every refusal (invalid speed, or a
`start_at_unix_ms` more than 5 s in the future, `replay_invalid_start_at`)
is coded `replay_clip_not_found`. `step_frame { direction: "backward" }`
re-seeks to the last IDR before the current position and pauses;
`direction: "forward"` (the default) emits the packets up to the next
video PES start as one bundle but then leaves the input playing at the
current speed — the pause after a forward step that the code comments
describe is not implemented. All of `cue_clip` / `play_clip` /
`stop_playback` / `scrub_playback` / `set_speed` / `step_frame` are WS
actions addressed by `flow_id` and routed through the command channel
of the flow's *active* replay input (`replay_no_playback_input` if the
active input is not one); `mark_in` / `mark_out` address the flow's
recording writer instead (`replay_recording_not_active` when it has
none). The manager shows the speed presets and the
`,` / `.` step buttons only when the node advertises the `replay-v2`
capability (without it the `,` / `.` hotkeys and touch buttons fall
back to a 33 ms `scrub_playback` seek), and its `…/replay/speed`
proxy rejects an out-of-range speed with HTTP 400 before forwarding.

### Events

See [`events-and-alarms.md`](events-and-alarms.md#replay-server-events)
for the full list of `replay_event` values with their event codes
(`replay_writer_lagged`, `replay_disk_full`, `replay_recovery_alert`, …)
and of the `command_ack.error_code` codes (`replay_recording_not_active`,
`replay_no_playback_input`, `replay_clip_not_found`,
`replay_invalid_field`, `replay_invalid_range`, `replay_invalid_tag`, …).
`replay_recovery_alert` is the only restart-recovery code — the Warning
`spawn_writer` raises when it has cleaned `.tmp/` orphans, found
`recording.json` corrupt, or found a finalized segment on disk newer than
the one `recording.json` records
(`details.tmp_orphans_removed` / `.meta_corrupt` / `.next_segment_id`);
a short `index.bin` is aligned down to the last 24-byte boundary
silently and raises nothing.

### `recording_status` response shape

```jsonc
{
  "armed": false,
  "mode": "pre_buffer",         // Phase 2 / 1.5 — "armed" / "pre_buffer" / "idle"
  "recording_id": "record-flow",
  "current_pts_90khz": 8100000,
  "segments_written": 3,
  "bytes_written": 31457280,
  "segments_pruned": 0,
  "packets_dropped": 0,
  "index_entries": 6,
  "max_bytes": 53687091200,
  "replay_root_free_bytes": 102400000000,
  "replay_root_total_bytes": 256000000000
}
```

The `mode` field is additive — older edges omit it and the manager
falls back to `armed`-derived `Recording / Idle` state.

### Clip mutation: `update_clip` (Phase 2 / 1.5)

`update_clip` is the unified clip-mutation command — superset of the
legacy `rename_clip`, with `tags` and `in_pts_90khz` / `out_pts_90khz`
added. See [`replay.md`](replay.md#phase-2--15--clip-tags--update_clip)
for the wire shape and SMPTE-on-trim semantics.

### Metrics

Per-recording counters surfaced on the WS stats path:
`segments_written`, `bytes_written`, `segments_pruned`,
`packets_dropped`, `index_entries`, `current_pts_90khz`, `armed`,
`mode` (Phase 2 / 1.5). See
[`metrics.md`](metrics.md#replay-server-metrics).

## Capacity & resource budget

Every edge probes its hardware once at startup and advertises a
`resource_budget` block on `HealthPayload` so the manager UI can
render a per-node Resources card and a per-flow "Resource impact"
preview. The numbers are a deterministic *planning* score —
operators read live `system_resources.cpu_percent` for ground truth.

### What gets probed

- **Hardware encoders / decoders** — for each of `h264_nvenc`,
  `hevc_nvenc`, `h264_qsv`, `hevc_qsv`, `h264_videotoolbox`,
  `hevc_videotoolbox`, `h264_amf`, `hevc_amf` (and the corresponding
  hardware decoders), the edge calls FFmpeg's
  `avcodec_find_encoder_by_name` / `avcodec_find_decoder_by_name`. A
  non-NULL pointer means the codec was compiled into the vendored
  FFmpeg build. **It does NOT prove a session opens** — driver /
  hardware / runtime dependencies are still resolved at
  `avcodec_open2` time. Treat the result as "advertised, not
  guaranteed."
- **CPU info** — brand string + physical / logical core count from
  the existing `sysinfo` dependency, AVX class via
  `std::is_x86_feature_detected!` (`avx512f` → `avx2` → `sse4.2` →
  `none`; aarch64 reports `other`).
- **Software capacity estimate** — a rough mapping of `(physical
  cores, AVX class) → 720p30 x264 streams at broadcast crf28`.
  Conservative: `cores / 2 × avx_mult` where AVX-512 = ×1.3,
  AVX2 / Other = ×1.0, SSE4.2 = ×0.6, None = ×0.4. HEVC (x265) is
  half. AAC encode is ~200 streams per core (effectively unbounded).
  ±50 % accuracy.

### Live NVIDIA utilisation

Builds with the `hardware-monitor-nvml` Cargo feature additionally
poll NVIDIA NVML every 5 s for live NVENC engine %, NVDEC engine %,
and active session count on device 0. The dep is target-conditional
on Linux + Windows; macOS / BSD builds skip it cleanly. NVML init
failure (no driver / no GPU) is silent — the manager UI just hides
the live block.

There is no equivalent for QSV / VideoToolbox / AMF in the v1
surface. Static presence still reports correctly for those backends.

### Per-flow cost units

Each running flow contributes a deterministic unit count to the
node's budget. Numbers are anchored to the documented content_analysis
and transcode cost notes in this file and the root `CLAUDE.md`:

| Flow shape                              | Units |
|---|---|
| Passthrough flow (base)                 | 1     |
| Each `video_encode` output (HW backend) | 100   |
| Each `video_encode` output (SW)         | 500   |
| Each `audio_encode` output              | 5     |
| `content_analysis = lite`               | 2     |
| `content_analysis = audio_full`         | 20    |
| `content_analysis = video_full`         | 50    |
| `recording` (replay) enabled            | 5     |
| `thumbnail` (per generator @ 5 s)       | 3     |

ST 2110-20 / -23 outputs always incur the SW video-encode cost — the
RFC 4175 packetiser feeds an internal x264 / x265 pass.

Thumbnail cost scales two ways: with cadence (`thumbnail_interval_secs`,
work ∝ 1/interval → 15 units at 1 s, 3 at the 5 s default, 1 at 30 s) and
with the number of concurrent generators a flow runs — one flow-level
preview plus one per input. A 2-input flow at the default adds
`(1 + 2) × 3 = 9` units; a flow with thumbnails off or no inputs adds 0.

### Total budget capacity

`units_total = 1000 + 200 × physical_cores`. A 4-core box gets 1800
units; a 32-core EPYC gets 7400. The manager UI surfaces a
percentage utilisation against this total, amber at 80 %, red at
100 %. **No hard gate** — saving a flow that would push the node
over budget is a warning, not a refusal. Operators read the live
CPU% / NVML utilisation when the warning matters.

### Capability gate

The edge advertises `"resources"` in `HealthPayload.capabilities`
when the budget block is populated. The manager UI keys both the
per-node Resources card and the flow create/edit modal's
"Resource impact" tile off this string — older edges or builds
without the probe see no UI at all.
