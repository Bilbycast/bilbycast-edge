# BilbyCast Edge API Security Guide

This document covers the authentication, authorization, and transport security architecture of the bilbycast-edge REST API.

---

## Table of Contents

- [Security Architecture Overview](#security-architecture-overview)
- [OAuth 2.0 Client Credentials Flow](#oauth-20-client-credentials-flow)
- [JWT Token Structure and Validation](#jwt-token-structure-and-validation)
- [Role-Based Access Control (RBAC)](#role-based-access-control-rbac)
- [Browser-origin policy](#browser-origin-policy)
- [TLS/HTTPS Setup](#tlshttps-setup)
- [Auth Configuration Reference](#auth-configuration-reference)
- [Getting Started with API Security](#getting-started-with-api-security)
- [Prometheus Integration](#prometheus-integration)
- [Grafana Integration](#grafana-integration)
- [WebSocket Authentication](#websocket-authentication)
- [Deployment Scenarios](#deployment-scenarios)
- [Security Best Practices](#security-best-practices)
- [Future Roadmap](#future-roadmap)

---

## Security Architecture Overview

bilbycast-edge implements a self-contained API security layer with the following components:

1. **OAuth 2.0 Client Credentials** -- Clients authenticate by exchanging a `client_id` and `client_secret` for a time-limited JWT token via the `/oauth/token` endpoint.
2. **JWT (HS256)** -- Tokens are signed using HMAC-SHA256 with a shared secret configured in the config file. No external identity provider is required.
3. **Role-Based Access Control** -- Two roles (`admin` and `monitor`) control access to API endpoints. Read-only endpoints accept any role; mutation endpoints require `admin`.
4. **TLS/HTTPS** -- Optional TLS termination using PEM-encoded certificates, powered by `rustls` (pure Rust, no OpenSSL dependency).
5. **Public endpoints** -- `/health`, `/oauth/token`, and `/setup` are always accessible without authentication. `/metrics` is public by default but can be placed behind auth. The `/setup` wizard is gated by the `setup_enabled` config flag (default: true for unprovisioned nodes) and is intended for initial provisioning. Once the node successfully registers with a manager, `setup_enabled` is automatically flipped to `false` and persisted, so `/setup` returns a "Setup Disabled" page on subsequent starts.
6. **NMOS endpoint auth** -- NMOS IS-04, IS-05, and IS-08 endpoints require JWT Bearer auth by default whenever `auth.enabled` is `true`. Set `nmos_require_auth: false` to explicitly opt out (a loud `SECURITY:` warning is logged at startup). When auth is disabled, NMOS endpoints stay public. Both `admin` and `monitor` roles have access.
7. **OAuth token rate limiting** -- The `/oauth/token` endpoint is rate-limited per client IP address to prevent brute-force attacks on client credentials. Default: 10 requests per minute per IP. Configurable via `token_rate_limit_per_minute`.
8. **Browser-origin policy** -- The private API sends no CORS headers at all, and browser-initiated state changes on `/api/v1/**` and `/x-nmos/**` are refused with HTTP 403 regardless of whether auth is enabled. See [Browser-origin policy](#browser-origin-policy) below.

When the `auth` configuration block is absent or has `enabled: false`, all endpoints are open with no authentication. This is suitable for development but should never be used in production. **One exception**: browser-initiated state changes on `/api/v1/**` and `/x-nmos/**` are refused with HTTP 403 whether or not auth is enabled -- see [Browser-origin policy](#browser-origin-policy).

---

## OAuth 2.0 Client Credentials Flow

bilbycast-edge implements the OAuth 2.0 Client Credentials grant type (RFC 6749 Section 4.4). This flow is designed for machine-to-machine authentication where no interactive user login is needed.

### Flow diagram

```
Client                                    bilbycast-edge
  |                                            |
  |  POST /oauth/token                         |
  |  grant_type=client_credentials             |
  |  client_id=...                             |
  |  client_secret=...                         |
  | -----------------------------------------> |
  |                                            |  1. Validate grant_type
  |                                            |  2. Look up client_id + client_secret
  |                                            |  3. Build JWT claims (sub, role, iat, exp, iss)
  |                                            |  4. Sign with HMAC-SHA256
  |  200 OK                                    |
  |  { access_token, token_type, expires_in }  |
  | <----------------------------------------- |
  |                                            |
  |  GET /api/v1/flows                         |
  |  Authorization: Bearer <access_token>      |
  | -----------------------------------------> |
  |                                            |  1. Extract Bearer token
  |                                            |  2. Verify HS256 signature
  |                                            |  3. Check exp > now
  |                                            |  4. Insert Claims into request context
  |  200 OK                                    |
  |  { success: true, data: {...} }            |
  | <----------------------------------------- |
```

### Token request

The `/oauth/token` endpoint accepts both `application/json` and `application/x-www-form-urlencoded` bodies:

```bash
# JSON
curl -X POST https://edge.example.com/oauth/token \
  -H "Content-Type: application/json" \
  -d '{"grant_type":"client_credentials","client_id":"admin-client","client_secret":"your-secret-here"}'

# Form-encoded
curl -X POST https://edge.example.com/oauth/token \
  -d "grant_type=client_credentials&client_id=admin-client&client_secret=your-secret-here"
```

### Token usage

Include the returned token in the `Authorization` header for all protected requests:

```bash
curl -H "Authorization: Bearer eyJhbGciOi..." https://edge.example.com/api/v1/flows
```

### Token refresh

Tokens are not refreshable. When a token expires, request a new one from `/oauth/token`. Best practice is to request a new token slightly before expiry (e.g., at 90% of `expires_in`).

---

## JWT Token Structure and Validation

### Token format

bilbycast-edge uses standard three-part JWTs: `header.payload.signature`

**Header** (fixed):
```json
{
  "alg": "HS256",
  "typ": "JWT"
}
```

**Payload** (example):
```json
{
  "sub": "admin-client",
  "role": "admin",
  "iat": 1709820000,
  "exp": 1709823600,
  "iss": "bilbycast-edge"
}
```

**Signature**: HMAC-SHA256 of `base64url(header).base64url(payload)` using the configured `jwt_secret`.

### Validation checks

The auth middleware performs these checks in order:

1. **Authorization header present** -- Must be `Authorization: Bearer <token>`.
2. **Structural validity** -- Token must contain exactly three dot-separated Base64URL parts.
3. **Header match** -- The header must be the standard HS256/JWT header.
4. **Signature verification** -- HMAC-SHA256 signature must match using the configured secret.
5. **Expiry check** -- The `exp` claim must be greater than the current Unix timestamp.

If any check fails, the request is rejected with HTTP 401 and a JSON error body.

### Rejection examples

| Condition | HTTP Status | Error message |
|-----------|-------------|---------------|
| No Authorization header | 401 | `"missing Authorization header"` |
| Wrong scheme (e.g., Basic) | 401 | `"invalid authorization scheme, expected Bearer"` |
| Tampered payload | 401 | `"invalid JWT signature"` |
| Wrong secret | 401 | `"invalid JWT signature"` |
| Expired token | 401 | `"token expired"` |
| Malformed token | 401 | `"malformed JWT: expected 3 parts"` |

---

## Role-Based Access Control (RBAC)

bilbycast-edge supports two roles:

| Role | Description |
|------|-------------|
| `admin` | Full access: can read all data and make changes (create/update/delete flows, manage outputs, replace config) |
| `monitor` | Read-only access: can view flows, statistics, configuration, and subscribe to WebSocket stats |

### Endpoint access by role

| Endpoint | Method | admin | monitor | No auth (disabled) |
|----------|--------|-------|---------|-------------------|
| `/health` | GET | Yes | Yes | Yes |
| `/oauth/token` | POST | Yes | Yes | Yes |
| `/setup` | GET | Yes | Yes | Yes (if setup_enabled) |
| `/setup` | POST | Yes | Yes | Yes (if setup_enabled; non-loopback callers must send `Authorization: Bearer <setup_token>`) |
| `/setup/status` | GET | Yes | Yes | Yes (if setup_enabled) |
| `/metrics` | GET | Yes | Yes | Yes (if public_metrics) |
| `/x-nmos/**` | GET/PATCH/POST | Yes | Yes | Yes (only when auth is disabled, or `nmos_require_auth: false` is set) |
| `/api/v1/flows` | GET | Yes | Yes | Yes |
| `/api/v1/flows/{id}` | GET | Yes | Yes | Yes |
| `/api/v1/flows` | POST | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}` | PUT | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}` | DELETE | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}/start` | POST | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}/stop` | POST | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}/restart` | POST | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}/outputs` | POST | Yes | **No (403)** | Yes |
| `/api/v1/flows/{id}/outputs/{oid}` | DELETE | Yes | **No (403)** | Yes |
| `/api/v1/stats` | GET | Yes | Yes | Yes |
| `/api/v1/stats/{id}` | GET | Yes | Yes | Yes |
| `/api/v1/config` | GET | Yes | Yes | Yes |
| `/api/v1/config` | PUT | Yes | **No (403)** | Yes |
| `/api/v1/config/reload` | POST | Yes | **No (403)** | Yes |
| `/api/v1/ptp` | GET | Yes | Yes | Yes |
| `/api/v1/ptp` | PUT | Yes | **No (403)** | Yes |
| `/api/v1/tunnels` | GET | Yes | Yes | Yes |
| `/api/v1/tunnels/{id}` | GET | Yes | Yes | Yes |
| `/api/v1/tunnels` | POST | Yes | **No (403)** | Yes |
| `/api/v1/tunnels/{id}` | DELETE | Yes | **No (403)** | Yes |
| `/api/v1/ws/stats` | GET | Yes | Yes | Yes |
| `/api/v1/flows/{id}/whip` | POST | Yes¹ | Yes¹ | Yes¹ |
| `/api/v1/flows/{id}/whip/{sid}` | DELETE | Yes¹ | Yes¹ | Yes¹ |
| `/api/v1/flows/{id}/whep` | POST | Yes¹ | Yes¹ | Yes¹ |
| `/api/v1/flows/{id}/whep/{sid}` | DELETE | Yes¹ | Yes¹ | Yes¹ |

¹ Only when the flow's WHIP input (for `/whip`) or WHEP output (for `/whep`)
carries no `bearer_token`. With one, the route takes that token and nothing
else, whichever the column — see the note on WHIP/WHEP below.

**Note:** This table is illustrative, not exhaustive. The role rule holds for
every route under `/api/v1/*` except the four WHIP/WHEP routes: `GET` (and
`HEAD` / `OPTIONS`) is any role, and every other method requires `admin`. It is
enforced by a router layer keyed on the method, so routes not listed above
follow it whether or not they are named here — e.g. the top-level
inputs/outputs CRUD (`/api/v1/inputs`, `/api/v1/outputs` and their `{id}`
variants), flow assembly (`PUT /api/v1/flows/{id}/assembly`) and per-output
active-flow management (`/api/v1/outputs/{id}/active`). A `monitor` token
sending a method a path does not route gets 403, where an `admin` gets 405.

**Note:** `POST /setup` is not open just because `setup_enabled` is true. A
non-loopback caller must also present `Authorization: Bearer <setup_token>`,
compared in constant time; a missing or empty token is **401**. Loopback
callers bypass the check. See "Securing the setup wizard" in
[`installation.md`](installation.md) for the token's lifecycle
(`--print-setup-token`, the first-boot banner, and automatic clearing on
registration).

**Releases up to 0.116.0.** The role check was the per-handler `RequireAdmin`
extractor alone, and three write handlers did not take it: `PUT /api/v1/ptp`,
`POST /api/v1/tunnels` and `DELETE /api/v1/tunnels/{id}`. On those releases a
`monitor` token reaches all three and they execute — changing the node's PTP
mode (persisted via `ptp_config::save`) or creating, re-pointing or destroying
a tunnel and persisting the change to `config.json`. Later releases refuse
them to a `monitor` like every other write, both in the handler and in the
router layer. The four WHIP/WHEP routes remain the one `/api/v1` exception, for
the different reason below.

**Note:** The WHIP/WHEP routes carry no role gate, and one rule admits a
request to each of them, the offer and the session-teardown `DELETE` alike:

- **The flow's WHIP input (on the two `/whip` routes) or WHEP output (on the
  two `/whep` routes) carries a `bearer_token`:** the request must present
  `Authorization: Bearer <that token>`, compared in constant time, and nothing
  else is taken — a node JWT is refused, and the token needs no JWT beside it,
  whether `server.auth` is on or off. Anything else is **401** with an empty
  body.
- **It carries none:** the node's own rule — any valid JWT (either role) when
  auth is on, which is why the `monitor` column reads Yes, and any caller when
  it is off. A missing or invalid JWT is the auth middleware's JSON **401**.

An offer is admitted when its headers arrive, and is forwarded to the flow
only once its body has: it is forwarded only if the flow's WHIP input or WHEP
output still carries the token it was admitted against (or still none). One
whose flow was started again in between with another token, a token where it
had none, or none where it had one, is answered **401** with an empty body,
and the client offers again under the rule now in force.

A `DELETE` on `/whip/{sid}` ends only a WHIP session, and one on
`/whep/{sid}` only a WHEP session, so being admitted on one surface's rule
never ends a session of the other. These routes also sit outside the
cross-origin write guard by design (a player page is never same-origin), so
they never emit 403 from any path.

Releases up to 0.118.0 put the node's JWT check in front of these routes
whatever the flow carried, so on an auth-on node a flow with its own
`bearer_token` could not be used at all (the token is not a JWT, and a JWT
then failed the offer's token comparison); and the two `DELETE`s checked no
per-flow token, so with auth off any caller who knew a session id could end
that session.

**How RBAC works internally:**

- The auth middleware validates the JWT and inserts the `Claims` (including `role`) into the request extensions. A missing or invalid token is **401** here, before any role check.
- Inside it, on `/api/v1/**` (WHIP/WHEP excepted), a router layer refuses every method other than `GET` / `HEAD` / `OPTIONS` with HTTP 403 unless `claims.role == "admin"`. It applies to every route on that surface, so a write route cannot miss it; a route a `monitor` is meant to write would have to be mounted outside it deliberately.
- Every write handler also takes the `RequireAdmin` extractor, which makes the same check and returns the same 403 body before the request body is parsed.
- When auth is disabled (no `AuthState`), both checks pass every request — there is no identity to check, and neither substitutes one. A mutation then meets only the browser-origin guard below, which refuses browser-initiated requests and nothing else.

---

## Browser-origin policy

RBAC answers "who may do this". This section answers a different question: "may a **web page** the operator happened to load do this at all". The two are independent, and this one applies even with auth off.

### No CORS on the private API

The edge API used to run a permissive CORS layer -- `Access-Control-Allow-Origin: *` on every route. Auth is off in the shipped default, so any page the operator had open could `fetch('http://<edge>:8080/api/v1/config')`, read the response through the wildcard, and harvest the SRT passphrases and RTMP stream keys that live in `config.json` by design (see "Config file security" below -- that placement is deliberate, for manager-UI visibility).

The private API now sends **no `Access-Control-*` header on any route**, unmatched paths included: the router carries an explicit not-found fallback so a layered NMOS default cannot answer an unmatched path with a wildcard. This costs nothing outside a browser -- CORS is a browser-only mechanism, and `curl`, Prometheus, the manager's outbound WebSocket and every native NMOS controller never read those headers.

Exactly two surfaces still carry CORS, each because it has a genuine browser client:

| Surface | Policy |
|---------|--------|
| `/x-nmos/**` | Wildcard origin (AMWA requires NMOS APIs to support CORS, and IS-04 discovery is public by specification), but **safe methods only** unless `server.nmos_browser_control` names the controller's origin. |
| The four WHIP / WHEP signalling routes | Their own CORS, with their admission rule (the flow's `bearer_token`, else the node's JWT rule) applied *inside* it. Browsers are the documented client and RFC 9725 requires preflight support. |

### The cross-origin write guard

CORS stops a browser *reading* a response. It never stops the *write*: a request with no non-safelisted header and no non-safelisted content type is "simple" and is never preflighted. `POST /api/v1/flows/{id}/stop` takes no body extractor, so before this guard any page the operator loaded could take a live flow off air on an auth-off node.

`guard_cross_origin_write` therefore sits on **both** mutation surfaces -- `/api/v1/**` (inside the auth middleware, so it can read `Claims`) and `/x-nmos/**`. A request passes if any of the following holds:

- the method is safe (`GET`, `HEAD`, `OPTIONS`);
- the request carries valid `Claims` (i.e. a Bearer token was accepted);
- the request carries **no browser fingerprint** -- no `Sec-Fetch-*` header, and either no `Origin` or an `Origin` matching the authority it was addressed to. Every current browser stamps `Sec-Fetch-*` on every request it issues; `curl`, the AMWA testing tool and native NMOS controllers stamp none, so on-prem controllers are unaffected;
- the `Origin` is listed in `server.nmos_browser_control` (**`/x-nmos/**` only** -- the private API's allow-list is empty by construction, because no browser client of `/api/v1` writes: the monitor dashboard and the setup wizard both fetch relative paths off their own origins).

Everything else gets HTTP 403 with:

```json
{
  "success": false,
  "error": "browser-initiated state changes are refused; use a Bearer token, a non-browser client, or list the controller's origin in server.nmos_browser_control"
}
```

Each refusal also logs a `SECURITY:` warning with the matched route, the method and a since-boot refusal count. The `Origin` is deliberately **not** logged: one attacker-sized string per forged request would be a journal-amplification primitive on a box whose disk carries media.

### `server.nmos_browser_control`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `nmos_browser_control` | array of strings (optional) | *unset / empty* | Browser origins permitted to drive **NMOS connection management** (IS-05 `PATCH .../staged` and `.../activate`, IS-08 `POST /map/*`) from a web page. Exact scheme + authority, no trailing slash, no wildcard -- e.g. `["https://nmos-js.example.tv"]`. Once the list is **non-empty**, the NMOS preflight advertises `PATCH` / `POST` to **every** origin, not only the listed ones -- CORS cannot express a per-origin method set, and the layer is built once from "is the list empty". The write guard, not CORS, is what restricts the mutation itself: an unlisted origin that goes ahead and sends the `PATCH` still gets 403. Read once when the router is built, so a pushed change lands at the next restart (same as `server.auth` and `server.listen_addrs`); it is deliberately not re-read per request, so the guard takes no lock and cannot fail open. |

It sits on `server`, alongside `auth` and `tls` -- not inside the `auth` block.

### Residual risk, stated plainly

This is mitigated-partially, not closed.

- IS-05 / IS-08 writes remain **unauthenticated by specification** on auth-off nodes: anything on the LAN that is not a browser can still drive them.
- With auth on, a `monitor`-role token is enough to re-point a live sender, because NMOS connection management deliberately does not require the `admin` role.
- The AMWA NMOS Testing Tool has **not** been run against this policy. Its generic CORS check asserts that an `OPTIONS` advertises the methods a resource supports, which the default policy does not do for `.../staged` `PATCH`. `nmos_browser_control` is the supported way to restore that.

---

## TLS/HTTPS Setup

TLS support is included in the default build (the `tls` feature is enabled by default):

```bash
cargo build --release
```

### Generating self-signed certificates (development)

```bash
# Generate a private key and self-signed certificate valid for 365 days
openssl req -x509 -newkey rsa:4096 -keyout key.pem -out cert.pem -days 365 -nodes \
  -subj "/CN=bilbycast-edge"
```

### Using certificates from a CA

For production, use certificates signed by a trusted CA (e.g., Let's Encrypt):

```bash
# Example with certbot
certbot certonly --standalone -d edge.example.com

# Resulting files:
#   /etc/letsencrypt/live/edge.example.com/fullchain.pem  (cert_path)
#   /etc/letsencrypt/live/edge.example.com/privkey.pem    (key_path)
```

### Configuration

Add the `tls` block to the `server` section of your config file:

```json
{
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8443,
    "tls": {
      "cert_path": "/etc/bilbycast/cert.pem",
      "key_path": "/etc/bilbycast/key.pem"
    }
  }
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `cert_path` | string | Yes | Path to PEM-encoded TLS certificate (or fullchain) |
| `key_path` | string | Yes | Path to PEM-encoded TLS private key |

Both paths must be non-empty and point to readable PEM files. The server validates these at startup.

**The private key's PEM label must match its encoding.** The edge takes the key's type from the label: `-----BEGIN PRIVATE KEY-----` is PKCS#8, `-----BEGIN RSA PRIVATE KEY-----` is PKCS#1 RSA, `-----BEGIN EC PRIVATE KEY-----` is SEC1 EC. A key whose label names another encoding (a PKCS#8 key under `BEGIN RSA PRIVATE KEY`, say) does not load, and the edge stops at startup with `Failed to load TLS cert/key`. v0.117.0 read the type from the key itself, so such a file loaded there. Keys OpenSSL writes (`openssl req`, as above, or `openssl genpkey`) carry the right label. To repair one, rewrite it as PKCS#8 under `BEGIN PRIVATE KEY`:

```bash
openssl pkey -in key.pem -out key-fixed.pem
```

That reads a PKCS#8 key under any of the three labels, and an RSA or EC key under its own. If it cannot read the key, the file holds an RSA (PKCS#1) or EC (SEC1) key under another type's label, typically `BEGIN PRIVATE KEY`. Give it back its own label as you convert it: try the RSA line, and if that fails too, the EC one. A wrong guess fails and writes nothing.

```bash
sed -E 's/^-----(BEGIN|END) .*PRIVATE KEY-----/-----\1 RSA PRIVATE KEY-----/' key.pem | openssl pkey -out key-fixed.pem
sed -E 's/^-----(BEGIN|END) .*PRIVATE KEY-----/-----\1 EC PRIVATE KEY-----/' key.pem | openssl pkey -out key-fixed.pem
```

Then point `server.tls.key_path` at `key-fixed.pem`, or copy it over `key.pem` (only when the key has a file of its own — copied over a combined certificate-and-key PEM it would drop the certificate). `openssl` writes the new file readable by its owner only, and the packaged unit runs the edge as user `bilbycast`; copying it over the old file keeps that file's owner and mode.

### Verifying TLS

```bash
curl --cacert cert.pem https://localhost:8443/health

# Or skip verification for self-signed certs (development only)
curl -k https://localhost:8443/health
```

---

## Auth Configuration Reference

The `auth` block is an optional sub-object of `server`. It is stored in `secrets.json` (not `config.json`) since it contains the JWT signing secret and client credentials. When first setting up auth, you can place it in `config.json` for convenience — it will be automatically migrated to `secrets.json` on first startup.

```json
{
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080,
    "auth": {
      "enabled": true,
      "jwt_secret": "a-secret-that-is-at-least-32-characters-long-for-security",
      "token_lifetime_secs": 3600,
      "public_metrics": true,
      "token_rate_limit_per_minute": 10,
      "clients": [
        {
          "client_id": "admin-client",
          "client_secret": "strong-random-secret-here",
          "role": "admin"
        },
        {
          "client_id": "monitoring-system",
          "client_secret": "another-strong-secret",
          "role": "monitor"
        }
      ]
    }
  }
}
```

### Auth fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | boolean | - | Master switch. When `false`, auth middleware is a no-op. |
| `jwt_secret` | string | - | HMAC-SHA256 secret for signing/verifying JWTs. Must be at least 32 characters. |
| `token_lifetime_secs` | integer | `3600` | Token validity duration in seconds (default: 1 hour). |
| `public_metrics` | boolean | `true` | When `true`, `/metrics` and `/health` are accessible without auth. When `false`, `/metrics` requires a valid JWT. |
| `nmos_require_auth` | boolean (optional) | *unset* | Overrides the default. When unset and `enabled: true`, NMOS IS-04/IS-05/IS-08 require JWT Bearer auth. Set to `false` to explicitly leave NMOS public even when auth is enabled (a `SECURITY:` warning is logged). Set to `true` for documentation parity with the default. When `enabled: false`, NMOS stays public regardless. |
| `token_rate_limit_per_minute` | integer | `10` | Maximum OAuth token requests per minute per IP address. Set to `0` to disable rate limiting. |
| `clients` | array | - | List of registered OAuth clients. At least one client must be configured when auth is enabled. |

### Client fields

| Field | Type | Description |
|-------|------|-------------|
| `client_id` | string | Unique identifier for this client. Cannot be empty. |
| `client_secret` | string | Secret used to authenticate. Cannot be empty. |
| `role` | string | Must be `"admin"` or `"monitor"`. |

### Validation rules

When `enabled: true`, the following validation rules are enforced at startup and during config changes:

- `jwt_secret` must be at least 32 characters.
- At least one client must be configured.
- Each client's `client_id` and `client_secret` must be non-empty.
- Each client's `role` must be exactly `"admin"` or `"monitor"`.
- If `nmos_require_auth` is `true` but `enabled` is `false`, a warning is logged and NMOS endpoints remain public.
- If `enabled` is `true` and `nmos_require_auth` is explicitly `false`, a loud `SECURITY:` warning is logged at startup — NMOS endpoints will be reachable unauthenticated.
- If `enabled` is `true` and `nmos_require_auth` is unset, an info line is logged noting that NMOS auth is active by default.

---

## Getting Started with API Security

### Step 1: Generate a JWT secret

Generate a strong random secret (at least 32 characters, 64+ recommended):

```bash
openssl rand -base64 48
# Example output: K7nXp2qR8vF3mBwYd0hL5jZ1tA6gCeHsN9uIoP4xWkQrJfMaVbDcEiGyTlUwSzO
```

### Step 2: Add auth configuration

Edit your `config.json`:

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080,
    "auth": {
      "enabled": true,
      "jwt_secret": "K7nXp2qR8vF3mBwYd0hL5jZ1tA6gCeHsN9uIoP4xWkQrJfMaVbDcEiGyTlUwSzO",
      "token_lifetime_secs": 3600,
      "public_metrics": true,
      "clients": [
        {
          "client_id": "admin",
          "client_secret": "change-me-to-a-strong-random-secret",
          "role": "admin"
        },
        {
          "client_id": "grafana",
          "client_secret": "grafana-read-only-secret",
          "role": "monitor"
        }
      ]
    }
  },
  "flows": []
}
```

### Step 3: Start the server

```bash
./bilbycast-edge --config config.json
```

You should see in the logs:
```
API authentication enabled: 2 client(s) configured
```

### Step 4: Obtain a token

```bash
TOKEN=$(curl -s -X POST http://localhost:8080/oauth/token \
  -H "Content-Type: application/json" \
  -d '{"grant_type":"client_credentials","client_id":"admin","client_secret":"change-me-to-a-strong-random-secret"}' \
  | jq -r '.access_token')

echo $TOKEN
```

### Step 5: Use the token

```bash
# This works
curl -H "Authorization: Bearer $TOKEN" http://localhost:8080/api/v1/flows

# This fails with 401
curl http://localhost:8080/api/v1/flows
# {"success":false,"error":"missing Authorization header"}
```

### Step 6: (Optional) Add TLS

```bash
# Build (TLS is included by default)
cargo build --release

# Generate certs
openssl req -x509 -newkey rsa:4096 -keyout key.pem -out cert.pem -days 365 -nodes \
  -subj "/CN=bilbycast-edge"
```

Add TLS to config:
```json
{
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8443,
    "tls": {
      "cert_path": "./cert.pem",
      "key_path": "./key.pem"
    },
    "auth": { ... }
  }
}
```

---

## Prometheus Integration

bilbycast-edge exposes a Prometheus-compatible `/metrics` endpoint.

### Scrape configuration

Add the following to your `prometheus.yml`:

```yaml
scrape_configs:
  - job_name: 'bilbycast-edge'
    scrape_interval: 5s
    static_configs:
      - targets: ['edge-host:8080']
```

### When public_metrics is true (default)

The `/metrics` endpoint requires no authentication. Prometheus can scrape it directly with no extra configuration.

### When public_metrics is false

You need to configure Prometheus with a Bearer token. First, create a `monitor` client and obtain a token. Then configure Prometheus:

```yaml
scrape_configs:
  - job_name: 'bilbycast-edge'
    scrape_interval: 5s
    scheme: https
    tls_config:
      insecure_skip_verify: true  # only for self-signed certs
    authorization:
      type: Bearer
      credentials: 'eyJhbGciOi...'
    static_configs:
      - targets: ['edge-host:8443']
```

Since bilbycast-edge tokens expire (default: 1 hour), for long-running Prometheus scraping with auth-protected metrics, consider either:
- Setting a long `token_lifetime_secs` (e.g., `86400` for 24 hours) and using a script to refresh the token in the Prometheus config.
- Keeping `public_metrics: true` (the default), which is sufficient for most deployments since `/metrics` does not expose sensitive configuration data.

### Key metrics for alerting

```yaml
# Alert on zero bitrate (stream down)
- alert: BilbycastFlowDown
  expr: bilbycast_edge_flow_input_bitrate_bps == 0
  for: 30s

# Alert on packet loss
- alert: BilbycastPacketLoss
  expr: rate(bilbycast_edge_flow_input_packets_lost[5m]) > 0
  for: 1m

# Alert on TR-101290 errors
- alert: BilbycastTSErrors
  expr: rate(bilbycast_edge_tr101290_cc_errors_total[5m]) > 0
  for: 1m
```

---

## Grafana Integration

### With public metrics (default)

1. Add a Prometheus data source pointing to your Prometheus instance.
2. Create dashboards using `bilbycast_edge_*` metrics.

### With auth-protected JSON API

To use the bilbycast-edge JSON API directly as a Grafana data source (e.g., with the JSON API plugin):

1. Install the Grafana JSON API data source plugin.
2. Create a new data source with:
   - **URL:** `https://edge-host:8443`
   - **Custom HTTP Headers:** Add `Authorization` with value `Bearer <your-token>`
3. Use endpoints like `/api/v1/stats` for dashboard panels.

**Token management:** Grafana stores the Bearer token in its data source configuration. You will need to update the token when it expires. For a better experience, use the Prometheus approach with `public_metrics: true`.

---

## WebSocket Authentication

The WebSocket endpoint `/api/v1/ws/stats` follows the same auth middleware as other protected endpoints. The JWT must be provided during the WebSocket upgrade request.

### Method 1: Authorization header (preferred)

Most WebSocket client libraries support custom headers during the handshake:

```bash
wscat -c "wss://edge-host:8443/api/v1/ws/stats" \
  -H "Authorization: Bearer eyJhbGciOi..."
```

```javascript
// Node.js ws library
const ws = new WebSocket("wss://edge-host:8443/api/v1/ws/stats", {
  headers: { Authorization: "Bearer " + token }
});
```

### Method 2: Query parameter (browser workaround)

Browser `WebSocket` API does not support custom headers. If you need to connect from a browser, pass the token as a query parameter (requires application-level handling, not built into the default middleware):

```javascript
const ws = new WebSocket("wss://edge-host:8443/api/v1/ws/stats?token=" + token);
```

Note: Query parameter authentication is less secure than headers because tokens may appear in server logs and browser history. Use the header method when possible.

---

## Deployment Scenarios

| Scenario | Auth | TLS | public_metrics | Description |
|----------|------|-----|----------------|-------------|
| **Development / Lab** | Disabled | No | true | No security. All endpoints open. Quick setup for testing. |
| **Standalone appliance** | Enabled | Self-signed | true | JWT auth protects mutation endpoints. Prometheus scrapes metrics without auth. Self-signed TLS for encryption in transit. |
| **Small facility** | Enabled | CA-signed | true | CA-signed certificates. Admin and monitor clients for operators and dashboards. Prometheus scrapes public metrics. |
| **Enterprise / Multi-tenant** | Enabled | CA-signed | false | All endpoints behind auth including metrics. Separate clients per system (Grafana, automation, operators). Certificates from enterprise CA or Let's Encrypt. |

### Configuration for each scenario

**Development (no auth):**

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8080
  },
  "flows": []
}
```

**Standalone appliance:**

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
      "jwt_secret": "generate-a-64-char-random-string-here-using-openssl-rand-base64",
      "token_lifetime_secs": 3600,
      "public_metrics": true,
      "clients": [
        { "client_id": "admin", "client_secret": "strong-admin-secret", "role": "admin" },
        { "client_id": "dashboard", "client_secret": "dashboard-secret", "role": "monitor" }
      ]
    }
  },
  "flows": []
}
```

**Enterprise (everything locked down):**

```json
{
  "version": 2,
  "server": {
    "listen_addr": "0.0.0.0",
    "listen_port": 8443,
    "tls": {
      "cert_path": "/etc/pki/tls/certs/bilbycast.pem",
      "key_path": "/etc/pki/tls/private/bilbycast.key"
    },
    "auth": {
      "enabled": true,
      "jwt_secret": "use-openssl-rand-base64-64-to-generate-this-very-long-secret-string",
      "token_lifetime_secs": 1800,
      "public_metrics": false,
      "nmos_require_auth": true,
      "token_rate_limit_per_minute": 10,
      "clients": [
        { "client_id": "ops-admin", "client_secret": "secret-1", "role": "admin" },
        { "client_id": "automation", "client_secret": "secret-2", "role": "admin" },
        { "client_id": "grafana", "client_secret": "secret-3", "role": "monitor" },
        { "client_id": "prometheus", "client_secret": "secret-4", "role": "monitor" },
        { "client_id": "noc-dashboard", "client_secret": "secret-5", "role": "monitor" }
      ]
    }
  },
  "flows": []
}
```

---

## Security Best Practices

### JWT secret

- Use at least 64 characters of cryptographically random data (the minimum enforced is 32).
- Generate with: `openssl rand -base64 64`
- Store the config file with restricted permissions: `chmod 600 config.json`
- Do not commit secrets to version control.

### Client credentials

- Use unique, strong secrets for each client (at least 20 characters of random data).
- Use separate clients for each integration (Grafana, Prometheus, automation scripts, human operators).
- Use the `monitor` role for read-only integrations; only grant `admin` to systems that need to make changes.

### TLS certificates

- Use CA-signed certificates in production (Let's Encrypt is free and automated).
- Set up certificate auto-renewal (e.g., certbot with a cron job).
- Use port 8443 (or 443 with appropriate permissions) for HTTPS.
- TLS uses `rustls` (enabled by default), which supports TLS 1.2 and 1.3 only (no legacy TLS 1.0/1.1).

### Token lifetime

- Default is 3600 seconds (1 hour), which is reasonable for most use cases.
- For automation scripts that run continuously, consider longer lifetimes (e.g., 86400 for 24 hours) combined with token refresh logic.
- For interactive operator use, shorter lifetimes (1800 seconds / 30 minutes) reduce risk from token theft.

### NMOS endpoint security

- When `auth.enabled: true`, NMOS IS-04/IS-05/IS-08 endpoints require JWT Bearer auth by default. NMOS controllers must obtain a token from `/oauth/token` first, then include `Authorization: Bearer <token>` in all NMOS requests.
- If a deployment needs NMOS to stay unauthenticated for controller compatibility, set `nmos_require_auth: false` explicitly — a `SECURITY:` warning will be logged at startup so the choice is visible in operator logs.
- When `auth.enabled: false`, NMOS endpoints are public regardless of `nmos_require_auth`.
- Both `admin` and `monitor` roles have full access to NMOS endpoints (they are read-heavy with limited write operations via IS-05/IS-08 PATCH/POST).

### Network security

- Restrict API access to trusted networks using firewall rules.
- The monitor dashboard (if enabled) runs on a separate port and does not share auth with the API.
- The `/oauth/token` endpoint is rate-limited to 10 requests/minute per IP by default. Adjust `token_rate_limit_per_minute` or set to `0` to disable. When rate-limited, the endpoint returns HTTP 429 with a `Retry-After: 60` header.

### Config file security

- Infrastructure secrets (JWT secret, client credentials, tunnel encryption keys, TLS config) are stored in a separate `secrets.json` file, not in `config.json`.
- Flow-level user parameters (SRT passphrases, RTSP credentials, RTMP stream keys, bearer tokens, HLS auth tokens) stay in `config.json` so they are visible in the manager UI.
- `secrets.json` is automatically written with `0600` permissions (owner read/write only) on Unix.
- `config.json` contains operational configuration plus flow parameters. It is safe to inspect and back up (but note it contains user-configured credentials for protocols like SRT and RTSP).
- When the manager requests the node's config (`GetConfig`), infrastructure secrets are stripped before sending — the manager never receives `node_secret`, tunnel keys, or TLS/auth config. Flow parameters are included for UI visibility.
- Config changes via the API (PUT /api/v1/config) are persisted atomically: flow configs and operational fields to `config.json`, infrastructure secrets to `secrets.json` (write to temp file, then rename).
- A manager `update_config` push can **not** change this node's own `server.auth`, `server.tls` or `setup_token`. The edge drops manager-supplied values for exactly those three fields (`AppConfig::clear_node_local_secrets`) before merging its local secrets back in, so a compromised manager cannot switch off the node's API authentication. The guard is deliberately narrow: `tunnel_encryption_key` / `tunnel_bind_secret` (minted by the manager) and cellular uplink passwords (entered in the manager UI) are still accepted from a push, because those genuinely are manager-supplied.
- A local, admin-authenticated `PUT /api/v1/config` **keeps** every infrastructure secret its body leaves out, **removes** one it names `null` (except that a tunnel the body adds or changes is validated as on `POST /api/v1/tunnels`, and one left without the key its mode needs — relay: `tunnel_encryption_key`, direct: `tunnel_psk` — is refused 400), and **sets** one it names. `GET /api/v1/config` leaves them all out, so the body a client reads, edits and puts back keeps the node secret, `server.auth`, `server.tls` and the tunnel keys; it used to empty them all, and the next save with any secret in it stranded the node at its restart. A secret is kept only within a block the body keeps — `server`, the `manager` block, `nmos_registration`, a tunnel by its `id`, a cellular uplink by its `interface` — so a body that leaves the block out, or names it `null`, removes the block and its secrets. Unlike a manager push, the PUT may set `server.auth` and `server.tls`: they are this node's own API access, and the admin authenticated to that API owns them. The router resolves auth once, when it is built, so a change takes effect at the next restart -- not immediately. Omitting the block keeps the current auth; switching it off takes `"auth": null` or `"auth": {"enabled": false, "jwt_secret": "", "clients": []}`, and `"tls": null` turns the API's TLS off. A body that names `setup_token`, a value or `null`, is refused (400): the node mints that token itself, and re-opening the setup wizard is `setup_enabled: true`. How to remove each secret: [api-reference.md](api-reference.md#put-apiv1config).

---

## Future Roadmap

### External OAuth 2.0 / OpenID Connect

A future release may support delegating authentication to an external identity provider (e.g., Keycloak, Auth0, Azure AD) using standard OAuth 2.0 authorization code or token introspection flows. This would allow:
- Centralized user management
- Integration with enterprise SSO
- Token revocation via the IdP

### NMOS IS-10 (Authorization)

bilbycast-edge protects NMOS endpoints with JWT Bearer auth by default whenever `auth.enabled` is `true` (see [Auth Configuration Reference](#auth-configuration-reference)). This uses the same local JWT mechanism as the rest of the API. A future release may additionally implement AMWA NMOS IS-10 compatibility, allowing bilbycast-edge to validate authorization tokens issued by a central NMOS Authorization Server using JWKs (JSON Web Key Sets) for integration with facility-wide NMOS auth infrastructure.

### API key authentication

For simpler integrations that do not need OAuth flows, a future release may support static API keys as an alternative authentication method alongside JWT tokens.
