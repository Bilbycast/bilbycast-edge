// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use axum::routing::{delete, get, post, put};
use tokio::sync::{RwLock, broadcast};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::config::models::AppConfig;
use crate::engine::manager::FlowManager;
use crate::engine::resource_monitor::SystemResourceState;
use crate::manager::events::EventSender;
use crate::tunnel::manager::TunnelManager;

use super::auth::{self, AuthState};
use super::nmos_is05::Is05State;
use super::nmos_is08::Is08State;
use super::{flows, inputs, nmos, nmos_is05, nmos_is08, outputs, ptp, stats, tunnels, ws};

/// Shared application state accessible from all Axum handlers via [`axum::extract::State`].
#[derive(Clone)]
pub struct AppState {
    /// The current in-memory application configuration.
    pub config: Arc<RwLock<AppConfig>>,
    /// Filesystem path to the persisted `config.json` file.
    pub config_path: PathBuf,
    /// Filesystem path to the persisted `secrets.json` file.
    pub secrets_path: PathBuf,
    /// Handle to the flow engine manager.
    pub flow_manager: Arc<FlowManager>,
    /// Handle to the IP tunnel manager.
    pub tunnel_manager: Arc<TunnelManager>,
    /// Monotonic timestamp recorded at application startup.
    pub start_time: Instant,
    /// Broadcast channel sender for WebSocket stats.
    pub ws_stats_tx: broadcast::Sender<String>,
    /// Optional auth state (None = auth disabled).
    pub auth_state: Option<Arc<AuthState>>,
    /// NMOS IS-05 staged transport parameters.
    pub is05_state: Arc<Is05State>,
    /// NMOS IS-08 audio channel mapping state. Active map is persisted next
    /// to `config.json`; staged map is in-memory only.
    pub is08_state: Arc<Is08State>,
    /// WebRTC session registry for WHIP/WHEP endpoints (None when webrtc feature disabled).
    #[cfg(feature = "webrtc")]
    pub webrtc_sessions: Option<Arc<crate::api::webrtc::registry::WebrtcSessionRegistry>>,
    /// Manager event sender. Used by NMOS IS-05/IS-08 handlers to surface
    /// `nmos` lifecycle events (sender/receiver activations, channel-map
    /// stage/activate). `None` is tolerated so unit tests that build a
    /// minimal AppState don't need to plumb the channel.
    pub event_sender: Option<EventSender>,
    /// System resource state (CPU, RAM) for Prometheus metrics and API stats.
    pub resource_state: Arc<SystemResourceState>,
    /// Standby listener manager for passive-type inputs not assigned to flows.
    pub standby_listeners: Option<Arc<crate::engine::standby_listeners::StandbyListenerManager>>,
    /// Per-IP rate limiter for the `/oauth/token` endpoint (None = no limiting).
    pub token_rate_limiter: Option<Arc<auth::TokenEndpointRateLimiter>>,
    /// Device-local manager-link state. Written by the manager-client loop on
    /// connect/disconnect; read by the local `/health` endpoint + monitor
    /// dashboard so an operator at the device sees a lost manager link. This
    /// is a purely local indicator — it never rides the WS protocol and does
    /// not affect the health payload sent UP to the manager.
    pub manager_link: Arc<crate::manager::link_state::ManagerLinkState>,
    /// Live node-level PTP clock state, kept fresh by the node PTP monitor
    /// task (`engine::st2110::ptp::PtpStateReporter::spawn_node_monitor`).
    /// Read non-blocking by the Prometheus `/metrics` handler so a scrape
    /// never has to do its own `ptp4l` round-trip.
    pub ptp_node_state: crate::engine::st2110::ptp::PtpStateHandle,
    /// The API server's listeners as bound at start, which the IS-04 node
    /// resource advertises (`api::listen`). Not the live config's `server`
    /// block, which a push can change without rebinding anything.
    pub api_listen: Arc<super::listen::ApiListen>,
}

// ---------------------------------------------------------------------------
// Browser-origin policy
// ---------------------------------------------------------------------------
//
// The edge API used to run `CorsLayer::permissive()` — `Access-Control-Allow-
// Origin: *` plus `Access-Control-Allow-Methods: *` — on **every** route. Auth
// is off by default (`server.auth` is `None` in `ServerConfig::default`), so
// any web page the operator happened to load could
// `fetch('http://<edge>:8080/api/v1/config')`, read the response through the
// wildcard, and harvest the SRT passphrases / RTMP stream keys that live in
// `config.json` by design. The same wildcard made the NMOS write surface a
// browser target: a cross-origin `PATCH .../senders/{id}/staged` with
// `activate_immediate` re-points a live sender at an attacker-chosen address
// **and persists it to config.json** (`nmos_is05::patch_sender_staged`).
//
// CORS is a browser-only mechanism, so removing it costs nothing outside a
// browser: curl, Prometheus, and every native NMOS controller (Sony, Riedel,
// Lawo, the AMWA testing tool) never read these headers. The rest of the
// private API has no cross-origin browser consumer at all — the monitor
// dashboard fetches relative paths off its own port (`monitor::server`), the
// setup wizard fetches relative paths off this one, and the manager reaches
// the node over its outbound WebSocket, never from the browser.
//
// So instead of one blanket layer there are now exactly two, each scoped to
// the surface that genuinely has browser clients, and everything else — most
// importantly `/api/v1/config` — sends no `Access-Control-*` header at all,
// unmatched paths included (the router carries an explicit [`not_found`]
// fallback so a layered NMOS default fallback cannot answer `/nope` with a
// wildcard):
//
// - [`nmos_cors`] on `/x-nmos/**`. AMWA requires NMOS APIs to support CORS so
//   browser-hosted controllers can discover a node, and IS-04 discovery is
//   public by specification — but the wildcard covers **safe methods only**
//   unless `server.nmos_browser_control` names the controller's origin.
// - [`whip_whep_cors`] on the four WHIP / WHEP signalling routes. Browsers are
//   the documented client there and RFC 9725 requires preflight support.
//
// [`guard_cross_origin_write`] is the actual gate, and it sits on **both**
// mutation surfaces — `/x-nmos/**` and `/api/v1/**`. CORS alone stops a
// browser *reading* a response; it never stops the *write*, because a request
// with no non-safelisted header and no non-safelisted content type is
// "simple" and is never preflighted. `POST /api/v1/flows/{id}/stop` and
// `POST /api/v1/config/reload` take no body extractor, so before this guard
// any web page the operator loaded could take a live flow off air on an
// auth-off node (the shipped default) — strictly worse than re-pointing one
// IS-05 sender, and the reason the guard is not NMOS-only.
//
// RESIDUAL RISK, stated plainly: this is *mitigated-partially*, not closed.
// IS-05 / IS-08 writes remain unauthenticated by specification on auth-off
// nodes — anything on the LAN that is not a browser can still drive them —
// and when auth is on, a `monitor`-role token is enough to re-point a live
// sender, because NMOS connection management deliberately does not require
// the `admin` role. The AMWA NMOS Testing Tool has **not** been run against
// this change (no network-isolated bench for it here); its generic CORS check
// asserts that an `OPTIONS` advertises the methods a resource supports, which
// the default policy does not do for `.../staged` PATCH. `nmos_browser_control`
// is the supported way to restore that.

/// Request headers that only a browser sends. Every current browser stamps
/// `Sec-Fetch-*` on **every** request it issues, same-origin ones included;
/// curl, the AMWA testing tool and native NMOS controllers stamp none.
///
/// This is what closes the DNS-rebinding path that an `Origin` vs `Host`
/// comparison cannot: under rebinding both headers name the attacker's own
/// domain and therefore agree, so a same-origin test passes a forgery. Keying
/// on "a browser issued this" instead of "the two headers disagree" refuses it
/// without touching the native path.
const BROWSER_FETCH_METADATA: [&str; 3] = ["sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest"];

/// Count of requests [`guard_cross_origin_write`] has refused, for the log
/// line. The `Origin` is deliberately **not** logged: it is remote-controlled
/// and one forged request per log line is a journal-amplification primitive on
/// a box whose disk carries media.
static CROSS_ORIGIN_REFUSALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Browser origins allowed to issue state-changing requests to the surface
/// this policy is attached to.
///
/// Built once in [`build_router`] and cloned into the guard as its axum
/// `State`; read-only thereafter, so the guard takes no lock and allocates
/// nothing per request beyond the refused-request path.
#[derive(Clone)]
struct BrowserWritePolicy {
    allowed_origins: Arc<[String]>,
}

impl Default for BrowserWritePolicy {
    /// The shipped default: no browser may write.
    fn default() -> Self {
        Self::new(&[])
    }
}

impl BrowserWritePolicy {
    /// Policy admitting the listed origins. An empty list refuses every
    /// browser-issued state change, which is the shipped default.
    fn new(origins: &[String]) -> Self {
        Self {
            allowed_origins: origins.into(),
        }
    }

    /// True when the operator explicitly listed this origin.
    fn permits(&self, origin: &str) -> bool {
        self.allowed_origins
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(origin))
    }

    /// True when at least one origin is allowed to write from a browser.
    fn grants_browser_writes(&self) -> bool {
        !self.allowed_origins.is_empty()
    }
}

/// Methods that cannot change state, and are therefore safe to answer for any
/// browser origin.
fn is_safe_method(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD || *method == Method::OPTIONS
}

/// The authority this request was addressed to.
///
/// Prefers the request URI's authority and falls back to the `Host` header.
/// Both are needed: axum-server negotiates ALPN `h2` first whenever
/// `server.tls` is set, and an HTTP/2 request carries its authority in the
/// `:authority` pseudo-header, which hyper surfaces on `req.uri()` and does
/// **not** mirror into a `Host` header. Reading `Host` alone therefore made
/// this inert on every TLS deployment.
fn request_authority(req: &Request) -> Option<&str> {
    req.uri()
        .authority()
        .map(axum::http::uri::Authority::as_str)
        .or_else(|| req.headers().get(header::HOST).and_then(|v| v.to_str().ok()))
}

/// True when an `Origin` header names the same authority the request was
/// addressed to, i.e. the request is same-origin.
///
/// Compares authorities verbatim after stripping the scheme. A same-origin
/// request that elides a default port (`http://edge` against an authority of
/// `edge:80`) is not recognised, which fails *closed*.
///
/// This is a **fallback**, not the primary test: it is only consulted for a
/// client that sends `Origin` but no `Sec-Fetch-*`, because two
/// attacker-controlled headers agreeing proves nothing under DNS rebinding —
/// see [`BROWSER_FETCH_METADATA`].
fn origin_matches_host(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    !authority.is_empty() && authority.eq_ignore_ascii_case(host)
}

