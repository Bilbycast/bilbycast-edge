# BilbyCast Edge API Reference

Complete REST API reference for bilbycast-edge. The API server listens on the addresses and port configured in `server.listen_addrs` / `server.listen_addr` and `server.listen_port` (new installs default to loopback only — `127.0.0.1` + `[::1]` on port `8080`; expose on the LAN with `--bind-addrs 0.0.0.0,[::]` and enable `server.auth`).

Most successful responses use a standard envelope. The exceptions are `/api/v1/tunnels*`, the WHIP/WHEP routes and `/x-nmos/**`, plus the three public endpoints that serve their own shapes (`/health`, `/setup/status`, `/metrics`) — see [Error Codes](#error-codes):

```json
{
  "success": true,
  "data": { ... }
}
```

Most error responses use the same envelope without `data` — see [Error Codes](#error-codes) for the surfaces that do not:

```json
{
  "success": false,
  "error": "Human-readable error message"
}
```

---

## Table of Contents

- [Health](#health)
- [Setup Wizard](#setup-wizard)
- [Authentication](#authentication)
- [Inputs](#inputs)
- [Outputs](#outputs)
- [Flows](#flows)
- [Flow Actions](#flow-actions)
- [Flow Output Assignment](#flow-output-assignment)
- [Statistics](#statistics)
- [Configuration](#configuration)
- [PTP](#ptp)
- [Tunnels](#tunnels)
- [NMOS](#nmos)
- [Prometheus Metrics](#prometheus-metrics)
- [WebSocket](#websocket)
- [Error Codes](#error-codes)

---

## Health

### GET /health

Lightweight health check suitable for load balancers, orchestrators, and monitoring probes. This endpoint is always public (no authentication required).

**Response:**

```json
{
  "status": "ok",
  "version": "0.1.0",
  "uptime_secs": 3661,
  "active_flows": 2,
  "total_flows": 3,
  "manager": {
    "enabled": true,
    "connected": true,
    "reconnecting": false
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `status` | string | Always `"ok"` when the server is responsive |
| `version` | string | Application version from Cargo.toml |
| `uptime_secs` | integer | Seconds since the application started |
| `active_flows` | integer | Number of flows currently running |
| `total_flows` | integer | Total flows defined in configuration |
| `manager` | object | The edge's own view of its manager WebSocket link (always present) |
| `manager.enabled` | boolean | Whether a manager client is configured on this node at all. `false` means "unmanaged", not "disconnected" |
| `manager.connected` | boolean | `true` while an authenticated WS session to the manager is live |
| `manager.disconnected_secs` | integer | Seconds since the link went down. **Omitted** while connected and before the first successful connection — render its absence at boot as "connecting" |
| `manager.reconnecting` | boolean | `true` when a manager is enabled but the link is down; the client loop is retrying |

`status` reflects the edge's **own** health and stays `"ok"` while the manager link is down — a probe wired to `status` alone will never see a manager outage. Read the `manager` block for that.

**curl example:**

```bash
curl http://localhost:8080/health
```

---

## Setup Wizard

Browser-based initial provisioning for edge nodes deployed on COTS hardware. `GET /setup` and `GET /setup/status` are public (no authentication required); `POST /setup` additionally requires a setup-token Bearer credential unless the request arrives from loopback (see below). Access is controlled by the `setup_enabled` config flag (default: `true`). Once the node completes its first successful registration with a manager, the flag is automatically flipped to `false` and persisted to disk — subsequent requests to `/setup` return the "Setup Disabled" page.

### GET /setup

Serves the setup wizard HTML page. Returns the wizard form when `setup_enabled` is true, or a "Setup Disabled" page when false.

### GET /setup/status

Returns the current setup-relevant configuration as JSON for pre-filling the form. The `registration_token` is always `null` in responses — secrets are never exposed via this endpoint.

**Response:**

```json
{
  "listen_addr": "0.0.0.0,[::]",
  "listen_port": 8080,
  "manager_urls": [],
  "accept_self_signed_cert": false,
  "registration_token": null,
  "device_name": null,
  "setup_enabled": true
}
```

`manager_urls` is the node's ordered manager list — `[]` when no manager block is configured. `listen_addr` is the comma-separated join of `server.effective_listen_addrs()`, so it carries a single address only while `server.listen_addrs` is unset and falls back to `server.listen_addr`; a dual-stack node returns e.g. `"0.0.0.0,[::]"`.

### POST /setup

Validates and saves setup configuration. Returns 403 if `setup_enabled` is false.

**Auth:** requests whose TCP source address is loopback (`127.0.0.0/8` or `::1`) need no credential — an operator already on the box has authenticated by other means. Every other caller must send `Authorization: Bearer <setup_token>`, compared in constant time; a missing or wrong token is 401. The token is auto-generated on first boot, printed once to stdout, and re-printable with `bilbycast-edge --config <path> --print-setup-token`. It is cleared automatically on the node's first successful manager registration (which also flips `setup_enabled` to `false`). See [Securing the setup wizard](installation.md#securing-the-setup-wizard).

**Request body:**

```json
{
  "listen_addr": "0.0.0.0",
  "listen_port": 8080,
  "manager_urls": ["wss://manager.example.com:8443/ws/node"],
  "accept_self_signed_cert": false,
  "registration_token": "token-from-manager",
  "device_name": "Studio-A Encoder"
}
```

| Field | Type | Required | Constraints |
|-------|------|----------|-------------|
| `listen_addr` | `string` | No | API server bind address |
| `listen_port` | `u16` | No | 1-65535 |
| `manager_urls` | `array of string` | Yes | 1-16 entries after trimming and dropping empties; each must start with `wss://` and be at most 2048 chars. A single-instance deploy still sends a one-element array — there is no scalar `manager_url` alias |
| `accept_self_signed_cert` | `bool` | No | Default: false |
| `registration_token` | `string` | No | Max 4096 chars |
| `device_name` | `string` | No | Max 256 chars |

**Success response (200):**

```json
{
  "success": true,
  "message": "Configuration saved. Restart the bilbycast-edge service to apply the new settings."
}
```

**Error response (400/401/403/422/500):**

```json
{
  "success": false,
  "error": "Manager URL \"http://manager.example.com\" must start with wss:// (TLS required)"
}
```

| Status | Condition |
|--------|-----------|
| 400 | Empty `manager_urls`, more than 16 entries, an entry that is not `wss://` or exceeds 2048 chars, an over-long `registration_token` or `device_name`, `listen_port: 0`, or a full-config validation failure on the patched config |
| 401 | Non-loopback caller with a missing or wrong `Authorization: Bearer <setup_token>` |
| 403 | `setup_enabled` is false |
| 422 | Body does not deserialize into the payload — this is what a legacy scalar `"manager_url": "…"` produces, rejected by the JSON extractor before any of the friendly 400 messages can fire |
| 500 | Writing `config.json` / `secrets.json` failed. Note the config was already patched in memory at that point and is not rolled back |

---

## Authentication

### POST /oauth/token

OAuth 2.0 Client Credentials token endpoint. Always public (no Bearer token required). Returns a signed JWT that must be included as a Bearer token in subsequent requests to protected endpoints.

Accepts both `application/x-www-form-urlencoded` and `application/json` request bodies.

**Request body (JSON):**

```json
{
  "grant_type": "client_credentials",
  "client_id": "admin-client",
  "client_secret": "super-secret-admin-password-here"
}
```

**Request body (form-urlencoded):**

```
grant_type=client_credentials&client_id=admin-client&client_secret=super-secret-admin-password-here
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `grant_type` | string | Yes | Must be `"client_credentials"` |
| `client_id` | string | Yes | Registered client identifier |
| `client_secret` | string | Yes | Client secret |

**Success response (200):**

```json
{
  "access_token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJhZG1pbi1jbGllbnQiLCJyb2xlIjoiYWRtaW4iLCJpYXQiOjE3MDk4MjAwMDAsImV4cCI6MTcwOTgyMzYwMCwiaXNzIjoiYmlsYnljYXN0LWVkZ2UifQ.signature",
  "token_type": "bearer",
  "expires_in": 3600,
  "role": "admin"
}
```

| Field | Type | Description |
|-------|------|-------------|
| `access_token` | string | Signed HS256 JWT token |
| `token_type` | string | Always `"bearer"` |
| `expires_in` | integer | Token lifetime in seconds |
| `role` | string | Role granted: `"admin"` or `"monitor"` |

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Auth not enabled, unsupported grant_type, invalid credentials, unparseable body |
| 429 | Per-IP token rate limit exceeded. Reachable only while a limiter is active (auth enabled and `token_rate_limit_per_minute > 0` — see the [Endpoint Summary](#endpoint-summary) auth notes for the 10/min default). The response carries a `retry-after: 60` header and the body `{"success": false, "error": "rate limit exceeded, try again later"}`; treat it as a throttle to retry, not as a credential failure |

**curl examples:**

```bash
# JSON body
curl -X POST http://localhost:8080/oauth/token \
  -H "Content-Type: application/json" \
  -d '{"grant_type":"client_credentials","client_id":"admin-client","client_secret":"super-secret-admin-password-here"}'

# Form-urlencoded body
curl -X POST http://localhost:8080/oauth/token \
  -d "grant_type=client_credentials&client_id=admin-client&client_secret=super-secret-admin-password-here"
```

**JWT Claims structure:**

The returned JWT contains these claims:

| Claim | Type | Description |
|-------|------|-------------|
| `sub` | string | The `client_id` |
| `role` | string | `"admin"` or `"monitor"` |
| `iat` | integer | Issued-at timestamp (Unix epoch seconds) |
| `exp` | integer | Expiration timestamp (Unix epoch seconds) |
| `iss` | string | Always `"bilbycast-edge"` |

---

## Inputs

Inputs are **top-level, first-class entities**. They are created and managed independently of flows; a flow references inputs by ID via `input_ids`. An input may be unassigned, or assigned to exactly one flow at a time.

An input definition is an `InputDefinition`: `{ "id", "name", "active", "group"?, ... }` plus the protocol-specific `InputConfig` fields flattened in (enum-tagged by `"type"`, e.g. `"type": "srt"`). The `type` value is a free-form string; common values are `rtp`, `udp`, `srt`, `rist`, `rtmp`, `rtsp`, `webrtc`, `whep`, `rtp_audio`, `bonded`, `media_player`, `test_pattern`, `replay`, `sdi`, `st2110_20`, `st2110_23`, `st2110_30`, `st2110_31`, `st2110_40`, and (with the `mxl` feature) `mxl_video` / `mxl_audio` / `mxl_anc`. `mosaic` (multiviewer canvas) is the one variant compiled out of the schema entirely without the `multiviewer` feature; `sdi` and the `mxl_*` variants always parse and are gated at runtime instead. See the [Configuration Guide](configuration-guide.md) for each type's fields.

### GET /api/v1/inputs

List all top-level input definitions. **Auth:** any role. Returns a summary array — `{ id, name, input_type, assigned_flow }` per input (`assigned_flow` is `null` when unassigned).

### GET /api/v1/inputs/{input_id}

Retrieve a single input's full `InputDefinition`. **Auth:** any role. Returns 404 if not found.

### POST /api/v1/inputs

Create a new input definition. **Auth:** `admin`. Body is an `InputDefinition`. Validated and persisted. Returns 400 on validation failure — an `id` starting with `hitless:`, reserved for the Hitless mergers' PID-bus keys, included (`input_id_reserved`), and an input that a seq-aware Hitless slot already names as a leg (a flow can be created naming a leg not yet defined) but that would reach the PID bus without the upstream sequence number that slot merges on (`hitless_seq_aware_leg_unsequenced`, as on an update; until 2026-10-31 such an input was created and only the merger's run-time fallback to primary preference caught it) — 409 if the ID is already used by an input or an output.

### PUT /api/v1/inputs/{input_id}

Update an existing input. **Auth:** `admin`. The path `input_id` overrides the body `id`. If the input is assigned to a running flow, that flow is restarted on the edit — the same rebuild as the manager's `update_input` command — and the edit is saved only once the flow is running on it, the edited input's 600 ms bind window included. Returns 404 if not found, 400 on validation failure, **409** when the edit was refused and the flow is still running on the previous definition (the flow would not start on the edit — the edited input could not bind its port, say — or flow starts are gated by `resource_limits.critical_action: "gate_flows"`, in which case the flow is not touched), and **500** when the flow could be restarted on neither definition and is down. Nothing is saved on any of these. A bind failure of one of the flow's *other* inputs does not refuse the edit: it is a fault the flow already had, and it runs with it as before.

### DELETE /api/v1/inputs/{input_id}

Delete an input definition. **Auth:** `admin`. Returns 404 if not found; rejected if the input is still referenced by a flow (unassign it first).

---

## Outputs

Outputs are **top-level, first-class entities**, managed independently of flows; a flow references outputs by ID via `output_ids`. An output may be unassigned, or assigned to exactly one flow at a time.

An output definition is an `OutputConfig` enum, tagged by `"type"`, carrying its own `id` and `name`. The `type` value is a free-form string; common values are `rtp`, `udp`, `srt`, `rist`, `rtmp`, `hls`, `cmaf`, `webrtc`, `rtp_audio`, `bonded`, `display`, `sdi`, `st2110_20`, `st2110_23`, `st2110_30`, `st2110_31`, `st2110_40`, and (with the `mxl` feature) `mxl_video` / `mxl_audio` / `mxl_anc`. The `sdi` and `mxl_*` variants always parse; they are gated at runtime by the `sdi-decklink` / `mxl` features. See the [Configuration Guide](configuration-guide.md) for each type's fields.

### GET /api/v1/outputs

List all top-level output definitions. **Auth:** any role. Returns a summary array — `{ id, name, output_type, assigned_flow }` per output (`assigned_flow` is `null` when unassigned).

### GET /api/v1/outputs/{output_id}

Retrieve a single output's full `OutputConfig`. **Auth:** any role. Returns 404 if not found.

### POST /api/v1/outputs

Create a new output definition. **Auth:** `admin`. Body is an `OutputConfig` (`type` field selects the variant). Validated and persisted. Returns 400 on validation failure, 409 if the ID is already used by an output or an input.

```json
{
  "type": "srt",
  "id": "srt-backup",
  "name": "SRT Backup Output",
  "mode": "caller",
  "local_addr": "0.0.0.0:0",
  "remote_addr": "203.0.113.20:9000",
  "latency_ms": 300
}
```

### PUT /api/v1/outputs/{output_id}

Update an existing output. **Auth:** `admin`. The path `output_id` overrides the body `id`. If a running flow lists the output, the change is applied to that flow. The stored `active` flag stands whatever the body says, and the answer carries it: use `POST /api/v1/outputs/{output_id}/active` to change it. An edit to a passive output only persists, and activation later starts the edited definition. Returns 404 if not found, 400 on validation failure.

### DELETE /api/v1/outputs/{output_id}

Delete an output definition. **Auth:** `admin`. Returns 404 if not found; rejected if still referenced by a flow (unassign it first).

### POST /api/v1/outputs/{output_id}/active

Toggle an output between active (running task) and passive (persisted but not running). **Auth:** `admin`. If a running flow lists the output, the toggle is applied to that flow, with the definition as it stands in the config now, without restarting the flow. With no running flow listing it, only the flag changes and flow start honours it. The flag is persisted.

**Request body:**

```json
{ "active": false }
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `active` | `bool` | Yes | `true` starts the output task, `false` stops it |

Returns 404 if the output does not exist, and 500 if the engine refuses the start (this build does not carry the output type, or an MXL host's libmxl probe failed), with the flag left as it was. A socket failure answers success: an output opens its socket on its own task, after the answer, so a `bind_addr` port held by another process leaves the flag on with nothing sending. Posting `active: true` again retries the start.

---

## Flows

A flow connects one or more inputs to N outputs **by reference** (`input_ids` + `output_ids`). The referenced inputs and outputs must already exist as top-level definitions. At most one input is active (publishing) at a time.

### GET /api/v1/flows

List all configured flows. Returns a summary for each flow without full input/output details.

**Auth:** Requires valid JWT (any role: admin or monitor).

**Response (200):**

```json
{
  "success": true,
  "data": {
    "flows": [
      {
        "id": "main-feed",
        "name": "Main Program Feed",
        "enabled": true,
        "input_type": "rtp",
        "output_count": 3
      },
      {
        "id": "backup-srt",
        "name": "SRT Backup Path",
        "enabled": true,
        "input_type": "srt",
        "output_count": 1
      }
    ]
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `flows[].id` | string | Unique flow identifier |
| `flows[].name` | string | Human-readable display name |
| `flows[].enabled` | boolean | Whether the flow is enabled in config |
| `flows[].input_type` | string | Type of the flow's active input — a free-form string such as `"rtp"`, `"srt"`, `"rist"`, `"udp"`, `"media_player"`, etc. (see [Inputs](#inputs) for the common values) |
| `flows[].output_count` | integer | Number of configured outputs |

**curl example:**

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/flows
```

---

### GET /api/v1/flows/{flow_id}

Retrieve the full configuration of a single flow. A flow references its inputs and outputs **by ID** (`input_ids` / `output_ids`); the referenced definitions live in the top-level `inputs` / `outputs` arrays (see [Inputs](#inputs) and [Outputs](#outputs)).

**Auth:** Requires valid JWT (any role).

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow |

**Response (200):**

```json
{
  "success": true,
  "data": {
    "id": "main-feed",
    "name": "Main Program Feed",
    "enabled": true,
    "input_ids": ["rtp-in-1", "backup-srt"],
    "output_ids": ["rtp-out-1", "srt-out-1"]
  }
}
```

The returned object is the `FlowConfig`. `input_ids` is the ordered list of input definition IDs (at most one active at a time); `output_ids` is the list of output definition IDs assigned to the flow. To inspect an input's or output's full configuration, fetch it from `GET /api/v1/inputs/{id}` or `GET /api/v1/outputs/{id}`. Optional `FlowConfig` fields (e.g. `assembly`, `content_analysis`, `recording`, `master_clock`, `bandwidth_profile`, `thumbnail_program_number`) appear when set.

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found |

**curl example:**

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/flows/main-feed
```

---

### POST /api/v1/flows

Create a new flow. The flow is validated, persisted to the config file, and (if `enabled: true`) started immediately.

**Auth:** Requires `admin` role.

**Request body:**

A `FlowConfig` JSON object. The flow references **already-existing** top-level inputs and outputs by ID via `input_ids` / `output_ids` — create those first with `POST /api/v1/inputs` and `POST /api/v1/outputs`. Dangling references are rejected at create time. An enabled flow naming an input another enabled or running flow already holds is refused 400 ("input '…' is already assigned to another flow ('…')", as a whole config is), on this route and on `PUT /api/v1/flows/{flow_id}`, before anything starts or is saved; until 2026-10-31 both saved it, and the next load refused the config. A flow running while saved disabled (one `POST /api/v1/flows/{flow_id}/start` or the WS `create_flow` started) holds its inputs too.

```json
{
  "id": "new-flow",
  "name": "New Feed",
  "enabled": true,
  "input_ids": ["rtp-in-1"],
  "output_ids": ["out-1"]
}
```

> **MPTS inputs:** each output definition accepts an optional `program_number` field to down-select an MPTS input to a single program. `null` (default) passes the full MPTS through on TS-native outputs (UDP/RTP/SRT/HLS) or locks onto the lowest `program_number` in the PAT on re-muxing outputs (RTMP/WebRTC). See [configuration-guide.md — MPTS → SPTS filtering](configuration-guide.md#mpts--spts-filtering) for the full behaviour matrix. `FlowConfig` also accepts an optional `thumbnail_program_number` field that filters the buffered TS before generating the manager UI preview.

**Response (200):**

Returns the created flow configuration in the standard envelope.

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Validation failure (invalid addresses, empty ID/name, bad FEC params), or an `assembly` of a shape the edge refuses when written, the code in brackets at the end of the message: past what one TS packet of PAT or PMT holds — 42 programs, 33 streams a program (`pid_bus_psi_too_large`); a Hitless slot with an `essence` leg (`pid_bus_hitless_leg_not_pid`); a Switch slot with two legs on one input (`pid_bus_switch_legs_share_input`); a program whose `pcr_source` input only a Hitless leg reads (`pid_bus_pcr_source_unresolved`) |
| 409 | A flow with the same ID already exists |
| 500 | Failed to persist config to disk |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "id": "new-flow",
    "name": "New Feed",
    "enabled": true,
    "input_ids": ["rtp-in-1"],
    "output_ids": ["out-1"]
  }'
```

---

### PUT /api/v1/flows/{flow_id}

Replace an existing flow's configuration. The flow ID in the path takes precedence over the `id` field in the body. If the flow is running, it is stopped, updated, and restarted (if enabled).

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow to update |

**Request body:**

Full `FlowConfig` JSON (same structure as POST /api/v1/flows).

**Response (200):**

Returns the updated flow configuration.

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Validation failure, or an `assembly` that the update brings or changes in one of the four shapes `POST /api/v1/flows` refuses, a Switch slot with two legs on one input excepted where the flow already holds that slot with those legs. One the flow already holds, left as it is, is taken, so such a flow can be renamed or disabled without being fixed first; it is refused at its start (a Switch slot with two legs on one input starts, its first leg on the input alone going out) |
| 404 | Flow not found |
| 500 | Failed to persist config to disk |

**curl example:**

```bash
curl -X PUT http://localhost:8080/api/v1/flows/main-feed \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "id": "main-feed",
    "name": "Main Feed (Updated)",
    "enabled": true,
    "input_ids": ["rtp-in-1"],
    "output_ids": ["out-1"]
  }'
```

---

### DELETE /api/v1/flows/{flow_id}

Delete a flow. Stops the flow if running, removes it from configuration, and persists the change.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow to delete |

**Response (200):**

```json
{
  "success": true,
  "data": null
}
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found |
| 500 | Failed to persist config to disk |

**curl example:**

```bash
curl -X DELETE http://localhost:8080/api/v1/flows/old-flow \
  -H "Authorization: Bearer $TOKEN"
```

---

## Flow Actions

### POST /api/v1/flows/{flow_id}/start

Start a stopped flow. Reads the flow configuration and starts it in the engine, whatever its `enabled` says (the flow stays saved as it was). It is judged as running, so it is refused while another enabled or running flow holds one of its inputs; until 2026-10-31 nothing was checked and a second runtime of the input started.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow to start |

**Response (200):**

```json
{
  "success": true,
  "data": null
}
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Another enabled or running flow holds one of its inputs ("input '…' is already assigned to another flow ('…')") |
| 404 | Flow not found in configuration |
| 409 | Flow is already running |
| 500 | Engine failed to start the flow |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/start \
  -H "Authorization: Bearer $TOKEN"
```

---

### POST /api/v1/flows/{flow_id}/stop

Stop a running flow. The flow configuration is preserved; only the runtime instance is torn down. The flow can be restarted later.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow to stop |

**Response (200):**

```json
{
  "success": true,
  "data": null
}
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found in configuration |
| 409 | Flow is not currently running |
| 500 | Engine failed to stop the flow |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/stop \
  -H "Authorization: Bearer $TOKEN"
```

---

### POST /api/v1/flows/{flow_id}/restart

Restart a flow (stop + start). Destroys the running instance (if any) and creates a fresh one from the configuration as it stands once the old instance has gone, so a PID-bus plan swap saved while the restart runs is either the plan the flow restarts on or refused `pid_bus_assembly_swap_superseded`, never saved beside a flow running another plan (until 2026-10-31 the configuration was read before the stop). Useful for picking up config changes or recovering from transient errors. A flow missing from the configuration answers 404 and one that does not resolve 400, both before anything stops.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Unique identifier of the flow to restart |

**Response (200):**

```json
{
  "success": true,
  "data": null
}
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found in configuration |
| 500 | Engine failed to create the new flow instance |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/restart \
  -H "Authorization: Bearer $TOKEN"
```

---

### POST /api/v1/flows/{flow_id}/activate-input

Switch the active input on a multi-input flow. Marks the target input as active and all other inputs on the flow as passive. If the flow is running, the switch is applied to it first — via the engine's watch channel, no task restart, no reconnect gap — and the flags are saved only once it has switched, so a switch the running flow refuses saves nothing.

**Assembled flows (PID bus).** The switch is a Take: it moves every Switch slot with a leg on the input. The flow's assembler judges it first, and the request waits up to 3 s for its answer, holding the node's config lock meanwhile. It refuses the Take whole, nothing switched, where a slot the Take would move has a leg whose input's PMT gives it another codec than the slot's PMT names — `stream_type` byte for byte, so `0x03` and `0x04` MPEG audio count as two, and a DVB private ES (`0x06`) by its descriptors (`pid_bus_take_stream_type_mismatch`, 409); and with no answer in 3 s the Take is not made (`pid_bus_assembler_unresponsive`, 500; restart the flow). Each raises a Warning event of that code; the error text ends with the code in brackets. Up to 0.119.0 the flags were saved before the switch, the Take was queued without waiting, and a full queue dropped it with the flags saved.

A built-in **TS continuity fixer** ensures clean switching for downstream receivers: the new input's CCs pass through (a clean-break CC jump at the cut that receivers handle via packet-loss recovery; the fixer never rewrites a CC, so later loss stays visible), and the new input's cached PAT/PMT is injected immediately with a `version_number` drawn from a per-fixer monotonic counter that advances on every switch (not `cached_version + 1`). The monotonic stamp is what keeps receivers re-parsing the table every time — a naive `+1` scheme produced identical `version = 1` phantoms for inputs whose natural version was 0, and receivers (notably ffplay) then treated the second phantom as "already seen" and kept their audio decoder on the previous input's format. All packets (video, audio, data) are forwarded immediately. When the target input has `video_encode` (ingress transcoding), its libx264 / libx265 / NVENC encoder is asked to emit an IDR on the first post-switch frame so the receiver can decode immediately instead of waiting up to a full GOP for the next natural keyframe. If the operator switches to an input that has no source currently feeding it, the forwarder emits 250 ms-interval NULL-PID (0x1FFF) TS padding so downstream sockets and decoder state don't time out during the dead period (an SRT output, which keeps each packet's framing, carries it only once its media has gone out raw TS). **Fully format-agnostic — inputs can use different codecs, containers, and transports** (e.g., H.264 on one input, H.265 on another, JPEG XS on a third, uncompressed ST 2110 on a fourth). Works for any video, audio, or data format. For non-TS transports (raw ST 2110 RTP, `rtp_audio`, MXL audio) the fixer leaves the payload unchanged except for one bit: while a DI is pending (on any PID after a switch, on that PID after a source discontinuity), a 188-byte stride of the payload that happens to start 0x47 and parse as a PCR has its discontinuity-indicator bit set. Visible switch latency at the receiver is one to two frames for both passthrough and ingress-transcoded inputs.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Flow containing the inputs |

**Request body:**

```json
{
  "input_id": "backup-srt"
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `input_id` | string | Yes | ID of the input to activate. Must be a member of the flow's `input_ids`. |

**Response (200):**

```json
{
  "success": true,
  "data": { ... }
}
```

Returns the updated `FlowConfig`.

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Input is not a member of the flow |
| 404 | Flow not found |
| 409 | The assembler refused the Take, nothing switched: a Switch slot it would move has a leg of another codec on the input (`pid_bus_take_stream_type_mismatch`) |
| 500 | The running flow failed the switch otherwise — on an assembled flow, an assembler that did not answer within 3 s (`pid_bus_assembler_unresponsive`), nothing switched — or the config could not be saved |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/activate-input \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ "input_id": "backup-srt" }'
```

---

### PUT /api/v1/flows/{flow_id}/assembly

Hot-swap a flow's PID-bus assembly plan in place. **Auth:** `admin`. The body is a `FlowAssembly` JSON object (the same shape as `FlowConfig.assembly`). No-op if the incoming assembly is byte-equal to the current one; otherwise the assembly is validated, the Essence references resolved, each Hitless slot's merger kept (slot unchanged), replaced (slot changed) or stopped (slot dropped), the new plan pushed to the assembler, and the change persisted to `config.json`. Transitions across the passthrough ⇄ assembled boundary are rejected. Returns 404 if the flow is not found, 400 on validation failure (an assembly past 42 programs or 33 streams a program — the PAT and each PMT go out in one TS packet — carries `pid_bus_psi_too_large` in the message, and is refused before the running plan is touched; so are a Hitless slot with an `essence` leg, `pid_bus_hitless_leg_not_pid`, a Switch slot with two legs on one input the flow does not already hold so, `pid_bus_switch_legs_share_input`, and a `pcr_source` read only as a Hitless leg, `pid_bus_pcr_source_unresolved`), 500 when the flow's assembler does not take the plan, or put it on air, within 3 s (Warning `pid_bus_assembler_unresponsive`): a plan it did not take is not saved (`command_ack.error_code` `pid_bus_assembler_unresponsive` on the WS command), and re-sending it is a swap again, while one it took and did not put on air is saved (`pid_bus_assembly_unconfirmed`) — it goes on air when the assembler resumes, and re-sending the previous plan is a swap back; and 409 when the flow was restarted or stopped while the swap ran (`pid_bus_assembly_swap_superseded`): the swap is not saved, so `config.json` keeps the plan the flow runs. A client that closes the connection does not stop the swap: it runs to its end, with no answer to read.

This is the REST mirror of the manager's `update_flow_assembly` WS command.

---

## Flow Output Assignment

These endpoints assign / unassign an **already-existing** top-level output to a flow. To create the output itself, use [`POST /api/v1/outputs`](#post-apiv1outputs).

### POST /api/v1/flows/{flow_id}/outputs

Assign an existing output (by ID) to a flow. The output must already exist in the top-level `outputs` array. Its ID is appended to the flow's `output_ids` and persisted. If the flow is currently running, the output is hot-added without stopping the flow.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Flow to assign the output to |

**Request body:**

```json
{ "output_id": "srt-backup" }
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `output_id` | string | Yes | ID of an existing top-level output to assign |

**Response (200):**

```json
{ "success": true, "data": null }
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found, or the referenced output does not exist in the configuration |
| 409 | The output is already assigned to this flow or to another flow |
| 500 | Failed to persist config to disk |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/flows/main-feed/outputs \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ "output_id": "srt-backup" }'
```

---

### DELETE /api/v1/flows/{flow_id}/outputs/{output_id}

Unassign an output from a flow. The `output_id` is removed from the flow's `output_ids`; the output **definition itself remains** in the top-level `outputs` array (use `DELETE /api/v1/outputs/{output_id}` to delete it). If the flow is running, the output is hot-removed from the engine first, then the config is persisted.

**Auth:** Requires `admin` role.

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Flow containing the output |
| `output_id` | string | Output to unassign |

**Response (200):**

```json
{
  "success": true,
  "data": null
}
```

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found, or output not assigned to the flow |
| 500 | Failed to persist config to disk |

**curl example:**

```bash
curl -X DELETE http://localhost:8080/api/v1/flows/main-feed/outputs/srt-backup \
  -H "Authorization: Bearer $TOKEN"
```

---

## Statistics

### GET /api/v1/stats

Retrieve aggregated system-wide and per-flow statistics. Running flows include live counters; configured-but-stopped flows are included with zeroed counters.

**Auth:** Requires valid JWT (any role).

**Response (200):**

```json
{
  "success": true,
  "data": {
    "system": {
      "uptime_secs": 86400,
      "total_flows": 3,
      "active_flows": 2,
      "version": "0.1.0"
    },
    "flows": [
      {
        "flow_id": "main-feed",
        "flow_name": "Main Program Feed",
        "state": "Running",
        "health": "Healthy",
        "uptime_secs": 86350,
        "input": {
          "input_type": "udp",
          "state": "receiving",
          "packets_received": 15234567,
          "bytes_received": 20113628844,
          "bitrate_bps": 50000000,
          "packets_lost": 12,
          "packets_filtered": 0,
          "packets_recovered_fec": 8,
          "redundancy_switches": 0,
          "srt_stats": null,
          "srt_leg2_stats": null
        },
        "outputs": [
          {
            "output_id": "rtp-out-1",
            "output_name": "Local Playout",
            "output_type": "udp",
            "state": "active",
            "packets_sent": 15234555,
            "bytes_sent": 20113612680,
            "bitrate_bps": 50000000,
            "packets_dropped": 0,
            "fec_packets_sent": 3046911,
            "srt_stats": null,
            "srt_leg2_stats": null
          }
        ],
        "tr101290": {
          "ts_packets_analyzed": 106641969,
          "pat_count": 17280,
          "pmt_count": 17280,
          "sync_loss_count": 0,
          "sync_byte_errors": 0,
          "cc_errors": 0,
          "pat_errors": 0,
          "pmt_errors": 0,
          "pid_errors": 0,
          "tei_errors": 0,
          "crc_errors": 0,
          "pcr_discontinuity_errors": 0,
          "pcr_accuracy_errors": 0,
          "window_cc_errors": 0,
          "window_pat_errors": 0,
          "window_pmt_errors": 0,
          "window_pid_errors": 0,
          "window_tei_errors": 0,
          "window_crc_errors": 0,
          "window_pcr_discontinuity_errors": 0,
          "window_pcr_accuracy_errors": 0,
          "priority1_ok": true,
          "missing_continuous_pids": 0,
          "priority2_ok": true,
          "priority3_ok": true,
          "pts_errors": 0,
          "cat_errors": 0,
          "pcr_repetition_errors": 0,
          "nit_errors": 0,
          "si_repetition_errors": 0,
          "unreferenced_pid_errors": 0,
          "sdt_errors": 0,
          "eit_errors": 0,
          "rst_errors": 0,
          "tdt_errors": 0,
          "window_pts_errors": 0,
          "window_cat_errors": 0,
          "window_pcr_repetition_errors": 0,
          "window_nit_errors": 0,
          "window_si_repetition_errors": 0,
          "window_unreferenced_pid_errors": 0,
          "window_sdt_errors": 0,
          "window_eit_errors": 0,
          "window_rst_errors": 0,
          "window_tdt_errors": 0,
          "tr07_compliant": false
        },
        "media_analysis": {
          "protocol": "srt",
          "payload_format": "raw_ts",
          "fec": null,
          "redundancy": null,
          "program_count": 1,
          "programs": [
            {
              "program_number": 1,
              "pmt_pid": 4096,
              "video_streams": [
                {
                  "pid": 256,
                  "codec": "H.264/AVC",
                  "stream_type": 27,
                  "resolution": "1920x1080",
                  "frame_rate": 29.97,
                  "profile": "High",
                  "level": "4.0",
                  "bitrate_bps": 5000000
                }
              ],
              "audio_streams": [
                {
                  "pid": 257,
                  "codec": "AAC-LC",
                  "stream_type": 15,
                  "sample_rate_hz": 48000,
                  "channels": 2,
                  "language": "eng",
                  "bitrate_bps": 128000
                }
              ],
              "total_bitrate_bps": 5128000
            }
          ],
          "video_streams": [
            {
              "pid": 256,
              "codec": "H.264/AVC",
              "stream_type": 27,
              "resolution": "1920x1080",
              "frame_rate": 29.97,
              "profile": "High",
              "level": "4.0",
              "bitrate_bps": 5000000
            }
          ],
          "audio_streams": [
            {
              "pid": 257,
              "codec": "AAC-LC",
              "stream_type": 15,
              "sample_rate_hz": 48000,
              "channels": 2,
              "language": "eng",
              "bitrate_bps": 128000
            }
          ],
          "total_bitrate_bps": 5200000
        },
        "iat": {
          "min_us": 120.5,
          "max_us": 180.3,
          "avg_us": 142.7
        },
        "pdv_jitter_us": 15.2
      }
    ]
  }
}
```

**System stats fields:**

| Field | Type | Description |
|-------|------|-------------|
| `uptime_secs` | integer | Application uptime in seconds |
| `total_flows` | integer | Total configured flows |
| `active_flows` | integer | Currently running flows |
| `version` | string | Application version |

**Per-flow fields:**

| Field | Type | Description |
|-------|------|-------------|
| `flow_id` | string | Flow identifier |
| `flow_name` | string | Display name |
| `state` | string | `"Idle"`, `"Starting"`, `"Running"`, `"Error"`, or `"Stopped"` |
| `health` | string | `"Healthy"`, `"Warning"`, `"Error"`, or `"Critical"` (RP 2129 M6) |
| `uptime_secs` | integer | Seconds since the flow was started |
| `input` | object | Input leg statistics (see below) |
| `outputs` | array | Per-output statistics (see below) |
| `tr101290` | object/null | TR-101290 analysis (present when running) |
| `media_analysis` | object/null | Media content analysis — codec, resolution, frame rate, audio format, per-PID bitrate (present when running and `media_analysis` config is `true`). The `programs[]` array (new) contains one entry per MPEG-TS program with its own `video_streams`/`audio_streams` — use it for MPTS introspection. The top-level `video_streams`/`audio_streams` are kept for backward compatibility and contain the flat union across all programs. |
| `iat` | object/null | Inter-arrival time stats in microseconds |
| `pdv_jitter_us` | float/null | Packet delivery variation (jitter) in microseconds |
| `bandwidth_exceeded` | boolean | `true` if the flow's input bitrate currently exceeds the configured `bandwidth_limit`. Omitted when `false`. |
| `bandwidth_blocked` | boolean | `true` if the flow is currently gated (packets dropped) due to bandwidth limit enforcement. Omitted when `false`. |
| `bandwidth_limit_mbps` | float/null | Configured bandwidth limit in Mbps (for display). Absent if no limit configured. |
| `active_input_id` | string | ID of the input currently publishing to the flow's broadcast channel. Omitted when the flow has no inputs or is idle |
| `health_reasons` | array | Structured explanation of `health`: one entry per triggered condition, most-severe first, each `{ code, severity, detail }`. `health` equals the maximum `severity` across the entries, so badge and explanation always agree. **Omitted when empty** (a healthy flow) |
| `thumbnail` | object | Thumbnail-generation counters — `{ enabled, total_captured, capture_errors, has_thumbnail, alarm?, last_error? }` |
| `ptp_state` | object | PTP clock state — `{ lock_state, domain?, grandmaster_id?, offset_ns?, mean_path_delay_ns?, steps_removed?, last_update_ms? }`. Populated by ST 2110 flows whose `clock_domain` is set |
| `network_legs` | object | SMPTE 2022-7 Red/Blue per-leg counters — `{ red, blue, leg_switches }`, each leg carrying `packets_received` / `bytes_received` / `packets_forwarded` / `packets_duplicate`. Present only when the input has `redundancy` set |
| `essence_flows` | array | Per-essence breakdown when the flow is part of a multi-essence ST 2110 flow group — `{ flow_id, essence_type, label? }` per entry |
| `inputs_live` | array | Per-input liveness snapshot, one entry per configured input (including passive / non-switched ones) — `input_id`, `input_type`, `state`, byte/packet counters, endpoint fields, `signal_present` and `srt_recv_dropped` (that SRT input's too-late drops since it started — with the flow, or when it was added to it — on air or not; on a SMPTE 2022-7 SRT input, the share of what the pair lost that SRT dropped, rather than its legs' own drops, as under `packets_lost`; absent on non-SRT inputs, which do not measure them). This is what drives per-input "NO SIGNAL" rendering |
| `per_es` | array | Per-elementary-stream counters from the PID bus — `{ input_id, source_pid, out_pid?, stream_type, kind, packets, bytes, bitrate_bps, cc_errors, pcr_discontinuity_errors }`. Assembled flows only; passthrough flows use `media_analysis.program_bitrates` instead |
| `pcr_trust_flow` | object | Flow-wide PCR-accuracy rollup over the union of every output's drift reservoir — `samples`, `cumulative_samples`, `avg_us`, `p50_us`, `p95_us`, `p99_us`, `max_us`, `window_samples`, `window_p95_us`. `p99_us` is the number broadcast quality gate 4 reads; see [metrics.md](metrics.md) |
| `av_interleave_flow` | object | Flow-wide A/V **mux-interleave** rollup (worst-case p95 across outputs). Interleave bounds receiver buffering — it is not lip-sync |
| `av_skew` | object | Edge-added A/V skew (lip-sync error introduced by this edge's PTS-touching stages) on the active input's path — `{ skew_ms, worst_abs_ms, lipsync_trim_ms, mode }`. The PID pair lives on `av_interleave_flow`, not here |
| `content_analysis` | object | In-depth content analysis — `{ lite?, audio_full?, video_full? }`, each tier independently optional. Present when the flow enables `content_analysis` |
| `recording` | object | Replay-server recording snapshot — `armed`, `recording_id?`, `current_pts_90khz`, `segments_written`, `bytes_written`, `segments_pruned`, `packets_dropped`, `index_entries`, `last_write_unix_ms`, `mode?`. Requires a `recording` block and the `replay` feature |
| `master_clock` | object | Master-clock telemetry — `{ kind, locked, rate_offset_ppm, jitter_us, lipsync_offset_90k, configured_kind?, fallback_active, fallback_reason?, active_input_id?, rate_source? }`. Populated for every running flow (every flow has a master clock). `rate_source` names what last fed the source-PCR PLL — `sender_timestamp`, `pcr` or `none` — while the PLL is the clock and no fallback has fired (acquiring lock included), and is absent on every other kind and on a fallback rung; `configured_kind` is not a fallback signal (an `auto`, `sender_timestamp` or `contribution` flow always carries it), and `active_input_id` names the flow's active input whatever the kind except on an assembled flow with a `pcr_source`; see [metrics.md](metrics.md#master-clock-telemetry-flowstatsmaster_clock) |
| `assembly_health` | object | Assembly-slot liveness for PID-bus flows — `{ total_slots, stalled_slot_count, stalled_slots[], unsequenced_hitless_slots[]? }`, a slot counting as stalled after ≥ 5 s without an ES packet (10 s grace from flow start). `unsequenced_hitless_slots` — `{ program_number, out_pid, leg, input_id }` each, omitted when empty — lists the `seq_aware` Hitless slots whose merger fell back to primary preference because `leg` brought a packet with no upstream sequence number; an entry stays for as long as that merger runs, and holds the Warning `hitless_seq_aware_leg_unsequenced` in `health_reasons`. Absent on passthrough flows |

Every field from `active_input_id` down is `skip_serializing_if`-guarded: its **absence is normal**, not an error, and the JSON example above shows a plain passthrough flow with none of them set. `health_reasons` is skipped when the vector is empty; the rest are skipped when `None`.

**Input stats fields:**

| Field | Type | Description |
|-------|------|-------------|
| `input_type` | string | Free-form input type string — common values include `"rtp"`, `"udp"`, `"srt"`, `"rist"`, `"rtmp"`, `"rtsp"`, `"webrtc"`, `"whep"`, `"rtp_audio"`, `"bonded"`, `"media_player"`, `"test_pattern"`, `"replay"`, `"sdi"`, `"mosaic"`, `"st2110_20/23/30/31/40"` (full list under [Inputs](#inputs)) |
| `state` | string | Connection state (e.g., `"receiving"`, `"connecting"`) |
| `packets_received` | integer | Total RTP packets received |
| `bytes_received` | integer | Total bytes received |
| `bitrate_bps` | integer | Bits/sec over the last second or two: the edge samples it once a second whether or not anything reads the stats (until 2026-11 a standalone edge sampled only on a read, so the first read after a quiet spell averaged the whole spell) |
| `packets_lost` | integer | Packets that never reached the flow since it started, each counted once: sequence gaps on RTP-framed inputs (the larger of those and the legs' unrecovered loss on RIST), plus the packets libsrt dropped for missing the TSBPD deadline on an SRT input while it was on air — `srt_stats.pkt_recv_drop_total`, or `srt_bonding_stats.aggregate.pkt_recv_drop_total` on a bonded input, summed across reconnects. On air means the active input, or on an assembled flow what the assembler plays from: every Pid / Essence slot's source, each Switch slot's current leg and the leg each Hitless slot's merger is forwarding — its primary, or its backup while it has failed over (a seq-aware merger forwards only the primary of SRT legs, which carry no sequence it can merge on). Only the flow's own inputs count: a slot sourced from another flow's input is counted on the flow that owns that input, like its sequence gaps, and only while it is on air there. Each stats poll (once a second) counts its new drops against the flow only if its input is on air at that moment, so the field only ever grows: a Take or a Hitless failover neither brings the new input's earlier drops in nor takes the old input's out, and a warm standby's drops stay on its `inputs_live[]` entry. An RTP-framed SRT payload shows each dropped packet as a sequence gap too, and it is not counted twice; a raw-TS SRT payload has no sequence the edge can see, so the SRT term is the only loss such an input can report. On a SMPTE 2022-7 RTP input a leg's gap is no loss while the other leg delivers the packet, so the input counts what the pair lost, not either leg's gaps: a sequence number that leaves the merger's 1024-number gap-fill window with neither leg having delivered it (the whole old window's at once when the stream moves), and with `path_differential_ms` one a leg delivered only after the hold had released past it, counted as it arrives — the holes `buffered_hitless.gap_lost` counts, except a jump of a whole window or more, which counts nothing here since a burst both legs lost cannot be told from a source restarting on a new sequence (a single-leg RTP input does not count a gap of 1000 or more either). A packet both legs lost is therefore counted a window of packets later, and not at all if the source stops for good before its number leaves the window; until 2026-11 such an input counted nothing. On a SMPTE 2022-7 redundant SRT input a leg's drop is no loss while the other leg delivers the packet, so the input counts what the pair lost. With an RTP payload that is the packets neither leg delivered — the merger counts a sequence number that leaves its 1024-number gap-fill window unfilled — split by cause: the share the delivering legs' libsrt drop counters explain (the smaller of the two legs' unmatched drops, or the only delivering leg's — a leg delivering is connected and delivered packets since its previous poll; a leg delivering nothing drops nothing either, so its empty count explains nothing) is the SRT term; the rest was missing from both legs upstream of SRT, which delivered all it got, and counts as a sequence gap — the `packet_loss` reasons, not `srt_recv_dropped`, since more latency would not help. libsrt counts a drop when the leg plays the packet after it — legs of different latency count a shared burst up to their latency difference apart — and the merger counts a lost number a window later, so a leg's drops wait to be matched for a window and a half of either leg's packets and at least two of its polls, but no more than 300 of its polls, then expire (a drop the other leg covered is no loss; below about 5 packets a second, where a window and a half outlasts 300 polls, a drop can expire before its number leaves the window, and that loss counts as upstream — until 2026-10-31 the bound was 30 polls of the leg's own packets, which did so below about 34 packets a second), and the pair's loss waits for two polls of each connected leg (and ten of either leg's at most, whatever the other's poller does) before what is unexplained is called upstream; a stats read that fails is a poll of its leg that delivered nothing. A jump of a whole window or more re-anchors the merger: the old window's unfilled numbers count as above, and the numbers it skipped count as SRT's only as far as drops polled from the poll before the jump on confirm them, within the same two polls of each leg, and are no loss otherwise — a burst both legs dropped is counted exactly, a source restarting on a new ISN, which made libsrt drop nothing, is not, and neither are drops the other leg had covered before it. When both legs are lost the merger counts the numbers its window still waited for as lost — no leg can fill them now — and what of the pair's loss waits for the legs' polls is counted at once, as SRT's as far as either leg's drops already read explain it and upstream otherwise, since neither leg may poll again (a source that never returned left it uncounted until 2026-10-31). libsrt's counters name no sequence number, so the matching is by count and moment: two events inside the same few seconds can swap labels, and a source restart there can be counted as a burst of at most the drops pending then; the total is right whatever the labels. A stats read that fails (libsrt answers with zeros, so a cumulative counter goes backwards) is no sample: it neither counts nor moves the poller's baseline, and the last good stats stay published. With raw TS, which the legs cannot merge on, the SRT term is the drops of the leg the failover forwards, polled while it does. Each leg's own drops stay in `srt_stats` / `srt_leg2_stats`. While the SRT term is non-zero the flow carries an `srt_recv_dropped` health reason — like the `packet_loss` reasons, cumulative since the flow started rather than windowed — quoting the negotiated latency and the RTT |
| `packets_filtered` | integer | Packets dropped by ingress filters |
| `packets_recovered_fec` | integer | Packets rebuilt by SMPTE 2022-1 FEC. On a single-leg RTP input, only those published: a rebuilt packet ahead of every packet already published (a late repair is withheld and not counted). On a 2022-7 RTP input, every packet an FEC datagram on either leg rebuilds, whether or not the other leg delivered it, and not those rebuilt as a media packet arrives |
| `srt_stats` | object/null | The active input's SRT stats, when it is a single-socket SRT input, or its leg 1's when it is a SMPTE 2022-7 one. Present while the socket is connected, absent while it is reconnecting; a stats read that fails leaves the last good one in place. Absent on a bonded input (see `srt_bonding_stats`) |
| `srt_leg2_stats` | object/null | Leg 2's (the `redundancy` leg's) SRT stats, when the active input is a SMPTE 2022-7 SRT input whose leg 2 is connected. Each leg's `pkt_recv_drop_total` is its own; see `packets_lost` for what the pair lost |
| `srt_bonding_stats` | object/null | The active input's SRT socket-group stats, when it is a bonded SRT input — `{ mode, aggregate, members[] }`, see [configuration-guide.md](configuration-guide.md). Present while the group is connected, absent while it reconnects or waits for a caller |
| `redundancy_switches` | integer | SMPTE 2022-7 leg switch count |
| `buffered_hitless` | object | Buffered SMPTE 2022-7 merger stats, on an RTP or SRT 2022-7 input whose `redundancy.path_differential_ms` is set — on SRT only while its legs carry RTP: from the first packet that shows it until both legs are lost, and never on raw TS, which does not reach the merger — `{ max_path_diff_ms, current_path_diff_us, max_observed_path_diff_us, packets_emitted, packets_via_both_legs, packets_via_leg1_only, packets_via_leg2_only, dups_dropped, gap_lost, late_dropped, late_duplicates, buffer_overflow_dropped, stream_resets, failovers, current_buffer_depth, ssrc_mismatch, leg1_packets_received, leg2_packets_received, leg1_health, leg2_health }`. `current_path_diff_us` / `max_observed_path_diff_us` are the time between a packet's two copies, measured whether the second found the first still held or already released (as far back as 2048 sequence numbers, or the merger's window when longer), so a maximum above `max_path_diff_ms` is a hold shorter than the legs' skew — until 2026-10-31 only a copy that found its twin still held was measured, so with the legs further apart than the hold it read at or below the hold, or nothing, except after the leading leg lost a run of packets lasting longer than the skew less the hold: the other leg's late gap fills then kept the packets after the run held past their release, in sequence order, and their copies read the full skew (151 ms behind a 100 ms hold at 150 ms of skew, in a bench). `dups_dropped` counts copies that met their twin within the hold, `late_duplicates` copies that came after their twin was released (no loss), and `late_dropped` packets that came after the hold passed them and that the merger cannot place as a released packet's copy — a gap fill too late (its sequence number also in `gap_lost`), real loss, or a copy more than 2048 sequence numbers back (the window when longer), too far for the merger to remember and usually a harmless duplicate, so a later leg lagging that far counts every copy here though nothing is lost, and `gap_lost` is the output's loss; until 2026-10-31 `late_dropped` counted the late duplicates too. The flow's **active** input's merger only — on a PID-bus assembled flow, which plays from several inputs at once and may leave the active input unused, only while the assembly plays from that input (a slot input's merger is not shown under the active input's name, since the block carries no input id) — read live from its counters: absent while the active input has none or is off air (a passive 2022-7 input's merger shows on no other input) and gone once that input stops, is removed, or is edited in place without the field. The counters run for the life of the input, across an SRT pair losing both legs, and are back with it when the legs bring RTP back. Leg health is 0 unknown, 1 up, 3 down (no packet on that leg for 1 s), re-judged as the hold releases packets, so it keeps its last value once nothing is held. `ssrc_mismatch` counts each episode of the legs carrying different RTP SSRCs (2022-7 sends byte-identical RTP on both legs) for the merger's stale time — a second past `max_path_diff_ms` and, on an SRT pair, the legs' receive-latency difference — with both delivering, each rise raising the Warning `redundancy_ssrc_mismatch`. A source changing its SSRC changes it on both legs and counts nothing (until 2026-10 it counted one, the count rising at the first packet that disagreed); a leg delivering nothing is no evidence, and an SRT pair forgets both legs' SSRCs when both legs are lost. Until 2026-10 an SRT input checked no SSRC and its `ssrc_mismatch` stayed 0. Absent otherwise |

**Output stats fields:**

| Field | Type | Description |
|-------|------|-------------|
| `output_id` | string | Output identifier |
| `output_name` | string | Display name |
| `output_type` | string | Free-form output type string — common values include `"udp"`, `"rtp"`, `"srt"`, `"rist"`, `"rtmp"`, `"hls"`, `"cmaf"`, `"webrtc"`, `"rtp_audio"`, `"bonded"`, `"display"`, `"sdi"`, `"st2110_20/23/30/31/40"` (full list under [Outputs](#outputs)) |
| `state` | string | Connection state |
| `packets_sent` | integer | Total packets sent. On a SMPTE 2022-7 SRT output, which sends every packet on both legs, each is counted once: by leg 1 while it is connected, else by leg 2, so a pair carried by leg 2 alone still counts. Around a handoff a few packets can be counted twice or not at all, bounded by the legs' queues (stats only) |
| `bytes_sent` | integer | Total bytes sent, counted as `packets_sent` is |
| `bitrate_bps` | integer | Bits/sec over the last second or two: the edge samples it once a second whether or not anything reads the stats (until 2026-11 a standalone edge sampled only on a read, so the first read after a quiet spell averaged the whole spell) |
| `packets_dropped` | integer | Packets the output dropped rather than sent: broadcast-channel lag, a full send queue, what an output `delay` buffer drops past its 64 MiB bound (Warning `output_delay_overflow`, see [configuration-guide.md § Output delay](configuration-guide.md#output-delay)), and causes particular to the output type |
| `fec_packets_sent` | integer | FEC packets generated: one per column and per row of the matrix (columns and rows 0-7 only, no row FEC when `columns` is 1, and none for a column or row holding a sequence number never sent or datagrams of mixed sizes) |
| `srt_stats` | object/null | SRT stats of a single-socket SRT output, or of leg 1 of a SMPTE 2022-7 one. Present while the socket is connected; absent while it reconnects, and on a 2022-7 output from the moment leg 1 is lost until that leg reconnects |
| `srt_leg2_stats` | object/null | Leg 2's (the `redundancy` leg's) SRT stats on a SMPTE 2022-7 SRT output. Present while leg 2 is connected; absent before it connects, and from the moment it is lost until that leg reconnects |

**SRT leg stats fields:**

| Field | Type | Description |
|-------|------|-------------|
| `state` | string | SRT socket state (e.g., `"connected"`, `"broken"`) |
| `rtt_ms` | float | Round-trip time in milliseconds |
| `send_rate_mbps` | float | Send rate over the last stats poll (about a second) in Mbps, SRT/UDP/IP headers included |
| `recv_rate_mbps` | float | Receive rate over the last stats poll in Mbps, as above |
| `pkt_loss_total` | integer | Total packets lost |
| `pkt_retransmit_total` | integer | Total retransmitted packets |
| `uptime_ms` | integer | Socket uptime in milliseconds |

**TR-101290 fields:**

Every counter below is a `u64`. The bare counters are **lifetime totals** since the flow started; each `window_*` twin holds the errors seen **since the previous snapshot** and is reset to zero as the reporting reader takes it, so it is the one to graph as a rate.

| Field | Group | Description |
|-------|-------|-------------|
| `ts_packets_analyzed` | — | TS packets inspected by the analyzer |
| `pat_count` / `pmt_count` | — | PAT / PMT sections received |
| `sync_loss_count` | P1 | Sync-loss events |
| `sync_byte_errors` | P1 | Packets whose sync byte was not `0x47` |
| `cc_errors` | P1 | Continuity-counter discontinuities (not a break `discontinuity_indicator` signals, nor a duplicate) |
| `pat_errors` / `pmt_errors` | P1 | PAT / PMT not seen within the required interval |
| `pid_errors` | P1 | PMT-referenced ES PIDs that went missing |
| `tei_errors` | P2 | Packets with the Transport Error Indicator set |
| `crc_errors` | P2 | CRC-32 failures on PAT/PMT sections |
| `pcr_discontinuity_errors` | P2 | Unrecoverable PCR jumps |
| `pcr_accuracy_errors` | P2 | PCR jitter beyond the accuracy limit |
| `window_cc_errors`, `window_pat_errors`, `window_pmt_errors`, `window_pid_errors`, `window_tei_errors`, `window_crc_errors`, `window_pcr_discontinuity_errors`, `window_pcr_accuracy_errors` | P1/P2 window | Rolling-window twins of the eight counters above |
| `pts_errors` | P2-extended | PES PIDs that stopped emitting PTS |
| `cat_errors` | P2-extended | CAT referenced or observed, then absent |
| `pcr_repetition_errors` | P2-extended | A PCR-bearing PID stopped emitting PCR (split out of `pcr_discontinuity_errors`, which now strictly counts jumps) |
| `nit_errors`, `si_repetition_errors`, `unreferenced_pid_errors`, `sdt_errors`, `eit_errors`, `rst_errors`, `tdt_errors` | P3 | Priority-3 (application-specific) SI checks |
| `window_pts_errors`, `window_cat_errors`, `window_pcr_repetition_errors`, `window_nit_errors`, `window_si_repetition_errors`, `window_unreferenced_pid_errors`, `window_sdt_errors`, `window_eit_errors`, `window_rst_errors`, `window_tdt_errors` | P2-ext/P3 window | Rolling-window twins of the ten counters above |
| `missing_continuous_pids` | gauge | PMT-referenced continuous-media PIDs (video/audio) currently absent. Sparse essences — teletext, subtitles, SCTE-35 — never count |
| `priority1_ok` / `priority2_ok` | boolean | Summary flags |
| `priority3_ok` | boolean/omitted | Summary flag, typed `Option<bool>` for wire compatibility with an edge that does not report Priority 3; this edge always populates it |
| `tr07_compliant` | boolean | Stream is VSF TR-07 compliant (JPEG XS signalled in the PMT) |
| `jpeg_xs_pid` | integer | PID of the JPEG XS elementary stream. **Omitted** — not `null` — when none was detected |

The three priority flags are computed from the **windowed** counters plus the `missing_continuous_pids` gauge, not from the lifetime totals: they describe current health and recover once a window passes clean. `priority1_ok` additionally requires the analyzer to be in sync and `missing_continuous_pids == 0`, so a P1 PID outage holds the flag false for its whole duration rather than for the single snapshot that latched it.

**curl example:**

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/stats
```

---

### GET /api/v1/stats/{flow_id}

Retrieve statistics for a single flow. Returns live stats if running, or zeroed stats if the flow is configured but stopped.

**Auth:** Requires valid JWT (any role).

**Path parameters:**

| Parameter | Type | Description |
|-----------|------|-------------|
| `flow_id` | string | Flow to retrieve stats for |

**Response (200):**

Returns a single `FlowStats` object (same structure as entries in the `flows` array above).

**Error responses:**

| Status | Condition |
|--------|-----------|
| 404 | Flow not found in engine or configuration |

**curl example:**

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/stats/main-feed
```

---

## Configuration

### GET /api/v1/config

Retrieve the running application configuration. Infrastructure secrets are **stripped**, not masked: `AppConfig::mask_secrets()` sets `manager.node_secret`, `manager.registration_token`, `server.tls`, `server.auth`, `setup_token`, `nmos_registration.bearer_token`, every per-tunnel `tunnel_encryption_key` / `tunnel_bind_secret` / `tunnel_psk` / `tls_cert_pem` / `tls_key_pem`, and `cellular_uplinks[].password` to `null`. There is no placeholder, so the response cannot distinguish "configured" from "unset".

**Flow-level credentials are returned in full, by design** — SRT passphrases, RTMP stream keys and RTSP credentials live in `config.json` so the manager UI can display them, and no masking is applied to `flows`, `inputs` or `outputs`. Treat the whole response as sensitive; see [Security Guide](api-security.md). The operational config (server settings, the top-level `inputs` / `outputs` arrays, and flow definitions) is otherwise returned in full.

**Auth:** Requires valid JWT (any role).

**Response (200):**

```json
{
  "success": true,
  "data": {
    "version": 2,
    "server": {
      "listen_addr": "0.0.0.0",
      "listen_port": 8080
    },
    "monitor": {
      "listen_addr": "0.0.0.0",
      "listen_port": 9090
    },
    "inputs": [ ... ],
    "outputs": [ ... ],
    "flows": [ ... ]
  }
}
```

`version` is the config schema version (current default: `2`). Flows reference inputs and outputs from the top-level `inputs` / `outputs` arrays via `input_ids` / `output_ids`.

**curl example:**

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/config
```

---

### PUT /api/v1/config

Replace the entire application configuration atomically. Stops all running flows, replaces the in-memory config, persists to disk (flow configs including user parameters to `config.json`, infrastructure secrets to `secrets.json`), and starts all flows with `enabled: true` — in `config.json` order, save that a flow owning an input another enabled flow's `assembly` reads starts ahead of that flow, as at boot (up to 0.119.0 in file order).

**Auth:** Requires `admin` role.

**Request body:**

A complete `AppConfig` JSON object (see [Configuration Guide](configuration-guide.md)). Flow parameters (SRT passphrases, RTSP credentials, RTMP keys, etc.) are stored in `config.json`. Infrastructure secrets (auth config, TLS) are stored in `secrets.json`.

**Infrastructure secrets: left out is kept, `null` is removed.** A secret the body leaves out keeps the node's current value — which is what makes the body `GET /api/v1/config` returns, with every one of them left out, safe to edit and put back. (It used to replace them with nothing: the node kept running, but the next save with any secret in it wrote `secrets.json` without the node secret, and after a restart the node could not authenticate to its manager.)

A secret is kept only **within a block the body keeps**: `server.tls` and `server.auth` (every body carries `server`), the node secret and registration token in the `manager` block, the bearer token in `nmos_registration`, a tunnel's keys in the tunnel of that `id`, and a router password in the cellular uplink of that `interface`. A body without the block, or with it `null`, removes the block and its secrets with it: a body with no `manager` block drops the node's manager credentials. A body that names a different `manager.node_id` but leaves the secret out keeps the running node ID: the secret brings the ID it was issued for.

A secret the body **names** is set, validated like any field — `server.auth` and `server.tls` included, which a manager `update_config` push can never set. A secret the body names **`null`** is removed:

| To remove | Send |
|-----------|------|
| The API's TLS (plain HTTP from the next restart) | `"server": { …, "tls": null }` |
| The API's auth (the API is open from the next restart) | `"server": { …, "auth": null }`, or keep the block with `"enabled": false` |
| The node's registration, to register again at the next restart | `"manager": { …, "node_id": null, "registration_token": "<new token>" }` — a `null` `node_id` removes the node secret with it, since a secret is only good with its own ID. `"node_secret": null` removes the secret alone. |
| A spare registration token | `"manager": { …, "registration_token": null }` |
| The NMOS registry bearer token | `"nmos_registration": { …, "bearer_token": null }` |
| A tunnel key | `null` on `tunnel_bind_secret`, `tls_cert_pem` or `tls_key_pem` in that tunnel, or on `tunnel_encryption_key` in a direct tunnel. A relay tunnel's `tunnel_encryption_key` (its end-to-end encryption) and a direct tunnel's `tunnel_psk` cannot be removed while the tunnel stays: a body that does so is refused with 400. Remove the tunnel, or change its mode, instead. |
| A cellular router's password | `"password": null` in that uplink |

`server.auth` and `server.tls` take effect at the next restart, since the router reads them once. A body that names `setup_token` — a value or `null` — is refused: the node mints that token itself (set `setup_enabled: true` to re-open the setup wizard).

A tunnel the body adds or changes is validated as [`POST /api/v1/tunnels`](#post-apiv1tunnels) validates it, a direct tunnel without its `tunnel_psk` included. A tunnel the body leaves as it runs is not checked again.

**Response (200):**

Returns the new configuration with infrastructure secrets stripped (flow parameters preserved).

A Hitless slot that validation refuses but an earlier release accepted is repaired rather than refused, as at load, and the response carries the repair: a `seq_aware` slot with a leg that reaches the PID bus without an upstream sequence number is switched to `primary_preference` (Warning `config` event `hitless_seq_aware_leg_unsequenced` — see [events-and-alarms.md](events-and-alarms.md)), and a primary-preference slot's `reorder_window` is dropped (a warning log line). An input whose `id` starts with `hitless:`, which a new input is refused, is kept, with a Warning `config` event `input_id_reserved`.

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | The body is not a config, config validation failure (duplicate flow IDs, invalid addresses, etc.), a tunnel it adds or changes is invalid (a relay tunnel without its `tunnel_encryption_key`, a direct tunnel without its `tunnel_psk`), a flow `assembly` it adds or changes is in one of the four shapes `POST /api/v1/flows` refuses, with its code in the message (a Switch slot with two legs on one input excepted where the flow already holds that slot with those legs; one held unchanged is taken, and refused at its start, save a Switch slot with two legs on one input, which starts), or the body names `setup_token` |
| 500 | Failed to persist config or individual flows failed to start |

**curl example:**

```bash
curl -X PUT http://localhost:8080/api/v1/config \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d @config.json
```

---

### POST /api/v1/config/reload

Reload configuration from disk (`config.json` + `secrets.json`). Stops all running flows, reads and validates both files, merges secrets into the config, replaces the in-memory state, and starts all enabled flows, hosts first as `PUT /api/v1/config` does. Useful after manual edits to the config files. It refuses none of the assembly shapes the write routes refuse: a flow holding one is refused at its own start, as at boot, save a Switch slot with two legs on one input, which starts, its first leg on the input alone going out.

**Auth:** Requires `admin` role.

**Request body:** None.

**Response (200):**

Returns the reloaded configuration with secrets stripped.

The Hitless slots of the loaded config are repaired as `PUT /api/v1/config` repairs them, and a repair is written back to `config.json` before the flows restart (a failed write is logged, and the node runs the repair).

**Error responses:**

| Status | Condition |
|--------|-----------|
| 400 | Loaded config fails validation |
| 500 | Config file cannot be read or parsed |

**curl example:**

```bash
curl -X POST http://localhost:8080/api/v1/config/reload \
  -H "Authorization: Bearer $TOKEN"
```

---

## PTP

REST mirror of the manager's `set_ptp_mode` WS command. Reads and writes the PTP config file that `bilbycast-ptp-helper` watches (no daemon is controlled directly — the helper's mtime poll picks up the new mode within ~1 s).

### GET /api/v1/ptp

Return the current PTP settings. **Auth:** any role.

**Response (200):**

```json
{
  "success": true,
  "data": {
    "mode": "auto",
    "iface": "eth0",
    "domain": 0,
    "priority1": 128,
    "scan_timeout": 5,
    "offset_warn_ns": 1000000,
    "path_delay_warn_ns": 10000000,
    "config_path": "/var/lib/bilbycast/ptp.conf"
  }
}
```

### PUT /api/v1/ptp

Update PTP settings and persist them. **Auth:** admin. A `monitor` token is refused 403 (`admin role required`) before the body is read, so it cannot change the node's PTP mode, interface, domain or priority1. Releases up to 0.116.0 accepted any valid JWT here.

**Request body:**

```json
{ "mode": "grandmaster", "iface": "eth0", "domain": 0, "priority1": 128, "scan_timeout": 5, "offset_warn_ns": 1000000, "path_delay_warn_ns": 10000000 }
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `mode` | string | Yes | One of `auto`, `grandmaster` (aliases `gm`/`master`), `slave-only` (alias `slave`), `off` (aliases `disabled`/`none`) |
| `iface` | string | No | Network interface |
| `domain` | `u8` | No | PTP domain |
| `priority1` | `u8` | No | PTP priority1. Pinned to 255 for `slave-only` before persisting, whatever was sent |
| `scan_timeout` | `u8` | No | BMCA scan timeout (seconds). Clamped to 1-60 |
| `offset_warn_ns` | `i64` | No | Master-offset alarm threshold, arming the `ptp_offset_high` event. `0` is folded to "disabled" (see [ptp.md](ptp.md)) |
| `path_delay_warn_ns` | `i64` | No | Mean-path-delay alarm threshold, arming the `ptp_path_delay_high` event. `0` is folded to "disabled" |

> **This is a whole-object replace, with no server-side merge.** The handler builds a fresh settings object out of the request body alone and persists it, so any field the body omits is written as unset — a PUT without `offset_warn_ns` / `path_delay_warn_ns` silently disables those alarms. Clients must GET the current object, edit it, and PUT it back in full.

Returns 400 on an unknown mode or failed validation.

---

## Prometheus Metrics

### GET /metrics

Prometheus-compatible metrics endpoint. Returns metrics in the Prometheus text exposition format (`text/plain; version=0.0.4`).

**Auth:** Public by default when `public_metrics: true` (the default). When `public_metrics: false`, requires a valid JWT (any role).

**Metric families:**

**Application-level gauges:**

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_info{version="..."}` | gauge | Application version (always 1) |
| `bilbycast_edge_uptime_seconds` | gauge | Seconds since startup |
| `bilbycast_edge_flows_total` | gauge | Total configured flows |
| `bilbycast_edge_flows_active` | gauge | Currently running flows |

**Per-flow input metrics** (labeled by `flow_id`):

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_flow_input_packets_total` | counter | RTP packets received |
| `bilbycast_edge_flow_input_bytes_total` | counter | Bytes received |
| `bilbycast_edge_flow_input_bitrate_bps` | gauge | Input bitrate (bits/sec) |
| `bilbycast_edge_flow_input_packets_lost` | counter | Packets lost since the flow started — the `packets_lost` field above |
| `bilbycast_edge_flow_input_fec_recovered_total` | counter | Packets recovered via FEC |
| `bilbycast_edge_flow_input_redundancy_switches_total` | counter | SMPTE 2022-7 leg switches |
| `bilbycast_edge_flow_input_packets_filtered` | counter | Packets dropped by ingress filters |
| `bilbycast_edge_flow_pdv_jitter_us` | gauge | PDV jitter in microseconds |
| `bilbycast_edge_flow_iat_avg_us` | gauge | Average inter-arrival time in microseconds |

**Per-output metrics** (labeled by `flow_id`, `output_id`):

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_flow_output_packets_total` | counter | Packets sent |
| `bilbycast_edge_flow_output_bytes_total` | counter | Bytes sent |
| `bilbycast_edge_flow_output_bitrate_bps` | gauge | Output bitrate (bits/sec) |
| `bilbycast_edge_flow_output_packets_dropped` | counter | Packets dropped |
| `bilbycast_edge_flow_output_fec_sent_total` | counter | FEC packets sent |
| `bilbycast_edge_flow_output_latency_us` | gauge | End-to-end output latency in microseconds (extra label `stat` = `min` / `avg` / `max`) |
| `bilbycast_edge_flow_output_latency_frames` | gauge | The same latency expressed in video frames |

**SRT metrics** (labeled by `flow_id`, optionally `output_id` and `leg`):

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_srt_rtt_ms` | gauge | SRT round-trip time in ms |
| `bilbycast_edge_srt_loss_total` | counter | SRT total packet loss, libsrt's per-socket total: it restarts on a reconnect and on a Take to another SRT input, never on a failed stats read, which leaves the last good reading published |

**TR-101290 metrics** (labeled by `flow_id`):

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_tr101290_ts_packets_total` | counter | TS packets analyzed |
| `bilbycast_edge_tr101290_sync_byte_errors_total` | counter | Sync byte errors |
| `bilbycast_edge_tr101290_cc_errors_total` | counter | Continuity counter errors |
| `bilbycast_edge_tr101290_pat_errors_total` | counter | PAT timeout errors |
| `bilbycast_edge_tr101290_pmt_errors_total` | counter | PMT timeout errors |
| `bilbycast_edge_tr101290_pid_errors_total` | counter | PID errors (PMT-referenced ES PIDs missing) |
| `bilbycast_edge_tr101290_crc_errors_total` | counter | CRC-32 errors on PAT/PMT sections |
| `bilbycast_edge_tr101290_tei_errors_total` | counter | Transport error indicator errors |
| `bilbycast_edge_tr101290_pcr_discontinuity_errors_total` | counter | PCR discontinuity errors |
| `bilbycast_edge_tr101290_pcr_accuracy_errors_total` | counter | PCR accuracy errors |

**Media analysis metrics** (labeled by `flow_id` and `pid`):

| Metric | Type | Description |
|--------|------|-------------|
| `bilbycast_edge_media_video_info` | info | Video stream info (labels: `codec`, `resolution`, `profile`, `level`) |
| `bilbycast_edge_media_video_framerate` | gauge | Video frame rate in fps |
| `bilbycast_edge_media_audio_info` | info | Audio stream info (labels: `codec`, `sample_rate`, `channels`, `language`) |
| `bilbycast_edge_media_pid_bitrate_bps` | gauge | Per-PID bitrate in bits/sec (label: `type` = `video` or `audio`) |
| `bilbycast_edge_media_total_bitrate_bps` | gauge | Total TS bitrate in bits/sec |

Only metrics for currently running flows are emitted.

The tables above are a **summary, not the full exposition**. The endpoint also emits `bilbycast_edge_system_*` (CPU, RAM used/total/percent, a resources-critical flag), `bilbycast_edge_ptp_*` (state, lock, offset, mean path delay, steps removed), `bilbycast_edge_rist_*` (RTT, loss, recovered, NACKs sent/received, retransmits), `bilbycast_edge_bond_*` and `bilbycast_edge_bond_path_*` (per-bond and per-leg throughput, RTT, NACKs, retransmits, keepalives, gaps, duplication, loss fraction, dead-path flag) and `bilbycast_edge_replay_*` (recording count/bytes, orphan count/bytes, replay-root free/total bytes). See [metrics.md](metrics.md) for the per-family reference.

**curl example:**

```bash
curl http://localhost:8080/metrics
```

---

## Tunnels

### GET /api/v1/tunnels

List all active IP tunnels.

**Auth:** Requires valid JWT (any role) when auth is enabled.

**Response (200 OK):**

```json
{
  "tunnels": [
    {
      "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
      "name": "Stadium to Studio",
      "protocol": "udp",
      "mode": "relay",
      "direction": "egress",
      "state": "ready",
      "local_addr": "0.0.0.0:9000",
      "relay_addrs": [
        "relay-primary.example.com:4433",
        "relay-backup.example.com:4433"
      ],
      "active_relay_idx": 0,
      "active_relay_addr": "relay-primary.example.com:4433",
      "stats": { "packets_sent": 0, "packets_received": 0, "bytes_sent": 0, "bytes_received": 0 }
    }
  ]
}
```

`state` is one of `connecting`, `waiting`, `ready` and `down`. A QUIC relay tunnel is `connecting` until the relay has answered its bind and again once its connection has ended, `waiting` while this edge's side is bound and the peer's is not, `ready` with both bound, and `down` while the relay has removed this edge's side and the edge has not bound it again. An edge with one relay that connects and finds no peer leaves the relay after 10 s and tries it again after 1 s doubling to 60 s; it still shows `waiting` between those attempts, with nothing bound. One with two relays stays bound, and binds the other relay as well after 10 s: it shows `waiting` until both sides are on either. A peer that leaves takes a `ready` tunnel to `waiting`, on the same connection, and back to `ready` when it returns, or when it is found on the other relay. The relay tells the edge neither that another edge has bound its side (a cloned or restored config), which an edge with two relays binds again once a minute while it waits, nor that a peer has left whose connection it still takes for alive, which is up to 25 s for an edge that was killed or lost its network.

`active_relay_idx` and `active_relay_addr` only appear for running relay-mode tunnels and reflect which relay is currently carrying traffic (0 = primary). When the primary is unreachable and failover occurs, or the peer is found on the backup, these flip to `1` / the backup address. A tunnel that is not `ready` shows the relay it waits on or tries. What it has bound on its other relay meanwhile, or before a failback, does not show.

### GET /api/v1/tunnels/{id}

Get status of a specific tunnel.

**Auth:** Requires valid JWT (any role) when auth is enabled.

**Response (200 OK):**

```json
{
  "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
  "name": "Stadium to Studio",
  "protocol": "udp",
  "mode": "relay",
  "direction": "egress",
  "state": "Connected",
  "local_addr": "0.0.0.0:9000",
  "relay_addrs": [
    "relay-primary.example.com:4433",
    "relay-backup.example.com:4433"
  ],
  "active_relay_idx": 1,
  "active_relay_addr": "relay-backup.example.com:4433",
  "stats": { "packets_sent": 0, "packets_received": 0, "bytes_sent": 0, "bytes_received": 0 }
}
```

**Response (404 Not Found):**

```json
{
  "error": "Tunnel not found"
}
```

### POST /api/v1/tunnels

Create a new IP tunnel. The tunnel configuration is validated before creation.

**Auth:** Requires a JWT with the `admin` role when auth is enabled, like every other write route; a `monitor` token is refused 403 (`admin role required`). Releases up to 0.116.0 accepted any valid JWT here, so a `monitor` token could create a tunnel, or re-point an existing one by reusing its `id`.

**Request body:** A `TunnelConfig` JSON object. See [Tunnel Configuration](configuration-guide.md#tunnel-configuration) for all fields.

**Example — relay mode UDP tunnel:**

```json
{
  "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
  "name": "Stadium to Studio",
  "enabled": true,
  "protocol": "udp",
  "mode": "relay",
  "direction": "egress",
  "local_addr": "0.0.0.0:9000",
  "relay_addrs": [
    "relay-primary.example.com:4433",
    "relay-backup.example.com:4433"
  ],
  "tunnel_encryption_key": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
}
```

`relay_addrs` is an ordered list (primary first, optional backup second). A single-relay tunnel uses a one-element list. The legacy single-field `"relay_addr": "host:port"` form is still accepted and migrated automatically.

For a native SRT/RIST stream that should avoid QUIC, add `"transport": "udp"` (requires `"protocol": "udp"`) for a plain-UDP carrier, and optionally pin the tunnel's uplink with `"interface"` / `"source"` / `"gateway"` (UDP carrier only). See [Native SRT/RIST over relay](configuration-guide.md#native-srtrist-over-relay) and [Per-tunnel uplink pinning](configuration-guide.md#per-tunnel-uplink-pinning).

**Replacing a tunnel.** A body whose `id` names a tunnel the node holds replaces it (the running tunnel is torn down and the new definition started). Each of that tunnel's secrets — `tunnel_encryption_key`, `tunnel_bind_secret`, `tunnel_psk`, `tls_cert_pem`, `tls_key_pem` — that the body leaves out, as `GET /api/v1/config` does, or sends `null`, is kept, as a whole-config push keeps them; so a tunnel taken from `GET`, edited and posted back runs with the secrets it had. To remove one, use `PUT /api/v1/config` with that key `null`, or delete the tunnel and create it again. The body is validated after that, before the running tunnel is touched: a relay tunnel with no `tunnel_encryption_key`, or a direct tunnel left with no PSK — a new one, or one replacing a tunnel that holds none, such as a relay tunnel — is refused 400 (`Tunnel '<id>': tunnel_psk is required for direct mode`). The manager's `create_tunnel` command does the same, acking the refusal with `error_code: "validation_error"`. Releases up to 0.118.0 checked the PSK only when they started the tunnel, after tearing the running one down, so such a request left the tunnel down (and `config.json` naming the old definition) until the next restart.

**Response (201 Created):**

```json
{
  "status": "created"
}
```

**Response (400 Bad Request):**

```json
{
  "error": "tunnel_encryption_key is required for relay mode"
}
```

### DELETE /api/v1/tunnels/{id}

Destroy a tunnel and clean up its connections.

**Auth:** Requires a JWT with the `admin` role when auth is enabled; a `monitor` token is refused 403. Releases up to 0.116.0 accepted any valid JWT here.

**Response (200 OK):**

```json
{
  "status": "deleted",
  "was_live": true,
  "removed_from_config": true
}
```

The delete is **idempotent and has no 404 path**. A tunnel that already left the runtime registry — one that self-evicted after a connect failure, say — is still reconciled out of `config.json`, so an orphaned config entry can always be removed. `was_live` reports whether a live tunnel was torn down; `removed_from_config` whether a persisted entry was dropped; both `false` means there was nothing to delete. A client written to read 404 as "already gone" will never see it.

**Response (500 Internal Server Error):**

The only error responses. Either the destroy failed, or the config persist failed after the destroy succeeded:

```json
{
  "error": "tunnel destroyed but config persist failed: ..."
}
```

---

## NMOS

The edge exposes AMWA NMOS surfaces. These are **public by default** but become JWT-protected (any role) when `auth.enabled: true` and `nmos_require_auth` is unset or `true`. The individual IS-04 and IS-05 routes are listed in the [Endpoint Summary](#endpoint-summary).

- **IS-04 Node API** — `/x-nmos/node/v1.3/` (Node, Device, Source, Flow, Sender, Receiver resources).
- **IS-05 Connection Management** — `/x-nmos/connection/v1.1/` (staged / active transport-parameter management for senders and receivers).
- **IS-08 Channel Mapping** — `/x-nmos/channelmapping/v1.0/`. Audio channel mapping. The active map persists to `<config_dir>/nmos_channel_map.json`.

### IS-08 Channel Mapping routes

Mounted under `/x-nmos/channelmapping/v1.0`:

| Method | Path | Description |
|--------|------|-------------|
| GET | `/` | API root |
| GET | `/io` | Inputs / outputs available for mapping |
| GET | `/map` | Channel-mapping root |
| GET | `/map/active` | Currently active channel map |
| GET | `/map/staged` | Staged channel map |
| POST | `/map/staged` | Stage a channel map |
| POST | `/map/activate` | Activate the staged map |

---

## WebSocket

### GET /api/v1/ws/stats

WebSocket endpoint for real-time statistics streaming. Upgrades the HTTP connection to a WebSocket and pushes JSON stats messages at approximately 1-second intervals.

**Auth:** Requires valid JWT (any role) when auth is enabled. The token can be passed as a standard `Authorization: Bearer` header on the upgrade request or as a query parameter for browser clients (see [Security Guide](api-security.md)).

**Protocol:** This is a server-push channel. The server sends JSON text frames; client-to-server messages are ignored.

**Message format:**

Each WebSocket text frame contains a JSON array of per-flow stats snapshots:

```json
[
  {
    "flow_id": "main-feed",
    "flow_name": "Main Program Feed",
    "state": "Running",
    "health": "Healthy",
    "uptime_secs": 86350,
    "input": { ... },
    "outputs": [ ... ],
    "tr101290": { ... },
    "iat": { ... },
    "pdv_jitter_us": 15.2
  }
]
```

The structure of each flow stats object is identical to the entries in `GET /api/v1/stats`.

**Connection behavior:**

- Messages are broadcast on a shared channel. If a client falls behind, messages are skipped (lagged) rather than buffered.
- The connection closes when the client sends a `Close` frame, disconnects, or when the broadcast channel is closed.

**JavaScript example:**

```javascript
const ws = new WebSocket("ws://localhost:8080/api/v1/ws/stats");

ws.onmessage = (event) => {
  const flows = JSON.parse(event.data);
  flows.forEach(flow => {
    console.log(`${flow.flow_id}: ${flow.input.bitrate_bps} bps, health=${flow.health}`);
  });
};

ws.onerror = (err) => console.error("WebSocket error:", err);
ws.onclose = () => console.log("WebSocket closed");
```

**curl example (wscat):**

```bash
wscat -c "ws://localhost:8080/api/v1/ws/stats" \
  -H "Authorization: Bearer $TOKEN"
```

---

## Error Codes

Handlers built on the shared `ApiError` type — inputs, outputs, flows, flow actions, config and `PUT /api/v1/ptp` — return a JSON body with `"success": false` and an `"error"` message string, as do the auth middleware's 401/403 and the 404 fallback. **Three surfaces differ:** `/api/v1/tunnels*` returns a bare `{"error": "..."}` with no `success` key, and the WHIP/WHEP routes and the `/x-nmos/**` routes return a bare HTTP status with an **empty body**. Do not key error handling on `success` for those.

| HTTP Status | Error Type | Description |
|-------------|-----------|-------------|
| 400 | Bad Request | Request body failed validation, malformed JSON, unsupported grant type |
| 401 | Unauthorized | Missing or invalid Authorization header, expired token, bad signature |
| 403 | Forbidden | Valid token but insufficient role (admin required), **or** a browser-initiated state change refused by the cross-origin write guard — any non-safe method carrying `Sec-Fetch-*` metadata or a foreign `Origin`, with no Bearer token and no listed origin. That second cause applies on `/api/v1/**` and `/x-nmos/**` **even when auth is disabled** |
| 404 | Not Found | Flow or output does not exist |
| 409 | Conflict | Resource already exists, flow already running/stopped |
| 500 | Internal Server Error | Disk I/O failure, engine error, JWT signing failure |

**Example error responses:**

```json
// 401 Unauthorized
{
  "success": false,
  "error": "missing Authorization header"
}

// 403 Forbidden — role
{
  "success": false,
  "error": "admin role required"
}

// 403 Forbidden — cross-origin write guard
{
  "success": false,
  "error": "browser-initiated state changes are refused; use a Bearer token, a non-browser client, or list the controller's origin in server.nmos_browser_control"
}

// 404 Not Found
{
  "success": false,
  "error": "Flow 'nonexistent' not found"
}

// 409 Conflict
{
  "success": false,
  "error": "Flow 'main-feed' is already running"
}
```

---

## Endpoint Summary

| Method | Path | Auth | Role | Description |
|--------|------|------|------|-------------|
| GET | `/health` | No | - | Health check |
| GET | `/setup` | No | - | Setup wizard page |
| POST | `/setup` | Loopback: no. Otherwise setup token | - | Apply setup wizard |
| GET | `/setup/status` | No | - | Setup config for pre-filling the wizard |
| POST | `/oauth/token` | No (rate-limited) | - | Get JWT token |
| GET | `/metrics` | Configurable | any | Prometheus metrics |
| GET | `/api/v1/inputs` | Yes | any | List all inputs |
| GET | `/api/v1/inputs/{id}` | Yes | any | Get input definition |
| POST | `/api/v1/inputs` | Yes | admin | Create input |
| PUT | `/api/v1/inputs/{id}` | Yes | admin | Update input |
| DELETE | `/api/v1/inputs/{id}` | Yes | admin | Delete input |
| GET | `/api/v1/outputs` | Yes | any | List all outputs |
| GET | `/api/v1/outputs/{id}` | Yes | any | Get output definition |
| POST | `/api/v1/outputs` | Yes | admin | Create output |
| PUT | `/api/v1/outputs/{id}` | Yes | admin | Update output |
| DELETE | `/api/v1/outputs/{id}` | Yes | admin | Delete output |
| POST | `/api/v1/outputs/{id}/active` | Yes | admin | Toggle output active/passive |
| GET | `/api/v1/flows` | Yes | any | List all flows |
| GET | `/api/v1/flows/{flow_id}` | Yes | any | Get flow details |
| POST | `/api/v1/flows` | Yes | admin | Create flow |
| PUT | `/api/v1/flows/{flow_id}` | Yes | admin | Update flow |
| DELETE | `/api/v1/flows/{flow_id}` | Yes | admin | Delete flow |
| POST | `/api/v1/flows/{flow_id}/start` | Yes | admin | Start flow |
| POST | `/api/v1/flows/{flow_id}/stop` | Yes | admin | Stop flow |
| POST | `/api/v1/flows/{flow_id}/restart` | Yes | admin | Restart flow |
| POST | `/api/v1/flows/{flow_id}/activate-input` | Yes | admin | Switch active input (seamless TS continuity) |
| PUT | `/api/v1/flows/{flow_id}/assembly` | Yes | admin | Hot-swap the PID-bus assembly plan |
| POST | `/api/v1/flows/{flow_id}/outputs` | Yes | admin | Assign an existing output to the flow |
| DELETE | `/api/v1/flows/{flow_id}/outputs/{output_id}` | Yes | admin | Unassign an output from the flow |
| POST | `/api/v1/flows/{flow_id}/whip` | Per flow | any | WHIP: Accept WebRTC publisher (SDP offer → answer) |
| DELETE | `/api/v1/flows/{flow_id}/whip/{session_id}` | Per flow | any | WHIP: Disconnect publisher |
| POST | `/api/v1/flows/{flow_id}/whep` | Per flow | any | WHEP: Accept WebRTC viewer (SDP offer → answer) |
| DELETE | `/api/v1/flows/{flow_id}/whep/{session_id}` | Per flow | any | WHEP: Disconnect viewer |
| GET | `/api/v1/tunnels` | Yes | any | List all tunnels |
| GET | `/api/v1/tunnels/{id}` | Yes | any | Get tunnel status |
| POST | `/api/v1/tunnels` | Yes | admin | Create tunnel |
| DELETE | `/api/v1/tunnels/{id}` | Yes | admin | Delete tunnel |
| GET | `/api/v1/stats` | Yes | any | All statistics |
| GET | `/api/v1/stats/{flow_id}` | Yes | any | Single flow stats |
| GET | `/api/v1/config` | Yes | any | Get running config (infrastructure secrets stripped; flow credentials in cleartext) |
| PUT | `/api/v1/config` | Yes | admin | Replace entire config |
| POST | `/api/v1/config/reload` | Yes | admin | Reload config from disk |
| GET | `/api/v1/ptp` | Yes | any | Get PTP settings |
| PUT | `/api/v1/ptp` | Yes | admin | Update PTP settings |
| GET | `/api/v1/ws/stats` | Yes | any | WebSocket stats stream |
| GET | `/x-nmos/node/v1.3/` | Configurable | any | NMOS IS-04: Node API root |
| GET | `/x-nmos/node/v1.3/self` | Configurable | any | NMOS IS-04: Node resource |
| GET | `/x-nmos/node/v1.3/devices/` | Configurable | any | NMOS IS-04: List devices |
| GET | `/x-nmos/node/v1.3/devices/{id}` | Configurable | any | NMOS IS-04: Get device |
| GET | `/x-nmos/node/v1.3/sources/` | Configurable | any | NMOS IS-04: List sources |
| GET | `/x-nmos/node/v1.3/sources/{id}` | Configurable | any | NMOS IS-04: Get source |
| GET | `/x-nmos/node/v1.3/flows/` | Configurable | any | NMOS IS-04: List flows |
| GET | `/x-nmos/node/v1.3/flows/{id}` | Configurable | any | NMOS IS-04: Get flow |
| GET | `/x-nmos/node/v1.3/senders/` | Configurable | any | NMOS IS-04: List senders |
| GET | `/x-nmos/node/v1.3/senders/{id}` | Configurable | any | NMOS IS-04: Get sender |
| GET | `/x-nmos/node/v1.3/receivers/` | Configurable | any | NMOS IS-04: List receivers |
| GET | `/x-nmos/node/v1.3/receivers/{id}` | Configurable | any | NMOS IS-04: Get receiver |
| GET | `/x-nmos/connection/v1.1/single/senders/` | Configurable | any | NMOS IS-05: List senders |
| GET | `/x-nmos/connection/v1.1/single/senders/{id}/staged` | Configurable | any | NMOS IS-05: Get staged params |
| PATCH | `/x-nmos/connection/v1.1/single/senders/{id}/staged` | Configurable | any | NMOS IS-05: Update staged + activate |
| GET | `/x-nmos/connection/v1.1/single/senders/{id}/active` | Configurable | any | NMOS IS-05: Get active params |
| GET | `/x-nmos/connection/v1.1/single/senders/{id}/transporttype` | Configurable | any | NMOS IS-05: Get transport type |
| GET | `/x-nmos/connection/v1.1/single/senders/{id}/constraints` | Configurable | any | NMOS IS-05: Get constraints |
| GET | `/x-nmos/connection/v1.1/single/receivers/` | Configurable | any | NMOS IS-05: List receivers |
| GET | `/x-nmos/connection/v1.1/single/receivers/{id}/staged` | Configurable | any | NMOS IS-05: Get staged params |
| PATCH | `/x-nmos/connection/v1.1/single/receivers/{id}/staged` | Configurable | any | NMOS IS-05: Update staged + activate |
| GET | `/x-nmos/connection/v1.1/single/receivers/{id}/active` | Configurable | any | NMOS IS-05: Get active params |
| GET | `/x-nmos/connection/v1.1/single/receivers/{id}/transporttype` | Configurable | any | NMOS IS-05: Get transport type |
| GET | `/x-nmos/connection/v1.1/single/receivers/{id}/constraints` | Configurable | any | NMOS IS-05: Get constraints |
| GET | `/x-nmos/channelmapping/v1.0/io` | Configurable | any | NMOS IS-08: Inputs/outputs for mapping |
| GET | `/x-nmos/channelmapping/v1.0/map/active` | Configurable | any | NMOS IS-08: Active channel map |
| GET | `/x-nmos/channelmapping/v1.0/map/staged` | Configurable | any | NMOS IS-08: Staged channel map |
| POST | `/x-nmos/channelmapping/v1.0/map/staged` | Configurable | any | NMOS IS-08: Stage a channel map |
| POST | `/x-nmos/channelmapping/v1.0/map/activate` | Configurable | any | NMOS IS-08: Activate staged map |

**Auth notes:**
- "Configurable" for NMOS: requires JWT whenever `auth.enabled: true` (the secure-by-default). Set `nmos_require_auth: false` to opt out — a `SECURITY:` warning is logged at startup.
- "Configurable" for `/metrics`: public by default, requires JWT when `public_metrics: false`
- `/oauth/token` is rate-limited to 10 requests/minute per IP by default (configurable via `token_rate_limit_per_minute`)
- The `admin` role is enforced twice on `/api/v1`: by a router layer that refuses every method other than `GET` / `HEAD` / `OPTIONS` to any other role, whichever route it reaches, and by the `RequireAdmin` extractor each write handler takes. NMOS and the WHIP/WHEP routes sit on routers of their own, outside that layer, and keep the role rules in the notes around this one. A `monitor` token sending a method a path does not route gets 403 rather than 405. With auth off neither check applies, so the role distinction exists only on auth-enabled nodes. Releases up to 0.116.0 had the extractor alone, and three handlers lacked it — `POST /api/v1/tunnels`, `DELETE /api/v1/tunnels/{id}` and `PUT /api/v1/ptp` accepted any valid JWT there
- WHIP/WHEP: when the flow's WHIP input (on `/whip`) or WHEP output (on `/whep`) carries a `bearer_token`, the offer and the session `DELETE` alike take `Authorization: Bearer <that token>` and nothing else — no JWT is needed beside it and a JWT in its place is refused (401, empty body). When it carries none, the node's rule applies: a valid JWT of any role when auth is enabled, anyone when it is off. A `DELETE` on `/whip/{session_id}` ends only a WHIP session and one on `/whep/{session_id}` only a WHEP session. Releases up to 0.118.0 required the JWT whatever the flow carried, so a flow with its own token could not be used on an auth-enabled node.
- NMOS collection paths are registered both with and without a trailing slash, and the navigation roots (`/x-nmos/connection/v1.1/`, `/single`, `/single/senders/{id}`, `/single/receivers/{id}`, `/x-nmos/channelmapping/v1.0/`, `/map`, `/io/`, `/map/active/`, `/map/staged/`) are registered too. The table lists the canonical form only