/// CORS policy for `/x-nmos/**`.
///
/// Wildcard origin — required by AMWA and expected by browser-hosted NMOS
/// clients. `Accept`, `Content-Type` and `Authorization` are allowed
/// unconditionally: without `authorization` in the preflight response a
/// browser-hosted controller cannot attach a Bearer token, so an
/// auth-enabled node is unreachable from one **even for a `GET`** — an
/// earlier revision of this policy allowed `Accept` only and made the node
/// browser-unusable the moment auth was turned on.
///
/// `browser_control` mirrors `server.nmos_browser_control`. With no origins
/// configured the method list is the **safe** methods only, so a cross-origin
/// `PATCH .../staged` preflight finds no match and the browser never sends the
/// real request. With origins configured, `PATCH` / `POST` are advertised and
/// [`guard_cross_origin_write`] — not this layer — decides which origins may
/// actually use them; CORS cannot express a per-origin method set, and the
/// guard is the authoritative gate in either case.
///
/// Deliberately no `allow_credentials` — pairing it with a wildcard origin is
/// rejected by browsers anyway, and the edge authenticates with a Bearer
/// header rather than a cookie.
fn nmos_cors(browser_control: bool) -> CorsLayer {
    let methods = if browser_control {
        vec![
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::PATCH,
            Method::POST,
        ]
    } else {
        vec![Method::GET, Method::HEAD, Method::OPTIONS]
    };
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(methods)
        .allow_headers([header::ACCEPT, header::CONTENT_TYPE, header::AUTHORIZATION])
}

/// CORS policy for the WHIP / WHEP signalling endpoints.
///
/// WHIP publishers and WHEP viewers are browsers by design (RFC 9725 requires
/// a WHIP endpoint to answer preflight), and their `Content-Type:
/// application/sdp` is not a CORS-safelisted value, so **every** browser
/// request here is preflighted. Dropping CORS from these four routes would
/// break a documented, shipped consumer, so they keep the wildcard — narrowed
/// to what the protocol actually needs:
///
/// - methods POST (offer) and DELETE (session teardown);
/// - `Content-Type` and `Authorization` on the request, the latter because a
///   flow may carry a per-flow `bearer_token`;
/// - `Location` exposed on the response, because the client cannot tear its
///   own session down without reading it.
///
/// The risk profile is nothing like `/api/v1/config`: these endpoints return
/// an SDP answer, hold their own per-flow token check, and change no node
/// configuration.
#[cfg(feature = "webrtc")]
fn whip_whep_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
        .expose_headers([header::LOCATION])
}

/// Refuse **unauthenticated, browser-initiated, state-changing** requests.
///
/// Mounted on `/x-nmos/**` and on `/api/v1/**`, inside the auth layer on both
/// so it can read the [`auth::Claims`] the auth middleware inserts. It is the
/// authoritative gate, not defence in depth behind CORS: CORS is advisory and
/// only ever governs what a browser will *send*, and a state-changing request
/// carrying no non-safelisted header is "simple" — never preflighted, so a
/// CORS policy has no say in it at all.
///
/// Four deliberate pass-throughs keep real clients working:
/// - **Safe methods** pass. IS-04 discovery and every `GET` are unchanged.
/// - **Authenticated requests** pass. A validated [`auth::Claims`] means the
///   caller presented a Bearer token, which a foreign page cannot attach to a
///   request the browser makes on the operator's behalf. Note this branch is
///   reachable **only when `server.auth.enabled` is true** — with auth off,
///   [`auth::auth_middleware`] returns without inserting `Claims`, so on the
///   default configuration authentication is not an available escape hatch
///   and `server.nmos_browser_control` is the one that is.
/// - **An origin the operator listed** in `server.nmos_browser_control`
///   passes, on the NMOS surface. This is the supported way to run a
///   browser-hosted controller (sony/nmos-js and friends) against a node.
/// - **Requests that carry no browser fingerprint** pass: no `Sec-Fetch-*`
///   (see [`BROWSER_FETCH_METADATA`]) and either no `Origin` at all or an
///   `Origin` matching the authority they were addressed to. This is what
///   keeps an unauthenticated on-prem NMOS controller — the normal ST 2110
///   deployment — and every `curl` / manager / CI caller working exactly as
///   they do today.
async fn guard_cross_origin_write(
    State(policy): State<BrowserWritePolicy>,
    req: Request,
    next: Next,
) -> Response {
    if is_safe_method(req.method()) || req.extensions().get::<auth::Claims>().is_some() {
        return next.run(req).await;
    }

    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let from_browser = BROWSER_FETCH_METADATA
        .iter()
        .any(|name| req.headers().contains_key(*name));
    let listed = origin.as_deref().is_some_and(|o| policy.permits(o));
    let same_origin = origin
        .as_deref()
        .is_some_and(|o| origin_matches_host(o, request_authority(&req)));

    if listed || (!from_browser && (origin.is_none() || same_origin)) {
        return next.run(req).await;
    }

    // Nothing remote-controlled reaches this line. The route template and the
    // counter are ours. The method is remote-chosen and `http::Method` admits
    // any RFC 9110 token of *any* length — past 15 bytes `from_bytes` allocates
    // rather than rejecting — so only the four routed mutation verbs are
    // echoed and anything else collapses to a fixed string. The `Origin` is
    // remote-chosen too, and is dropped entirely rather than bounded: one
    // attacker-sized string per forged request is a journal-amplification
    // primitive on a box whose disk carries media.
    let refusals = CROSS_ORIGIN_REFUSALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("<unmatched>", axum::extract::MatchedPath::as_str);
    let method = req.method();
    let method = if *method == Method::POST {
        "POST"
    } else if *method == Method::PUT {
        "PUT"
    } else if *method == Method::PATCH {
        "PATCH"
    } else if *method == Method::DELETE {
        "DELETE"
    } else {
        "<other>"
    };
    tracing::warn!(
        "SECURITY: refused browser-initiated {method} {route} (refusal #{refusals} since boot) — \
         state changes are not reachable from a web page"
    );
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "success": false,
            "error": "browser-initiated state changes are refused; use a Bearer token, a \
                      non-browser client, or list the controller's origin in \
                      server.nmos_browser_control",
        })),
    )
        .into_response()
}

/// Refuse every non-safe method on `/api/v1/**` to a caller without the
/// `admin` role, whether or not the handler takes [`auth::RequireAdmin`].
///
/// This is the documented role rule — `GET` is any role, every mutation needs
/// `admin` — stated once for the whole private surface, keyed on the method
/// rather than on which sub-router a route was registered in. Without it the
/// rule was opt-in per handler: `PUT /api/v1/ptp`, `POST /api/v1/tunnels` and
/// `DELETE /api/v1/tunnels/{id}` never took the extractor, and a `monitor`
/// token ran all three. A route a `monitor` is meant to write must be mounted
/// outside [`private_api_layers`] on purpose; nothing inside it can opt out.
///
/// It keys "auth is off" on the auth state itself, not on missing
/// [`auth::Claims`] the way the extractor must: with auth on, a non-safe
/// request that arrives without `Claims` is refused. So if a later edit runs
/// this outside [`auth::auth_middleware`], it fails closed — admin writes come
/// back 403 and unauthenticated ones 403 instead of 401, which the tests on
/// the real router see — rather than silently admitting every token.
///
/// Every refusal is [`auth::admin_role_required`], the same body the
/// extractor sends. A `monitor` sending a method the path does not route gets
/// that 403 too, not the 405 an `admin` gets: `route_layer` wraps each path's
/// method-not-allowed fallback along with its handlers.
async fn require_admin_for_writes(
    State(auth): State<Option<Arc<AuthState>>>,
    req: Request,
    next: Next,
) -> Response {
    if auth.is_some()
        && !is_safe_method(req.method())
        && !req
            .extensions()
            .get::<auth::Claims>()
            .is_some_and(auth::is_admin)
    {
        return auth::admin_role_required();
    }
    next.run(req).await
}

/// Every layer the private `/api/v1` surface carries, in the one order that
/// works.
///
/// `route_layer` wraps inward-out, so the layer added first runs last. A
/// request therefore meets, from the outside in:
///
/// 1. [`auth::auth_middleware`] — 401 for a missing or invalid token, and the
///    [`auth::Claims`] the two layers inside it read;
/// 2. [`guard_cross_origin_write`] — 403 for a browser-initiated mutation that
///    carries no token (the auth-off case);
/// 3. [`require_admin_for_writes`] — 403 for a mutation by any role but
///    `admin`.
///
/// One function so [`build_router`] and the tests apply exactly the same
/// stack: the tests put a handler with no [`auth::RequireAdmin`] behind it.
fn private_api_layers(
    routes: Router<AppState>,
    auth_state: Option<Arc<AuthState>>,
    policy: BrowserWritePolicy,
) -> Router<AppState> {
    routes
        .route_layer(middleware::from_fn_with_state(
            auth_state.clone(),
            require_admin_for_writes,
        ))
        .route_layer(middleware::from_fn_with_state(
            policy,
            guard_cross_origin_write,
        ))
        .route_layer(middleware::from_fn_with_state(
            auth_state,
            auth::auth_middleware,
        ))
}

/// Explicit router-wide fallback.
///
/// Without one, `Router::merge` inherits the *layered* default fallback of
/// whichever sub-router was merged last, so `/x-nmos/**`'s CORS layer answered
/// unmatched paths — `OPTIONS /nope` came back `200` with
/// `Access-Control-Allow-Origin: *`. Harmless payload, but it contradicted the
/// policy this module states, and only existing routes were ever probed.
async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "success": false, "error": "not found" })),
    )
        .into_response()
}

/// Constructs the main Axum [`Router`] with all API routes, auth middleware, and layers.
///
/// When auth is enabled, the router is split into:
/// - **Public routes**: `/health`, `/oauth/token`, and optionally `/metrics` — no auth required
/// - **Read-only routes**: GET endpoints — require valid JWT (any role)
/// - **Admin routes**: POST/PUT/DELETE mutation endpoints — require `admin` role,
///   enforced for every non-safe method on the private surface by the
///   `require_admin_for_writes` router layer and again by each handler's
///   [`auth::RequireAdmin`]
///
/// When auth is disabled (no `auth` config or `enabled: false`), all routes are open.
/// NMOS (IS-05 / IS-08 connection management is any role by design) and the
/// WHIP/WHEP routes (any role, own per-flow token) sit on routers of their own
/// and carry no role layer.
///
/// Browser reachability is a separate axis from auth. Exactly two surfaces
/// emit any `Access-Control-*` header — `/x-nmos/**` and the four WHIP / WHEP
/// signalling routes (POST + DELETE). Everything else, `/api/v1/config` and
/// unmatched paths included, emits none. See the "Browser-origin policy"
/// section above.
///
/// `nmos_browser_control` is `server.nmos_browser_control` — the origins of
/// browser-hosted NMOS controllers permitted to drive connection management.
/// It is passed in rather than read off `state.config`, which is an
/// `RwLock` this synchronous function could only `try_read`: a fail-open
/// fallback on a security policy is not acceptable, and the sole caller
/// (`main.rs`) already holds the resolved `AppConfig`.
pub fn build_router(state: AppState, nmos_browser_control: &[String]) -> Router {
    let auth_state = state.auth_state.clone();
    let nmos_policy = BrowserWritePolicy::new(nmos_browser_control);
    // `/api/v1` has no browser client that writes: the monitor dashboard and
    // the setup wizard both fetch relative paths off their own origin and
    // neither touches this surface, so there is nothing to opt in.
    let private_api_policy = BrowserWritePolicy::default();

    // --- Public routes (never require auth) ---
    let public_routes = Router::new()
        .route("/health", get(stats::health))
        .route("/oauth/token", post(auth::oauth_token_handler));

    // --- Optionally public metrics ---
    let metrics_public = auth_state
        .as_ref()
        .map(|a| a.config.public_metrics)
        .unwrap_or(true);

    // Setup wizard routes (public, no auth — for initial provisioning)
    let public_routes = public_routes
        .route("/setup", get(crate::setup::handlers::setup_page).post(crate::setup::handlers::apply_setup))
        .route("/setup/status", get(crate::setup::handlers::setup_status));

    let public_routes = if metrics_public {
        public_routes.route("/metrics", get(stats::prometheus_metrics))
    } else {
        public_routes
    };

    // --- Protected routes (require valid JWT when auth enabled) ---
    // Read-only routes: any authenticated role (admin or monitor)
    let read_routes = Router::new()
        .route("/api/v1/inputs", get(inputs::list_inputs))
        .route("/api/v1/inputs/{input_id}", get(inputs::get_input))
        .route("/api/v1/outputs", get(outputs::list_outputs))
        .route("/api/v1/outputs/{output_id}", get(outputs::get_output))
        .route("/api/v1/flows", get(flows::list_flows))
        .route("/api/v1/flows/{flow_id}", get(flows::get_flow))
        .route("/api/v1/stats", get(stats::all_stats))
        .route("/api/v1/stats/{flow_id}", get(stats::flow_stats))
        .route("/api/v1/config", get(flows::get_config))
        .route("/api/v1/ptp", get(ptp::get_ptp))
        .route("/api/v1/ws/stats", get(ws::ws_stats_handler))
        .route("/api/v1/tunnels", get(tunnels::list_tunnels))
        .route("/api/v1/tunnels/{id}", get(tunnels::get_tunnel));

    // Add metrics under auth if not public
    let read_routes = if !metrics_public {
        read_routes.route("/metrics", get(stats::prometheus_metrics))
    } else {
        read_routes
    };

    // Write routes: require the admin role. `private_api_layers` refuses every
    // non-safe method to any other role (`require_admin_for_writes`), so a
    // route added here is covered whether or not its handler takes the
    // `RequireAdmin` extractor — each one does anyway, so the requirement is
    // stated where the handler is read and is checked before its body is
    // parsed.
    let write_routes = Router::new()
        .route("/api/v1/inputs", post(inputs::create_input))
        .route(
            "/api/v1/inputs/{input_id}",
            put(inputs::update_input).delete(inputs::delete_input),
        )
        .route("/api/v1/outputs", post(outputs::create_output))
        .route(
            "/api/v1/outputs/{output_id}",
            put(outputs::update_output).delete(outputs::delete_output),
        )
        .route("/api/v1/flows", post(flows::create_flow))
        .route(
            "/api/v1/flows/{flow_id}",
            put(flows::update_flow).delete(flows::delete_flow),
        )
        .route(
            "/api/v1/flows/{flow_id}/assembly",
            put(flows::update_flow_assembly),
        )
        .route("/api/v1/flows/{flow_id}/start", post(flows::start_flow))
        .route("/api/v1/flows/{flow_id}/stop", post(flows::stop_flow))
        .route("/api/v1/flows/{flow_id}/restart", post(flows::restart_flow))
        .route("/api/v1/flows/{flow_id}/outputs", post(flows::add_output))
        .route(
            "/api/v1/flows/{flow_id}/outputs/{output_id}",
            delete(flows::remove_output),
        )
        .route(
            "/api/v1/flows/{flow_id}/activate-input",
            post(flows::activate_input),
        )
        .route(
            "/api/v1/outputs/{output_id}/active",
            post(flows::set_output_active),
        )
        .route("/api/v1/config", put(flows::replace_config))
        .route("/api/v1/config/reload", post(flows::reload_config))
        .route("/api/v1/ptp", put(ptp::put_ptp))
        .route("/api/v1/tunnels", post(tunnels::create_tunnel))
        .route("/api/v1/tunnels/{id}", delete(tunnels::delete_tunnel));

    // WHIP/WHEP routes (feature-gated).
    //
    // These are the ONE part of `/api/v1` that a browser is *supposed* to
    // reach cross-origin: WHIP publishers and WHEP viewers are documented,
    // shipped consumers (`docs/supported-protocols.md`), and a player page is
    // essentially never served from the edge's own origin. They carry their
    // own per-flow `bearer_token` check, exchange SDP rather than node
    // configuration, and mutate no config — so they keep a CORS layer of their
    // own while the rest of the private API has none. See [`whip_whep_cors`].
    // WHIP/WHEP is built as its own router and merged at TOP level, never into
    // `write_routes`.
    //
    // `route_layer` wraps inward-out: a layer added later sits OUTSIDE one
    // added earlier. Merging these routes into `write_routes` therefore put
    // `protected_routes`' auth middleware outside this router's CORS layer, so
    // a browser's `OPTIONS` preflight was answered 401 by the auth middleware
    // before the CORS layer ever saw it — which breaks every browser WHEP
    // player against an auth-enabled node. Keeping the router separate lets it
    // carry its own auth INSIDE its own CORS, which is the ordering
    // `nmos_routes` already uses.
    //
    // That auth is `whip_whep_auth`, mounted once per surface so that every
    // route of a surface — the session `DELETE` as much as the offer — is
    // held to the same flow's token: the WHIP input's on `/whip`, the WHEP
    // output's on `/whep`, else the node's JWT rule.
    #[cfg(feature = "webrtc")]
    let whip_whep_routes = {
        use crate::api::webrtc::handlers;
        use crate::api::webrtc::registry::Signalling;
        let admitted = |surface: Signalling, routes: Router<AppState>| {
            routes.route_layer(middleware::from_fn_with_state(
                (state.clone(), surface),
                handlers::whip_whep_auth,
            ))
        };
        let whip = Router::new()
            .route("/api/v1/flows/{flow_id}/whip", post(handlers::whip_offer))
            .route("/api/v1/flows/{flow_id}/whip/{session_id}", delete(handlers::whip_delete));
        let whep = Router::new()
            .route("/api/v1/flows/{flow_id}/whep", post(handlers::whep_offer))
            .route("/api/v1/flows/{flow_id}/whep/{session_id}", delete(handlers::whep_delete));
        Router::new()
            .merge(admitted(Signalling::Whip, whip))
            .merge(admitted(Signalling::Whep, whep))
            .layer(whip_whep_cors())
    };

    // Combine protected routes with the auth middleware, the cross-origin
    // write guard and the admin-role layer — see `private_api_layers` for the
    // order, which is the only one that works.
    //
    // The guard sits inside auth so it can read the `Claims` auth inserts —
    // the ordering `nmos_routes` uses. It is on `/api/v1` and not only on
    // `/x-nmos/**` because the damage here is worse: `POST
    // /api/v1/flows/{id}/stop` and `POST /api/v1/config/reload` take no body
    // extractor, so they are CORS-*simple* requests that no preflight ever
    // sees, and the role check passes when auth is off (the shipped default).
    // Any web page the operator loaded could take a live flow off air. The
    // WHIP/WHEP sub-router is deliberately merged at top level and NOT caught
    // by this — cross-origin POST/DELETE from a player page is its documented
    // mode of operation, any role may use it, and it carries its own per-flow
    // `bearer_token` check.
    //
    // The layers are applied after the merge, so a path registered in both
    // `read_routes` and `write_routes` has every method — and its 405
    // fallback — wrapped by all three.
    let protected_routes = private_api_layers(
        Router::new().merge(read_routes).merge(write_routes),
        auth_state.clone(),
        private_api_policy,
    );

    // NMOS IS-04, IS-05, and IS-08 routes — optionally protected by JWT auth.
    // Default is public (no auth) for backward compatibility with NMOS controllers.
    let nmos_routes = Router::new()
        .nest("/x-nmos/node/v1.3", nmos::nmos_node_router())
        .nest("/x-nmos/connection/v1.1", nmos_is05::nmos_connection_router())
        .nest("/x-nmos/channelmapping/v1.0", nmos_is08::nmos_is08_router())
        // Innermost of the three NMOS layers: it reads the Claims that the
        // auth middleware inserts, so it must run after it.
        .route_layer(middleware::from_fn_with_state(
            nmos_policy.clone(),
            guard_cross_origin_write,
        ));

    let nmos_routes = if auth_state
        .as_ref()
        .is_some_and(|a| a.config.nmos_require_auth_effective())
    {
        tracing::info!("NMOS endpoints require JWT Bearer authentication");
        nmos_routes.route_layer(middleware::from_fn_with_state(
            auth_state.clone(),
            auth::auth_middleware,
        ))
    } else {
        nmos_routes
    };

    // Outermost NMOS layer, so a preflight is answered before auth or the
    // write guard — a preflight carries no credentials and must not 401.
    let nmos_routes = nmos_routes.layer(nmos_cors(nmos_policy.grants_browser_writes()));

    // Merge everything.
    //
    // Note the absence of a router-wide CORS layer: only `/x-nmos/**` and the
    // WHIP/WHEP routes send any `Access-Control-*` header. The explicit
    // `.fallback` is part of that: `Router::merge` otherwise adopts the
    // *layered* default fallback of the last-merged sub-router, which put a
    // CORS layer on every unmatched path. See the "Browser-origin policy"
    // section above.
    let app = Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .merge(nmos_routes);
    #[cfg(feature = "webrtc")]
    let app = app.merge(whip_whep_routes);
    app.fallback(not_found)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod browser_origin_tests {
    //! The edge API shipped `CorsLayer::permissive()` on every route while
    //! auth is off by default, which made `GET /api/v1/config` (SRT
    //! passphrases, RTMP stream keys) readable by any web page the operator
    //! loaded, and made the IS-05 activation surface — which re-points a live
    //! sender and persists the change — reachable from one too.
    //!
    //! These tests drive the real router over a real socket, because the
    //! defect was in *layer composition*, not in any single function: the
    //! wildcard came from a layer at the bottom of `build_router`, and the
    //! NMOS read surface has to keep its wildcard while the write surface
    //! loses it.

    use super::*;
    use crate::config::models::AppConfig;
    use std::net::SocketAddr;

    const EVIL: &str = "https://evil.example";
    /// Any syntactically valid UUID; no sender by this id exists, so a request
    /// that survives the guard lands on the handler's 404 — which is exactly
    /// the signal that distinguishes "refused" from "reached the handler".
    const UNKNOWN_SENDER: &str = "11111111-2222-3333-4444-555555555555";
    /// ≥ 32 chars, as `validate_config` requires of a real one.
    const JWT_SECRET: &str = "test-jwt-secret-at-least-32-chars-long";
    /// Stands in for a browser-hosted NMOS controller (sony/nmos-js).
    const CONTROLLER: &str = "https://nmos-js.example.tv";

    /// An auth-off [`AppState`] over `dir`, running nothing. Other modules'
    /// handler tests build on it too.
    pub(crate) fn test_state(dir: &std::path::Path) -> AppState {
        let stats = std::sync::Arc::new(crate::stats::collector::StatsCollector::new());
        let (event_sender, rx) = crate::manager::events::event_channel();
        // Keep the receiver alive so best-effort emits aren't send errors.
        Box::leak(Box::new(rx));
        let resource_state =
            std::sync::Arc::new(crate::engine::resource_monitor::SystemResourceState::new());
        let flow_manager = std::sync::Arc::new(FlowManager::new(
            stats,
            false,
            event_sender.clone(),
            resource_state.clone(),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let (ws_stats_tx, _ws_rx) = broadcast::channel(4);
        AppState {
            config: Arc::new(RwLock::new(AppConfig::default())),
            config_path: dir.join("config.json"),
            secrets_path: dir.join("secrets.json"),
            flow_manager,
            tunnel_manager: Arc::new(TunnelManager::new(event_sender.clone())),
            start_time: Instant::now(),
            ws_stats_tx,
            // Auth disabled — the shipped default, and the condition under
            // which the wildcard was exploitable.
            auth_state: None,
            is05_state: Arc::new(Is05State::new()),
            is08_state: Is08State::load_or_default(dir.join("nmos_channel_map.json")),
            #[cfg(feature = "webrtc")]
            webrtc_sessions: None,
            event_sender: Some(event_sender),
            resource_state,
            standby_listeners: None,
            token_rate_limiter: None,
            manager_link: crate::manager::link_state::ManagerLinkState::new(false),
            ptp_node_state: crate::engine::st2110::ptp::PtpStateHandle::new(0),
            api_listen: Arc::new(
                crate::api::listen::ApiListen::from_server(&Default::default())
                    .expect("the default bind parses"),
            ),
        }
    }

    /// Turn auth on for a fixture state, exactly as `main.rs` does from
    /// `server.auth`. `nmos_require_auth` is left unset, so NMOS inherits the
    /// secure-by-default `true`.
    fn with_auth(mut state: AppState) -> AppState {
        state.auth_state = Some(Arc::new(auth::AuthState::new(auth::AuthConfig {
            enabled: true,
            jwt_secret: JWT_SECRET.to_string(),
            token_lifetime_secs: 3600,
            clients: vec![auth::AuthClient {
                client_id: "ci".into(),
                client_secret: "ci-secret".into(),
                role: "admin".into(),
            }],
            public_metrics: true,
            nmos_require_auth: None,
            token_rate_limit_per_minute: 10,
        })));
        state
    }

    /// Mint a valid Bearer token carrying `role` for the auth-enabled fixture.
    fn token_for(role: &str) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        auth::jwt_encode(
            &auth::Claims {
                sub: "ci".into(),
                role: role.into(),
                iat: now,
                exp: now + 3600,
                iss: "bilbycast-edge".into(),
            },
            JWT_SECRET.as_bytes(),
        )
        .expect("encode")
    }

    /// Mint a valid admin Bearer token for the auth-enabled fixture.
    fn admin_token() -> String {
        token_for("admin")
    }

    /// Bind the real router on an ephemeral loopback port and return its base
    /// URL. The `TempDir` is returned so the caller keeps it alive.
    async fn serve() -> (String, tempfile::TempDir) {
        serve_with(false, &[]).await
    }

    /// As [`serve`], but lets a test pick the two axes the shipped default
    /// pins: whether `server.auth` is on, and which browser origins
    /// `server.nmos_browser_control` admits.
    async fn serve_with(
        auth_enabled: bool,
        nmos_browser_control: &[String],
    ) -> (String, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_state(dir.path());
        let state = if auth_enabled { with_auth(state) } else { state };
        (serve_state(state, nmos_browser_control).await, dir)
    }

    /// Bind the real router over `state` on an ephemeral loopback port and
    /// return its base URL.
    async fn serve_state(state: AppState, nmos_browser_control: &[String]) -> String {
        let router = build_router(state, nmos_browser_control);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        format!("http://{addr}")
    }

    fn header(resp: &reqwest::Response, name: &str) -> Option<String> {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    }

    // ── The private API must not be readable cross-origin ──

    #[tokio::test]
    async fn private_api_sends_no_cors_header() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        // `/api/v1/config` is the one that leaks credentials, but the whole
        // private surface is covered — a wildcard on `/oauth/token` would let
        // a foreign page mint tokens once auth is enabled.
        for path in [
            "/api/v1/config",
            "/api/v1/stats",
            "/api/v1/inputs",
            "/health",
            "/metrics",
            // An unmatched path. `Router::merge` adopts the *layered* default
            // fallback of the last sub-router merged, so before the explicit
            // `.fallback(not_found)` this answered with the NMOS (or WHIP)
            // CORS layer's wildcard — the module comment claimed "everything
            // else emits none" while only existing routes were ever probed.
            "/nope",
        ] {
            let resp = client
                .get(format!("{base}{path}"))
                .header("origin", EVIL)
                .send()
                .await
                .expect("request");
            assert_eq!(
                header(&resp, "access-control-allow-origin"),
                None,
                "{path} must not tell a browser that {EVIL} may read its body"
            );
        }

        let resp = client
            .request(reqwest::Method::OPTIONS, format!("{base}/nope"))
            .header("origin", EVIL)
            .header("access-control-request-method", "GET")
            .send()
            .await
            .expect("request");
        assert_eq!(
            header(&resp, "access-control-allow-origin"),
            None,
            "an unmatched path must not answer a preflight at all"
        );
        assert_eq!(header(&resp, "access-control-allow-methods"), None);
    }

    #[tokio::test]
    async fn private_api_preflight_grants_nothing() {
        let (base, _dir) = serve().await;
        let resp = reqwest::Client::new()
            .request(reqwest::Method::OPTIONS, format!("{base}/api/v1/config"))
            .header("origin", EVIL)
            .header("access-control-request-method", "PUT")
            .send()
            .await
            .expect("request");
        assert_eq!(header(&resp, "access-control-allow-origin"), None);
        assert_eq!(header(&resp, "access-control-allow-methods"), None);
    }

    // ── NMOS discovery stays browser-reachable (AMWA requires CORS) ──

    #[tokio::test]
    async fn nmos_discovery_keeps_its_wildcard() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        for path in [
            "/x-nmos/node/v1.3/self",
            "/x-nmos/connection/v1.1/single/senders",
            "/x-nmos/channelmapping/v1.0/io",
        ] {
            let resp = client
                .get(format!("{base}{path}"))
                .header("origin", EVIL)
                .send()
                .await
                .expect("request");
            assert_eq!(
                header(&resp, "access-control-allow-origin").as_deref(),
                Some("*"),
                "{path} is public by NMOS specification and must stay readable \
                 by a browser-hosted controller"
            );
        }
    }

    #[tokio::test]
    async fn nmos_read_preflight_is_granted() {
        let (base, _dir) = serve().await;
        let resp = reqwest::Client::new()
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/x-nmos/node/v1.3/self"),
            )
            .header("origin", EVIL)
            .header("access-control-request-method", "GET")
            .send()
            .await
            .expect("request");
        let methods = header(&resp, "access-control-allow-methods")
            .unwrap_or_default()
            .to_ascii_uppercase();
        assert!(
            methods.contains("GET"),
            "NMOS GET preflight must succeed, got '{methods}'"
        );
    }

    // ── IS-04 /self names the API where it really listens ──

    /// `/self` names every address the API was bound to, with the scheme TLS
    /// gives it, and is the very resource the registration client posts
    /// (`nmos::build_node_value`). The live config's `server` block is not
    /// consulted: here it holds a legacy `listen_addr` of 127.0.0.1 on plain
    /// HTTP, as a push changing `server` would leave it until the restart.
    /// `/self` used to report exactly that — `listen_addr`, `http` — whatever
    /// the bind list and TLS said.
    #[tokio::test]
    async fn nmos_self_names_the_bound_addresses_and_scheme() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = test_state(dir.path());
        let bound = crate::config::models::ServerConfig {
            listen_addr: "127.0.0.1".into(),
            listen_addrs: Some(vec!["192.0.2.10".into(), "[2001:db8::10]".into()]),
            listen_port: 8443,
            tls: Some(crate::config::models::TlsConfig {
                cert_path: "/etc/bilbycast/cert.pem".into(),
                key_path: "/etc/bilbycast/key.pem".into(),
            }),
            ..Default::default()
        };
        state.api_listen = Arc::new(
            crate::api::listen::ApiListen::from_server(&bound).expect("bind list"),
        );
        {
            let mut config = state.config.write().await;
            config.server.listen_addr = "127.0.0.1".into();
            config.server.listen_addrs = None;
            config.server.listen_port = 8080;
            config.server.tls = None;
        }
        let base = serve_state(state.clone(), &[]).await;
        let body: serde_json::Value = reqwest::get(format!("{base}/x-nmos/node/v1.3/self"))
            .await
            .expect("request")
            .json()
            .await
            .expect("json");

        let scheme = if cfg!(feature = "tls") { "https" } else { "http" };
        assert_eq!(body["href"], format!("{scheme}://192.0.2.10:8443/x-nmos/node/v1.3/"));
        assert_eq!(
            body["api"]["endpoints"],
            serde_json::json!([
                { "host": "192.0.2.10", "port": 8443, "protocol": scheme },
                { "host": "2001:db8::10", "port": 8443, "protocol": scheme },
            ])
        );

        let version = body["version"].as_str().expect("version").to_owned();
        let config = state.config.read().await;
        assert_eq!(
            body,
            nmos::build_node_value(&config, &version, &state.api_listen.advertised()),
            "/self and the registration body come from one builder"
        );
    }

    // ── …but the NMOS write surface does not ──

    #[tokio::test]
    async fn nmos_write_preflight_is_refused() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        for (path, method) in [
            (
                format!("/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"),
                "PATCH",
            ),
            (
                "/x-nmos/channelmapping/v1.0/map/activate".to_string(),
                "POST",
            ),
        ] {
            let resp = client
                .request(reqwest::Method::OPTIONS, format!("{base}{path}"))
                .header("origin", EVIL)
                .header("access-control-request-method", method)
                .send()
                .await
                .expect("request");
            let methods = header(&resp, "access-control-allow-methods")
                .unwrap_or_default()
                .to_ascii_uppercase();
            assert!(
                !methods.contains(method) && !methods.contains('*'),
                "{path} preflight must not grant {method} to a foreign origin, \
                 got '{methods}'"
            );
        }
    }

    #[tokio::test]
    async fn unauthenticated_cross_origin_nmos_write_is_refused() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();

        let resp = client
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("origin", EVIL)
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[{"destination_ip":"203.0.113.9"}]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            403,
            "an IS-05 activation carrying a foreign browser Origin must never \
             reach the handler"
        );

        let resp = client
            .post(format!("{base}/x-nmos/channelmapping/v1.0/map/activate"))
            .header("origin", EVIL)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            403,
            "the guard must cover IS-08 activation too"
        );
    }

    // ── Native controllers keep working ──

    #[tokio::test]
    async fn nmos_write_without_an_origin_header_reaches_the_handler() {
        let (base, _dir) = serve().await;
        let resp = reqwest::Client::new()
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[{"destination_ip":"203.0.113.9"}]}"#)
            .send()
            .await
            .expect("request");
        // 404: no such sender on this node. The point is that it is the
        // handler answering, not the guard — a Sony / Riedel / Lawo
        // controller sends no Origin and must be untouched by this change.
        assert_eq!(
            resp.status().as_u16(),
            404,
            "a non-browser IS-05 controller must not be refused"
        );
    }

    #[tokio::test]
    async fn same_origin_nmos_write_reaches_the_handler() {
        let (base, _dir) = serve().await;
        let host = base.trim_start_matches("http://").to_string();
        let resp = reqwest::Client::new()
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("origin", format!("http://{host}"))
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 404);
    }

    // ── WHIP / WHEP keep the browser access they are documented to have ──

    /// `docs/supported-protocols.md` sells WHIP ingest "from OBS, browsers"
    /// and WHEP playout to "browser viewers". A player page is essentially
    /// never on the edge's own origin, and `application/sdp` is not a
    /// CORS-safelisted content type, so every browser request here is
    /// preflighted — dropping CORS from these routes would silently break a
    /// shipped feature.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn whip_whep_preflight_is_granted() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        for (path, method) in [
            ("/api/v1/flows/f1/whep", "POST"),
            ("/api/v1/flows/f1/whep/s1", "DELETE"),
            ("/api/v1/flows/f1/whip", "POST"),
            ("/api/v1/flows/f1/whip/s1", "DELETE"),
        ] {
            let resp = client
                .request(reqwest::Method::OPTIONS, format!("{base}{path}"))
                .header("origin", "https://player.example")
                .header("access-control-request-method", method)
                .header("access-control-request-headers", "content-type,authorization")
                .send()
                .await
                .expect("request");
            assert_eq!(
                header(&resp, "access-control-allow-origin").as_deref(),
                Some("*"),
                "{path} must stay reachable from a browser player page"
            );
            let methods = header(&resp, "access-control-allow-methods")
                .unwrap_or_default()
                .to_ascii_uppercase();
            assert!(
                methods.contains(method),
                "{path} preflight must grant {method}, got '{methods}'"
            );
            let allowed = header(&resp, "access-control-allow-headers")
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                allowed.contains("content-type") && allowed.contains("authorization"),
                "WHIP/WHEP need application/sdp plus the per-flow bearer token, \
                 got '{allowed}'"
            );
        }
    }

    /// A WHIP/WHEP client cannot tear its own session down without reading the
    /// `Location` header off the 201, so it has to stay exposed.
    ///
    /// This also pins the other half of the carve-out, which a preflight test
    /// cannot reach: `OPTIONS` is a safe method and passes
    /// [`guard_cross_origin_write`] unconditionally, so a green preflight says
    /// nothing about the **real** request. A browser stamps `Sec-Fetch-*` on
    /// that POST, which is precisely the fingerprint the guard refuses
    /// everywhere else — so if `whip_whep_routes` ever stopped being merged at
    /// top level and picked the guard up, every browser player would break
    /// with a 403 while both preflight tests stayed green.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn whip_whep_expose_location() {
        let (base, _dir) = serve().await;
        // `Access-Control-Expose-Headers` rides the *actual* response, never
        // the preflight, so this has to be a real POST. Flow `f1` is not
        // running in this fixture, so the handler answers 404 — the header is
        // what is under test, not the status.
        let resp = reqwest::Client::new()
            .post(format!("{base}/api/v1/flows/f1/whep"))
            .header("origin", "https://player.example")
            .header("sec-fetch-site", "cross-site")
            .header("sec-fetch-mode", "cors")
            .header("sec-fetch-dest", "empty")
            .header("content-type", "application/sdp")
            .body("v=0\r\n")
            .send()
            .await
            .expect("request");
        assert_ne!(
            resp.status().as_u16(),
            403,
            "the real browser POST — not just its preflight — must reach the \
             WHIP/WHEP handler; a 403 here means the cross-origin write guard \
             caught the carve-out and every browser player is broken"
        );
        let exposed = header(&resp, "access-control-expose-headers")
            .unwrap_or_default()
            .to_ascii_lowercase();
        assert!(
            exposed.contains("location"),
            "Location must be readable cross-origin, got '{exposed}'"
        );
    }

    /// The carve-out is exactly four routes wide: a sibling under the same
    /// `/api/v1/flows/{id}/` prefix must not inherit it.
    #[tokio::test]
    async fn the_whip_whep_carve_out_does_not_leak_to_neighbours() {
        let (base, _dir) = serve().await;
        let resp = reqwest::Client::new()
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/api/v1/flows/f1/activate-input"),
            )
            .header("origin", "https://player.example")
            .header("access-control-request-method", "POST")
            .send()
            .await
            .expect("request");
        assert_eq!(header(&resp, "access-control-allow-origin"), None);
    }

    // ── The private `/api/v1` mutation surface is guarded too ──

    /// `POST /api/v1/config/reload` and `POST /api/v1/flows/{id}/stop` take no
    /// body extractor, so a cross-origin `fetch(..., {method:'POST',
    /// mode:'no-cors'})` is a CORS-**simple** request: never preflighted, so
    /// removing the CORS layer does not stop it, and `RequireAdmin` returns
    /// `Ok` when auth is off — the shipped default. Before the guard was
    /// mounted here, `config/reload` answered 200 and actually reloaded, which
    /// calls `stop_all()` — every flow on the node off air from a foreign web
    /// page.
    #[tokio::test]
    async fn cross_origin_private_api_writes_are_refused() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        for path in [
            "/api/v1/config/reload",
            "/api/v1/flows/f1/stop",
            "/api/v1/flows/f1/start",
            "/api/v1/flows/f1/restart",
        ] {
            let resp = client
                .post(format!("{base}{path}"))
                .header("origin", EVIL)
                .send()
                .await
                .expect("request");
            assert_eq!(
                resp.status().as_u16(),
                403,
                "{path} must not be reachable from a foreign web page"
            );
        }
    }

    /// The manager, `curl` and every CI script reach this surface with no
    /// `Origin` and no `Sec-Fetch-*`; the guard must be invisible to them.
    #[tokio::test]
    async fn private_api_writes_without_a_browser_fingerprint_reach_the_handler() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();

        let resp = client
            .post(format!("{base}/api/v1/flows/f1/stop"))
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            404,
            "no such flow — the point is that the handler answered, not the guard"
        );

        // Same-origin, and pre-`Sec-Fetch-*` in shape: still admitted.
        let host = base.trim_start_matches("http://").to_string();
        let resp = client
            .post(format!("{base}/api/v1/flows/f1/stop"))
            .header("origin", format!("http://{host}"))
            .send()
            .await
            .expect("request");
        assert_ne!(
            resp.status().as_u16(),
            403,
            "a same-origin caller with no browser fetch-metadata must not be refused"
        );
    }

    // ── DNS rebinding: a browser is refused even when Origin == Host ──

    /// `origin_matches_host` compares two attacker-controlled headers. Under
    /// DNS rebinding a page on `evil.example` re-resolves to the node's LAN
    /// address, so the browser sends `Origin: http://evil.example` **and**
    /// addresses the request to that same authority — they agree, and a
    /// same-origin test passes the forgery. `Sec-Fetch-*` is the header a page
    /// cannot forge and a native controller never sends, so the guard keys on
    /// "a browser issued this" instead.
    #[tokio::test]
    async fn a_browser_is_refused_even_when_it_looks_same_origin() {
        let (base, _dir) = serve().await;
        let host = base.trim_start_matches("http://").to_string();
        let resp = reqwest::Client::new()
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("origin", format!("http://{host}"))
            .header("sec-fetch-site", "same-origin")
            .header("sec-fetch-mode", "cors")
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            403,
            "a same-origin-looking browser write is exactly the DNS-rebinding shape"
        );
    }

    // ── The browser-control escape hatch ──

    /// Without a config opt-out a browser-hosted NMOS controller
    /// (sony/nmos-js PATCHes `.../staged` and `.../activate` directly on the
    /// node) has no working path at all: auth-off nodes never insert `Claims`,
    /// so the "authenticate instead" advice is unreachable.
    /// `server.nmos_browser_control` is that opt-out.
    #[tokio::test]
    async fn a_listed_browser_origin_may_drive_nmos_connection_management() {
        let (base, _dir) = serve_with(false, &[CONTROLLER.to_string()]).await;
        let client = reqwest::Client::new();

        // The preflight now advertises PATCH…
        let resp = client
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"),
            )
            .header("origin", CONTROLLER)
            .header("access-control-request-method", "PATCH")
            .header("access-control-request-headers", "content-type")
            .send()
            .await
            .expect("request");
        let methods = header(&resp, "access-control-allow-methods")
            .unwrap_or_default()
            .to_ascii_uppercase();
        assert!(
            methods.contains("PATCH"),
            "a configured controller must be able to preflight a PATCH, got '{methods}'"
        );

        // …and the real request reaches the handler.
        let resp = client
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("origin", CONTROLLER)
            .header("sec-fetch-site", "cross-site")
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 404, "handler, not guard");

        // An origin that is not on the list is still refused, so the opt-in
        // is per-origin and not a re-introduced wildcard.
        let resp = client
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("origin", EVIL)
            .header("sec-fetch-site", "cross-site")
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 403);
    }

    /// The opt-in is NMOS-only. `/api/v1` has no browser client that writes,
    /// so listing an origin must not hand it the flow-control surface.
    #[tokio::test]
    async fn the_nmos_opt_in_does_not_widen_the_private_api() {
        let (base, _dir) = serve_with(false, &[CONTROLLER.to_string()]).await;
        let resp = reqwest::Client::new()
            .post(format!("{base}/api/v1/flows/f1/stop"))
            .header("origin", CONTROLLER)
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 403);
    }

    // ── The authenticated half of the router ──

    /// The regression guard for the layer ordering. `whip_whep_cors()` has to
    /// sit OUTSIDE the auth middleware: a preflight carries no credentials by
    /// definition, so an auth layer wrapped around the CORS layer answers it
    /// 401 and the browser never sends the POST. Merging the WHIP/WHEP routes
    /// into `write_routes` did exactly that — measured 401 with no CORS
    /// headers — while every test in this module built `auth_state: None` and
    /// so could not see it.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn whip_whep_preflight_survives_an_auth_enabled_node() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        for (path, method) in [
            ("/api/v1/flows/f1/whep", "POST"),
            ("/api/v1/flows/f1/whip", "POST"),
            ("/api/v1/flows/f1/whep/s1", "DELETE"),
            ("/api/v1/flows/f1/whip/s1", "DELETE"),
        ] {
            let resp = client
                .request(reqwest::Method::OPTIONS, format!("{base}{path}"))
                .header("origin", "https://player.example")
                .header("access-control-request-method", method)
                .header("access-control-request-headers", "content-type,authorization")
                .send()
                .await
                .expect("request");
            assert_eq!(
                resp.status().as_u16(),
                200,
                "{path} preflight must be answered by CORS, not 401'd by auth"
            );
            assert_eq!(
                header(&resp, "access-control-allow-origin").as_deref(),
                Some("*"),
                "{path} preflight must carry the wildcard on an auth-enabled node"
            );
        }
    }

    /// An auth-enabled node makes `Authorization` mandatory on every NMOS
    /// request, which takes even a plain `GET` out of the CORS-simple class.
    /// If the preflight does not list `authorization`, a browser-hosted
    /// controller cannot attach the token and the node is unusable from one.
    #[tokio::test]
    async fn nmos_preflight_admits_authorization_on_an_auth_enabled_node() {
        let (base, _dir) = serve_with(true, &[]).await;
        let resp = reqwest::Client::new()
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/x-nmos/node/v1.3/self"),
            )
            .header("origin", CONTROLLER)
            .header("access-control-request-method", "GET")
            .header("access-control-request-headers", "authorization")
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            200,
            "a preflight carries no credentials and must not be 401'd"
        );
        let allowed = header(&resp, "access-control-allow-headers")
            .unwrap_or_default()
            .to_ascii_lowercase();
        assert!(
            allowed.contains("authorization"),
            "without `authorization` a browser controller cannot send its Bearer \
             token, got '{allowed}'"
        );
        assert!(
            allowed.contains("content-type"),
            "AMWA's CORS guidance asks for Content-Type too, got '{allowed}'"
        );
    }

    /// The `Claims` pass-through branch, which was never exercised: it is
    /// reachable only on an auth-enabled node, and it is what lets an
    /// authenticated controller keep connection management from any origin.
    #[tokio::test]
    async fn an_authenticated_cross_origin_nmos_write_passes_the_guard() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        let path = format!(
            "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
        );

        let resp = client
            .patch(&path)
            .header("origin", EVIL)
            .header("sec-fetch-site", "cross-site")
            .header("authorization", format!("Bearer {}", admin_token()))
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            404,
            "a validated Bearer token is not something a foreign page can attach, \
             so the guard must let it through to the handler"
        );

        // Same request without the token is 401 from auth (not 403 from the
        // guard) — the two layers are ordered auth-outside-guard.
        let resp = client
            .patch(&path)
            .header("origin", EVIL)
            .header("sec-fetch-site", "cross-site")
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 401);
    }

    // ── The admin role on the private API ──

    /// The body every `PUT /api/v1/ptp` probe sends: an unknown mode, which
    /// the handler refuses before `ptp_config::save` writes the host's
    /// `ptp.conf`. Never send a valid mode from a test.
    const PTP_PROBE: &str = r#"{"mode":"not-a-mode"}"#;

    /// Every mutation `write_routes` registers, as `(method, path, body)`,
    /// with dummy ids. Kept in step with `build_router` by hand, so it can
    /// drift — a route missing here is still covered, because the role check
    /// is a method-keyed router layer, which
    /// `a_write_route_without_require_admin_is_still_refused` pins on a route
    /// that does not take `RequireAdmin` at all.
    ///
    /// Each body is chosen so a request that does reach its handler — the
    /// admin and auth-off sweeps — is refused before it changes anything:
    ///
    /// - `0` fails every typed `Json` extractor.
    /// - `PUT /api/v1/config` takes `Json<Value>`, which `0` would pass, so it
    ///   sends a `setup_token` key, which the handler refuses on its first
    ///   line, before it deserialises, locks or saves.
    /// - `PUT /api/v1/ptp` sends an unknown mode, refused before
    ///   `ptp_config::save` writes the host's `ptp.conf`.
    ///
    /// Handlers with no body hit unknown ids (404), or the fixture's tempdir
    /// (`config/reload`; the tunnel delete finds no tunnel and saves nothing).
    const PRIVATE_WRITE_ROUTES: &[(&str, &str, &str)] = &[
        ("POST", "/api/v1/inputs", "0"),
        ("PUT", "/api/v1/inputs/i1", "0"),
        ("DELETE", "/api/v1/inputs/i1", "0"),
        ("POST", "/api/v1/outputs", "0"),
        ("PUT", "/api/v1/outputs/o1", "0"),
        ("DELETE", "/api/v1/outputs/o1", "0"),
        ("POST", "/api/v1/flows", "0"),
        ("PUT", "/api/v1/flows/f1", "0"),
        ("DELETE", "/api/v1/flows/f1", "0"),
        ("PUT", "/api/v1/flows/f1/assembly", "0"),
        ("POST", "/api/v1/flows/f1/start", "0"),
        ("POST", "/api/v1/flows/f1/stop", "0"),
        ("POST", "/api/v1/flows/f1/restart", "0"),
        ("POST", "/api/v1/flows/f1/outputs", "0"),
        ("DELETE", "/api/v1/flows/f1/outputs/o1", "0"),
        ("POST", "/api/v1/flows/f1/activate-input", "0"),
        ("POST", "/api/v1/outputs/o1/active", "0"),
        ("PUT", "/api/v1/config", r#"{"setup_token":null}"#),
        ("POST", "/api/v1/config/reload", "0"),
        ("PUT", "/api/v1/ptp", PTP_PROBE),
        ("POST", "/api/v1/tunnels", "0"),
        ("DELETE", "/api/v1/tunnels/t1", "0"),
    ];

    /// Bind an already-built router on an ephemeral loopback port and return
    /// its base URL.
    async fn serve_router(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        format!("http://{addr}")
    }

    /// Send one `(method, path, body)` probe as JSON, with `token` as the
    /// Bearer when there is one. No `Origin` and no `Sec-Fetch-*`, so the
    /// browser guard is never what answers.
    async fn send_probe(
        client: &reqwest::Client,
        base: &str,
        (method, path, body): (&str, &str, &str),
        token: Option<&str>,
    ) -> reqwest::Response {
        let method = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = client
            .request(method, format!("{base}{path}"))
            .header("content-type", "application/json")
            .body(body.to_owned());
        if let Some(token) = token {
            req = req.header("authorization", format!("Bearer {token}"));
        }
        req.send().await.expect("request")
    }

    /// The `error` string of a JSON error body (the whole body when it has
    /// none), so a role refusal is told apart from the browser guard's 403.
    async fn error_text(resp: reqwest::Response) -> String {
        let body = resp.text().await.expect("body");
        serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or(body)
    }

    /// A `monitor` token is read-only by the documented role model, yet it
    /// ran `PUT /api/v1/ptp`, `POST /api/v1/tunnels` and
    /// `DELETE /api/v1/tunnels/{id}`: those handlers never took
    /// `RequireAdmin`, and no layer checked the role. Every write refuses it
    /// now, with the role refusal's own message.
    #[tokio::test]
    async fn monitor_token_is_refused_on_every_private_api_write() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        let monitor = token_for("monitor");
        for &probe in PRIVATE_WRITE_ROUTES {
            let resp = send_probe(&client, &base, probe, Some(&monitor)).await;
            let status = resp.status().as_u16();
            let error = error_text(resp).await;
            assert_eq!(
                (status, error.as_str()),
                (403, "admin role required"),
                "{} {} must refuse a monitor token",
                probe.0,
                probe.1
            );
        }
    }

    /// An `admin` token reaches every write handler.
    ///
    /// This is also a canary for the role layer's position, so do not relax
    /// it: the layer reads auth being on from the auth state, not from
    /// `Claims`, so if it ever ran outside `auth_middleware` it would see no
    /// `Claims` yet and refuse the admin here.
    #[tokio::test]
    async fn admin_token_reaches_every_private_api_write() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        let admin = admin_token();
        for &probe in PRIVATE_WRITE_ROUTES {
            let resp = send_probe(&client, &base, probe, Some(&admin)).await;
            let status = resp.status().as_u16();
            let error = error_text(resp).await;
            assert!(
                status != 401 && status != 403,
                "{} {} must reach its handler for an admin, got {status}: {error}",
                probe.0,
                probe.1
            );
            if probe.1 == "/api/v1/ptp" {
                // The handler ran and refused the mode — before
                // `ptp_config::save`, so nothing was written.
                assert_eq!(status, 400, "{error}");
                assert!(error.contains("Unknown mode"), "{error}");
            }
        }
    }

    /// With auth on, a write without a token is a 401 from `auth_middleware`,
    /// never a 403 from a layer inside it.
    ///
    /// Also a canary for layer order, so do not relax it: run outside
    /// `auth_middleware`, the role layer would answer these 403.
    #[tokio::test]
    async fn unauthenticated_private_api_writes_are_401() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        for &probe in PRIVATE_WRITE_ROUTES {
            let resp = send_probe(&client, &base, probe, None).await;
            assert_eq!(
                resp.status().as_u16(),
                401,
                "{} {} without a token",
                probe.0,
                probe.1
            );
        }
    }

    /// Auth off is the shipped default, and there the role layer must not
    /// fail closed: a non-browser caller with no token still reaches every
    /// write handler, exactly as before.
    #[tokio::test]
    async fn auth_off_private_api_writes_still_reach_the_handler() {
        let (base, _dir) = serve().await;
        let client = reqwest::Client::new();
        for &probe in PRIVATE_WRITE_ROUTES {
            let resp = send_probe(&client, &base, probe, None).await;
            let status = resp.status().as_u16();
            let error = error_text(resp).await;
            assert!(
                status != 401 && status != 403,
                "{} {} must reach its handler with auth off, got {status}: {error}",
                probe.0,
                probe.1
            );
        }
    }

    /// The role layer is keyed on the method: a `monitor` keeps every read,
    /// and every safe method, on paths that also carry writes.
    ///
    /// `GET /api/v1/ptp` is left out because it reads the host's `ptp.conf`
    /// (and probes its directory for write access); the safe-method split it
    /// would exercise is the same one the others do.
    #[tokio::test]
    async fn monitor_token_still_reads_the_private_api() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        let monitor = token_for("monitor");
        for path in [
            "/api/v1/inputs",
            "/api/v1/outputs",
            "/api/v1/flows",
            "/api/v1/flows/f1",
            "/api/v1/stats",
            "/api/v1/config",
            "/api/v1/tunnels",
            "/api/v1/tunnels/t1",
        ] {
            let resp = client
                .get(format!("{base}{path}"))
                .header("authorization", format!("Bearer {monitor}"))
                .send()
                .await
                .expect("request");
            let status = resp.status().as_u16();
            assert!(
                status != 401 && status != 403,
                "GET {path} must stay readable by a monitor, got {status}"
            );
        }

        // HEAD is answered by the GET route; OPTIONS has no route here, so it
        // is the path's 405 — not the role layer's 403.
        let resp = client
            .head(format!("{base}/api/v1/config"))
            .header("authorization", format!("Bearer {monitor}"))
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 200, "HEAD /api/v1/config");
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("{base}/api/v1/config"))
            .header("authorization", format!("Bearer {monitor}"))
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 405, "OPTIONS /api/v1/config");
    }

    /// The point of the router layer: a write route whose handler does not
    /// take `RequireAdmin` — the omission that let a `monitor` token change
    /// PTP mode and tunnels — is refused to a `monitor` all the same, while
    /// an `admin`, and anyone with auth off, still reach it.
    #[tokio::test]
    async fn a_write_route_without_require_admin_is_still_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let canary = ("POST", "/api/v1/canary", "");
        let client = reqwest::Client::new();

        for auth_on in [true, false] {
            let state = test_state(dir.path());
            let state = if auth_on { with_auth(state) } else { state };
            let routes = Router::new()
                .route(canary.1, post(|| async { StatusCode::NO_CONTENT }));
            let router = private_api_layers(
                routes,
                state.auth_state.clone(),
                BrowserWritePolicy::default(),
            )
            .with_state(state);
            let base = serve_router(router).await;

            if auth_on {
                let resp =
                    send_probe(&client, &base, canary, Some(&token_for("monitor"))).await;
                let status = resp.status().as_u16();
                let error = error_text(resp).await;
                assert_eq!((status, error.as_str()), (403, "admin role required"));

                let resp = send_probe(&client, &base, canary, Some(&admin_token())).await;
                assert_eq!(resp.status().as_u16(), 204, "admin");

                let resp = send_probe(&client, &base, canary, None).await;
                assert_eq!(resp.status().as_u16(), 401, "no token, auth on");
            } else {
                let resp = send_probe(&client, &base, canary, None).await;
                assert_eq!(resp.status().as_u16(), 204, "no token, auth off");
            }
        }
    }

    /// The three handlers that lacked `RequireAdmin` take it now, which the
    /// router-level tests cannot show: the role layer answers first. Behind
    /// auth alone, with no role layer, they still refuse a `monitor` — and
    /// the PTP refusal is a 403, not the handler's 400 for an unknown mode,
    /// so it came before the body was parsed.
    #[tokio::test]
    async fn the_tunnel_and_ptp_handlers_refuse_a_monitor_on_their_own() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = with_auth(test_state(dir.path()));
        let router = Router::new()
            .route("/api/v1/ptp", put(ptp::put_ptp))
            .route("/api/v1/tunnels", post(tunnels::create_tunnel))
            .route("/api/v1/tunnels/{id}", delete(tunnels::delete_tunnel))
            .route_layer(middleware::from_fn_with_state(
                state.auth_state.clone(),
                auth::auth_middleware,
            ))
            .with_state(state);
        let base = serve_router(router).await;
        let client = reqwest::Client::new();
        let monitor = token_for("monitor");

        for probe in [
            ("PUT", "/api/v1/ptp", PTP_PROBE),
            ("POST", "/api/v1/tunnels", "0"),
            ("DELETE", "/api/v1/tunnels/t1", ""),
        ] {
            let resp = send_probe(&client, &base, probe, Some(&monitor)).await;
            let status = resp.status().as_u16();
            let error = error_text(resp).await;
            assert_eq!(
                (status, error.as_str()),
                (403, "admin role required"),
                "{} {} must refuse a monitor in the handler itself",
                probe.0,
                probe.1
            );
        }

        // The same PTP probe with an admin token does reach the handler.
        let resp = send_probe(
            &client,
            &base,
            ("PUT", "/api/v1/ptp", PTP_PROBE),
            Some(&admin_token()),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 400);
    }

    /// `route_layer` wraps a path's method-not-allowed fallback along with its
    /// handlers, so a `monitor` sending an unrouted mutation verb gets the
    /// role refusal. An `admin`, and anyone with auth off, still get the 405.
    #[tokio::test]
    async fn an_unrouted_mutation_verb_is_405_unless_the_role_refuses_it() {
        let client = reqwest::Client::new();
        let probe = ("PATCH", "/api/v1/inputs", "0");

        let (base, _dir) = serve_with(true, &[]).await;
        let resp = send_probe(&client, &base, probe, Some(&token_for("monitor"))).await;
        let status = resp.status().as_u16();
        let error = error_text(resp).await;
        assert_eq!((status, error.as_str()), (403, "admin role required"));
        let resp = send_probe(&client, &base, probe, Some(&admin_token())).await;
        assert_eq!(resp.status().as_u16(), 405, "admin");

        let (base, _dir) = serve().await;
        let resp = send_probe(&client, &base, probe, None).await;
        assert_eq!(resp.status().as_u16(), 405, "auth off");
    }

    /// An authenticated browser caller passes the cross-origin guard, so a
    /// `monitor` token sent from a foreign page meets the role layer next and
    /// gets its refusal, not the guard's.
    #[tokio::test]
    async fn a_monitor_from_a_foreign_page_gets_the_role_refusal() {
        let (base, _dir) = serve_with(true, &[]).await;
        let resp = reqwest::Client::new()
            .delete(format!("{base}/api/v1/tunnels/t1"))
            .header("origin", EVIL)
            .header("sec-fetch-site", "cross-site")
            .header("authorization", format!("Bearer {}", token_for("monitor")))
            .send()
            .await
            .expect("request");
        let status = resp.status().as_u16();
        let error = error_text(resp).await;
        assert_eq!((status, error.as_str()), (403, "admin role required"));
    }

    /// IS-05 / IS-08 connection management is any role by design
    /// (`docs/api-security.md`), and NMOS sits on a router of its own: the
    /// role layer on `/api/v1` must not reach it.
    #[tokio::test]
    async fn a_monitor_may_still_drive_nmos_connection_management() {
        let (base, _dir) = serve_with(true, &[]).await;
        let resp = reqwest::Client::new()
            .patch(format!(
                "{base}/x-nmos/connection/v1.1/single/senders/{UNKNOWN_SENDER}/staged"
            ))
            .header("authorization", format!("Bearer {}", token_for("monitor")))
            .header("content-type", "application/json")
            .body(r#"{"transport_params":[]}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(
            resp.status().as_u16(),
            404,
            "no such sender — the point is that the NMOS handler answered"
        );
    }

    /// WHIP/WHEP is any role by design and sits on a router of its own: the
    /// role layer on the rest of `/api/v1` must not reach it.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn a_monitor_may_still_use_whip_whep() {
        let (base, _dir) = serve_with(true, &[]).await;
        let client = reqwest::Client::new();
        let monitor = token_for("monitor");
        for (method, path) in [
            (reqwest::Method::POST, "/api/v1/flows/f1/whep"),
            (reqwest::Method::DELETE, "/api/v1/flows/f1/whep/s1"),
            (reqwest::Method::POST, "/api/v1/flows/f1/whip"),
            (reqwest::Method::DELETE, "/api/v1/flows/f1/whip/s1"),
        ] {
            let resp = client
                .request(method.clone(), format!("{base}{path}"))
                .header("authorization", format!("Bearer {monitor}"))
                .header("content-type", "application/sdp")
                .body("v=0\r\n")
                .send()
                .await
                .expect("request");
            assert_eq!(
                resp.status().as_u16(),
                404,
                "{method} {path}: no such flow or session — the WHIP/WHEP handler answered"
            );
        }
    }

    // ── WHIP / WHEP admission ──

    /// The per-flow token the admission tests put on flow `f1`.
    #[cfg(feature = "webrtc")]
    const FLOW_TOKEN: &str = "flow-secret-token";

    /// A session a stand-in opened: its id, and the token its task would
    /// listen on, which a DELETE that ends the session cancels.
    #[cfg(feature = "webrtc")]
    type Opened = tokio::sync::mpsc::UnboundedReceiver<(String, tokio_util::sync::CancellationToken)>;

    /// Register a stand-in for flow `f1`'s WHIP input or WHEP output carrying
    /// `token`. It answers every offer with a new session, and hands each
    /// session out on the returned channel.
    #[cfg(feature = "webrtc")]
    fn stand_in(
        registry: &crate::api::webrtc::registry::WebrtcSessionRegistry,
        surface: crate::api::webrtc::registry::Signalling,
        token: Option<&str>,
    ) -> Opened {
        use crate::api::webrtc::registry::{NewSessionMsg, Signalling};
        let (tx, mut offers) = tokio::sync::mpsc::channel::<NewSessionMsg>(4);
        let (opened_tx, opened) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(offer) = offers.recv().await {
                let id = uuid::Uuid::new_v4().to_string();
                let cancel = tokio_util::sync::CancellationToken::new();
                let _ = opened_tx.send((id.clone(), cancel.clone()));
                let _ = offer.reply.send(Ok(("v=0\r\n".into(), id, cancel)));
            }
        });
        let token = token.map(str::to_owned);
        match surface {
            Signalling::Whip => registry.register_whip_input("f1", tx, token),
            Signalling::Whep => registry.register_whep_output("f1", tx, token),
        }
        opened
    }

    /// Open a session on `f1`'s `surface` through the registry, as an
    /// offer admitted on the flow's current token does.
    #[cfg(feature = "webrtc")]
    async fn open_session(
        registry: &crate::api::webrtc::registry::WebrtcSessionRegistry,
        surface: crate::api::webrtc::registry::Signalling,
        opened: &mut Opened,
    ) -> (String, tokio_util::sync::CancellationToken) {
        use crate::api::webrtc::registry::Signalling;
        let admitted = registry.bearer_token(surface, "f1");
        let answered = match surface {
            Signalling::Whip => registry.handle_whip_offer("f1", "v=0\r\n", admitted.as_deref()).await,
            Signalling::Whep => registry.handle_whep_offer("f1", "v=0\r\n", admitted.as_deref()).await,
        };
        let (_, session_id) = answered.expect("the stand-in answers");
        let (id, cancel) = opened.recv().await.expect("the stand-in opened a session");
        assert_eq!(id, session_id);
        (id, cancel)
    }

    /// A WHIP / WHEP route admits, on both surfaces and for the offer and
    /// the session DELETE alike: with a per-flow token, that token and
    /// nothing else — a node JWT is refused, and the token needs none beside
    /// it; without one, the node's rule — a valid JWT when auth is on,
    /// anyone when it is off.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn whip_whep_admit_the_flows_token_or_else_the_nodes_rule() {
        use crate::api::webrtc::registry::{Signalling, WebrtcSessionRegistry};
        let jwt = admin_token();
        let credentials = [
            ("no credential", None),
            ("the flow's token", Some(FLOW_TOKEN.to_string())),
            ("a wrong token", Some("not-the-flow-token".to_string())),
            ("a node JWT", Some(jwt.clone())),
        ];
        let client = reqwest::Client::new();
        for auth_on in [false, true] {
            for flow_token in [None, Some(FLOW_TOKEN)] {
                let dir = tempfile::tempdir().expect("tempdir");
                let state = test_state(dir.path());
                let mut state = if auth_on { with_auth(state) } else { state };
                let registry = Arc::new(WebrtcSessionRegistry::new());
                let mut opened_whip = stand_in(&registry, Signalling::Whip, flow_token);
                let mut opened_whep = stand_in(&registry, Signalling::Whep, flow_token);
                state.webrtc_sessions = Some(registry.clone());
                let base = serve_state(state, &[]).await;
                for (surface, path, opened) in [
                    (Signalling::Whip, "whip", &mut opened_whip),
                    (Signalling::Whep, "whep", &mut opened_whep),
                ] {
                    for (what, credential) in &credentials {
                        let admitted = match flow_token {
                            Some(token) => credential.as_deref() == Some(token),
                            None if auth_on => credential.as_deref() == Some(jwt.as_str()),
                            None => true,
                        };
                        let case = format!(
                            "auth {}, flow token {}, {what}",
                            if auth_on { "on" } else { "off" },
                            if flow_token.is_some() { "set" } else { "unset" },
                        );

                        // Admitted, the offer reaches its handler, which
                        // answers 404: no flow `f1` runs here.
                        let mut offer = client
                            .post(format!("{base}/api/v1/flows/f1/{path}"))
                            .header("content-type", "application/sdp")
                            .body("v=0\r\n");
                        if let Some(credential) = credential {
                            offer = offer.bearer_auth(credential);
                        }
                        let status = offer.send().await.expect("request").status().as_u16();
                        let expected = if admitted { 404 } else { 401 };
                        assert_eq!(status, expected, "POST /{path}: {case}");

                        let (session_id, session) = open_session(&registry, surface, opened).await;
                        let mut teardown =
                            client.delete(format!("{base}/api/v1/flows/f1/{path}/{session_id}"));
                        if let Some(credential) = credential {
                            teardown = teardown.bearer_auth(credential);
                        }
                        let status = teardown.send().await.expect("request").status().as_u16();
                        let expected = if admitted { 200 } else { 401 };
                        assert_eq!(status, expected, "DELETE /{path}/{{session}}: {case}");
                        assert_eq!(
                            session.is_cancelled(),
                            admitted,
                            "DELETE /{path}/{{session}} ended the session: {case}"
                        );
                    }
                }
            }
        }
    }

    /// A session DELETE ends a session of its own surface only: a `/whep`
    /// DELETE naming a WHIP publisher's session leaves it running, on a
    /// flow whose WHIP input carries a token and whose WHEP output does not.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn a_session_delete_ends_only_its_own_surfaces_session() {
        use crate::api::webrtc::registry::{Signalling, WebrtcSessionRegistry};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = test_state(dir.path());
        let registry = Arc::new(WebrtcSessionRegistry::new());
        let mut opened = stand_in(&registry, Signalling::Whip, Some(FLOW_TOKEN));
        let _whep = stand_in(&registry, Signalling::Whep, None);
        state.webrtc_sessions = Some(registry.clone());
        let base = serve_state(state, &[]).await;
        let client = reqwest::Client::new();

        let (session_id, session) = open_session(&registry, Signalling::Whip, &mut opened).await;
        let resp = client
            .delete(format!("{base}/api/v1/flows/f1/whep/{session_id}"))
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 200, "the open WHEP surface admits anyone");
        assert!(!session.is_cancelled(), "a /whep DELETE ended a WHIP session");

        let resp = client
            .delete(format!("{base}/api/v1/flows/f1/whip/{session_id}"))
            .bearer_auth(FLOW_TOKEN)
            .send()
            .await
            .expect("request");
        assert_eq!(resp.status().as_u16(), 200);
        assert!(session.is_cancelled(), "the WHIP DELETE with the flow's token ends it");
    }

    /// A request `f1`'s `/whip` or `/whep` admitted when its headers came,
    /// held there: the handler has begun reading its body, which is when
    /// hyper answers `Expect: 100-continue`, and none of it has been sent.
    #[cfg(feature = "webrtc")]
    async fn offer_held_at_its_body(base: &str, path: &str, credential: Option<&str>) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let addr = base.strip_prefix("http://").expect("an http base");
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let authorization = credential.map(|c| format!("authorization: Bearer {c}\r\n")).unwrap_or_default();
        let head = format!(
            "POST /api/v1/flows/f1/{path} HTTP/1.1\r\nhost: edge\r\ncontent-type: application/sdp\r\n\
             content-length: 5\r\nexpect: 100-continue\r\nconnection: close\r\n{authorization}\r\n"
        );
        stream.write_all(head.as_bytes()).await.expect("write the head");
        let mut interim = Vec::new();
        while !interim.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.expect("an interim response");
            interim.push(byte[0]);
        }
        let interim = String::from_utf8_lossy(&interim);
        assert!(interim.starts_with("HTTP/1.1 100 Continue"), "{interim}");
        stream
    }

    /// Send the held offer's body, and read the status it is answered with.
    #[cfg(feature = "webrtc")]
    async fn finish_offer(mut stream: tokio::net::TcpStream) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream.write_all(b"v=0\r\n").await.expect("write the body");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("a response");
        let response = String::from_utf8_lossy(&response);
        response
            .strip_prefix("HTTP/1.1 ")
            .and_then(|rest| rest.get(..3))
            .and_then(|status| status.parse().ok())
            .unwrap_or_else(|| panic!("not a response: {response}"))
    }

    /// An offer is admitted when its headers arrive and forwarded once its
    /// body has: it is forwarded only if the flow's WHIP input or WHEP output
    /// still carries the token it was admitted against, else answered 401.
    /// Registered again meanwhile (a flow restarted) with a token where it
    /// had none, or with another, the offer is refused; with the same one,
    /// or none again, it goes through.
    #[cfg(feature = "webrtc")]
    #[tokio::test]
    async fn an_offer_is_held_to_the_token_in_force_when_it_is_forwarded() {
        use crate::api::webrtc::registry::{Signalling, WebrtcSessionRegistry};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = test_state(dir.path());
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": { "listen_addr": "127.0.0.1", "listen_port": 8080 },
            "inputs": [{
                "id": "a", "name": "a", "active": true,
                "type": "udp", "bind_addr": "127.0.0.1:0"
            }],
            "flows": [{ "id": "f1", "name": "f1", "input_ids": ["a"], "output_ids": [] }],
        }))
        .expect("config fixture");
        let resolved = config.resolve_flow(&config.flows[0]).expect("resolve");
        state.flow_manager.create_flow(resolved).await.expect("flow f1 runs");
        let registry = Arc::new(WebrtcSessionRegistry::new());
        state.webrtc_sessions = Some(registry.clone());
        let base = serve_state(state.clone(), &[]).await;

        const OLD: &str = "the-token-before";
        let cases: [(Option<&str>, Option<&str>, u16); 5] = [
            (None, None, 201),
            (None, Some(FLOW_TOKEN), 401),
            (Some(OLD), Some(FLOW_TOKEN), 401),
            (Some(OLD), None, 401),
            (Some(OLD), Some(OLD), 201),
        ];
        for (surface, path) in [(Signalling::Whip, "whip"), (Signalling::Whep, "whep")] {
            for (before, after, expected) in cases {
                let _before = stand_in(&registry, surface, before);
                let held = offer_held_at_its_body(&base, path, before).await;
                let _after = stand_in(&registry, surface, after);
                assert_eq!(
                    finish_offer(held).await,
                    expected,
                    "POST /{path}: admitted on {before:?}, the flow's token {after:?} when forwarded"
                );
            }
        }
        state.flow_manager.stop_all().await;
    }

    // ── Pure helpers ──

    #[test]
    fn browser_write_policy_matches_origins_case_insensitively() {
        let policy = BrowserWritePolicy::new(&[CONTROLLER.to_string()]);
        assert!(policy.grants_browser_writes());
        assert!(policy.permits(CONTROLLER));
        assert!(policy.permits("HTTPS://NMOS-JS.EXAMPLE.TV"));
        assert!(!policy.permits(EVIL));
        // A trailing slash is not what a browser sends in `Origin`; validation
        // rejects it in config, and it must not match here either.
        assert!(!policy.permits("https://nmos-js.example.tv/"));

        let default = BrowserWritePolicy::default();
        assert!(!default.grants_browser_writes());
        assert!(!default.permits(CONTROLLER));
    }

    #[test]
    fn safe_methods_are_exactly_the_read_methods() {
        assert!(is_safe_method(&Method::GET));
        assert!(is_safe_method(&Method::HEAD));
        assert!(is_safe_method(&Method::OPTIONS));
        assert!(!is_safe_method(&Method::PATCH));
        assert!(!is_safe_method(&Method::POST));
        assert!(!is_safe_method(&Method::PUT));
        assert!(!is_safe_method(&Method::DELETE));
    }

    #[test]
    fn origin_host_comparison_is_authority_only() {
        assert!(origin_matches_host("http://edge.local:8080", Some("edge.local:8080")));
        assert!(origin_matches_host("https://EDGE.local:8080", Some("edge.local:8080")));
        assert!(!origin_matches_host("https://evil.example", Some("edge.local:8080")));
        // A sandboxed iframe / `file://` page sends `Origin: null`; it is not
        // the node's own origin and must not be treated as one.
        assert!(!origin_matches_host("null", Some("edge.local:8080")));
        assert!(!origin_matches_host("http://edge.local:8080", None));
        assert!(!origin_matches_host("http://", Some("edge.local:8080")));
    }

    /// axum-server sets `alpn_protocols = ["h2", "http/1.1"]`, so every TLS
    /// deployment serves browsers over HTTP/2 — where the authority rides the
    /// `:authority` pseudo-header, which hyper puts on the request URI and
    /// does **not** mirror into a `Host` header. Reading `Host` alone left the
    /// same-origin branch dead on every HTTPS node.
    #[test]
    fn request_authority_reads_the_http2_authority_and_falls_back_to_host() {
        // HTTP/2 shape: absolute URI, no Host header.
        let h2 = Request::builder()
            .uri("https://edge.local:8443/x-nmos/node/v1.3/self")
            .body(axum::body::Body::empty())
            .expect("build");
        assert_eq!(request_authority(&h2), Some("edge.local:8443"));
        assert!(origin_matches_host(
            "https://edge.local:8443",
            request_authority(&h2)
        ));

        // HTTP/1.1 shape: origin-form URI, authority in Host.
        let h1 = Request::builder()
            .uri("/x-nmos/node/v1.3/self")
            .header(header::HOST, "edge.local:8080")
            .body(axum::body::Body::empty())
            .expect("build");
        assert_eq!(request_authority(&h1), Some("edge.local:8080"));

        // Neither: fails closed.
        let bare = Request::builder()
            .uri("/x-nmos/node/v1.3/self")
            .body(axum::body::Body::empty())
            .expect("build");
        assert_eq!(request_authority(&bare), None);
    }
}

