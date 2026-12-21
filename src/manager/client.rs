// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Manager WebSocket client.
//!
//! Maintains a persistent outbound WebSocket connection to the manager,
//! forwarding stats and events, and executing commands received from the manager.
//!
//! Authentication is done via an "auth" message sent as the first WebSocket frame
//! after connecting (not via query parameters, to avoid leaking secrets in URLs/logs).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, RwLock};
use tokio_tungstenite::tungstenite::Message;

use super::events::{Event, EventSeverity, build_event_envelope, category};

use crate::config::models::{AppConfig, FlowAssembly, FlowConfig, FlowGroupConfig, InputDefinition, OutputConfig, ResolvedFlow};
use crate::config::persistence::{save_config_split_async, save_split_config_async, save_split_secrets_async};
use crate::config::secrets::SecretsConfig;
use crate::config::validation::{
    validate_config, validate_flow, validate_input_edit, validate_output_edit,
    validate_port_conflicts_with_input, validate_port_conflicts_with_output,
    validate_port_conflicts_with_tunnel, validate_tunnel_write,
};
use crate::engine::manager::FlowManager;
use crate::engine::resource_monitor::SystemResourceState;
use crate::tunnel::TunnelConfig;
use crate::tunnel::manager::TunnelManager;

use super::ManagerConfig;

use super::link::{
    self, AUTH_REPLY_TIMEOUT, AUTH_SEND_TIMEOUT, DIAL_TIMEOUT, HANDSHAKE_TIMEOUT, INBOUND_QUEUE, Inbound,
    InboundCadence, LinkCredentials, LinkError, LinkLoss, ManagerWsStream, SessionEnd, SharedCredentials,
    lock_credentials, send_bounded,
};

#[cfg(feature = "webrtc")]
use crate::engine::flow::FlowRuntime;

#[cfg(feature = "webrtc")]
pub(crate) type WebrtcRegistry = Option<Arc<crate::api::webrtc::registry::WebrtcSessionRegistry>>;
#[cfg(not(feature = "webrtc"))]
pub(crate) type WebrtcRegistry = ();

/// Register a WHIP input channel with the WebRTC session registry (if applicable).
#[cfg(feature = "webrtc")]
fn register_whip_if_needed(
    webrtc_sessions: &WebrtcRegistry,
    runtime: &FlowRuntime,
) {
    if let Some((tx, bearer_token)) = &runtime.whip_session_tx
        && let Some(registry) = webrtc_sessions {
            registry.register_whip_input(&runtime.config.config.id, tx.clone(), bearer_token.clone());
            tracing::info!("Registered WHIP input for flow '{}'", runtime.config.config.id);
        }
}

/// Register a WHEP output channel with the WebRTC session registry (if applicable).
#[cfg(feature = "webrtc")]
fn register_whep_if_needed(
    webrtc_sessions: &WebrtcRegistry,
    runtime: &FlowRuntime,
) {
    if let Some((tx, bearer_token)) = &runtime.whep_session_tx
        && let Some(registry) = webrtc_sessions {
            registry.register_whep_output(&runtime.config.config.id, tx.clone(), bearer_token.clone());
            tracing::info!("Registered WHEP output for flow '{}'", runtime.config.config.id);
        }
}

/// Compute SHA-256 fingerprint of a DER-encoded certificate.
/// Returns colon-separated hex string, e.g. "ab:cd:ef:01:23:...".
fn compute_cert_fingerprint(cert_der: &[u8]) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(cert_der);
    hash.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Certificate verifier that accepts any certificate (for self-signed cert support).
#[derive(Debug)]
struct InsecureCertVerifier;

impl rustls::client::danger::ServerCertVerifier for InsecureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Certificate verifier with fingerprint pinning.
///
/// Performs standard TLS certificate validation (CA chain, hostname, etc.),
/// then additionally checks that the server certificate's SHA-256 fingerprint
/// matches the configured pin. Protects against compromised CAs.
#[derive(Debug)]
struct PinnedCertVerifier {
    /// The expected SHA-256 fingerprint (colon-separated hex).
    expected_fingerprint: String,
    /// The standard webpki-based verifier for CA chain validation.
    inner: Arc<rustls::client::WebPkiServerVerifier>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // First, perform standard CA chain validation
        self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;

        // Then check the fingerprint pin
        let actual = compute_cert_fingerprint(end_entity.as_ref());
        if actual != self.expected_fingerprint {
            tracing::error!(
                "Certificate fingerprint mismatch! Expected: {}, got: {}. \
                 This could indicate a man-in-the-middle attack or a legitimate \
                 certificate rotation. Update cert_fingerprint in the manager config \
                 if the certificate was intentionally changed.",
                self.expected_fingerprint,
                actual
            );
            return Err(rustls::Error::General(format!(
                "Certificate fingerprint mismatch: expected {}, got {}",
                self.expected_fingerprint, actual
            )));
        }

        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Everything the manager client needs from the rest of the process, bundled
/// because it is one thing — "the node this client speaks for" — and because
/// the reconnect loop and every session it runs need the identical set.
/// Passing it as 17 positional parameters through three call layers was how
/// they drifted apart.
pub struct ManagerClientDeps {
    pub flow_manager: Arc<FlowManager>,
    pub tunnel_manager: Arc<TunnelManager>,
    pub ws_stats_tx: broadcast::Sender<String>,
    pub app_config: Arc<RwLock<AppConfig>>,
    pub config_path: PathBuf,
    pub secrets_path: PathBuf,
    pub api_addr: String,
    pub monitor_addr: Option<String>,
    pub webrtc_sessions: WebrtcRegistry,
    pub resource_state: Arc<SystemResourceState>,
    pub static_caps: Arc<crate::engine::hardware_probe::StaticCapabilities>,
    pub live_gpu: Arc<crate::engine::hardware_probe::LiveUtilizationState>,
    pub standby_listeners: Option<Arc<crate::engine::standby_listeners::StandbyListenerManager>>,
    pub cellular_cache: Arc<crate::util::cellular::CellularCache>,
    pub starlink_cache: Arc<crate::util::starlink::StarlinkCache>,
    pub start_time: Instant,
    pub manager_link: Arc<crate::manager::link_state::ManagerLinkState>,
}

/// Start the manager client background task.
pub fn start_manager_client(
    config: ManagerConfig,
    deps: ManagerClientDeps,
    event_rx: mpsc::Receiver<Event>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        manager_client_loop(config, deps, event_rx, connect_to_manager).await;
    })
}

/// The reconnect loop. `connect` opens the WebSocket for one attempt —
/// [`connect_to_manager`] in the edge, an in-memory stream in the tests — and
/// [`run_session`] runs it.
async fn manager_client_loop<C, F, S>(
    config: ManagerConfig,
    deps: ManagerClientDeps,
    mut event_rx: mpsc::Receiver<Event>,
    mut connect: C,
) where
    C: FnMut(String, ManagerConfig) -> F,
    F: std::future::Future<Output = Result<tokio_tungstenite::WebSocketStream<S>, LinkError>>,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // If we already have a node_id from config, set it on the tunnel manager
    // so relay tunnels can identify this edge before the first manager connection.
    if let Some(ref node_id) = config.node_id {
        deps.tunnel_manager.set_manager_node_id(node_id.clone());
    }
    // Made once, before the loop, and shared with every session and every
    // command handler: they record here what they learn about the
    // credentials — a registration, a rotated secret, which candidate secret
    // the manager accepted — and the next attempt authenticates with that,
    // not with the config the edge started with. See `LinkCredentials`.
    let creds = LinkCredentials::shared(config);

    // Multi-URL failover (scale-out): 1..16 URLs in config.urls. We
    // rotate on every close/failure with a fixed 5 s backoff that
    // resets on successful auth. The cursor advances regardless of
    // outcome so a flapping primary does not starve the standbys.
    let fixed_backoff = Duration::from_secs(5);
    let mut cursor: usize = 0;

    loop {
        let settings = lock_credentials(&creds).config.clone();
        if settings.urls.is_empty() {
            tracing::error!("Manager client started with no URLs — config.urls is empty");
            tokio::time::sleep(fixed_backoff).await;
            continue;
        }
        let current_url = settings.urls[cursor % settings.urls.len()].clone();
        tracing::info!(
            "Connecting to manager at {current_url} (url {} of {})",
            (cursor % settings.urls.len()) + 1,
            settings.urls.len(),
        );

        // Arm the whole-handshake backstop. `handshake_backstop` resolves
        // only if the attempt fails to get an auth reply within
        // HANDSHAKE_TIMEOUT; once the session has one it pends for ever,
        // leaving the live session to run as long as it likes. Winning the
        // select drops the attempt, which cancels it and closes its socket.
        let outcome = {
            let (auth_tx, auth_rx) = oneshot::channel();
            let attempt = async {
                let ws_stream = connect(current_url.clone(), settings).await?;
                run_session(ws_stream, &creds, &deps, &mut event_rx, Some(auth_tx)).await
            };
            tokio::pin!(attempt);

            tokio::select! {
                result = &mut attempt => result,
                () = link::handshake_backstop(auth_rx, HANDSHAKE_TIMEOUT) => {
                    Err(LinkError::new(
                        LinkLoss::HandshakeTimeout,
                        format!(
                            "Handshake did not complete within {}s — abandoning the attempt",
                            HANDSHAKE_TIMEOUT.as_secs()
                        ),
                    ))
                }
            }
        };

        match outcome {
            Ok(()) => {
                tracing::info!("Manager connection to {current_url} closed normally");
            }
            Err(e) => {
                tracing::warn!("Manager connection to {current_url} failed: {e}");
                // One message per kind of loss, the specifics in `details`:
                // the manager coalesces events on their message, keeping the
                // first one's details, so a single message would show the
                // first cause against every later one.
                deps.tunnel_manager.event_sender().emit_with_details(
                    EventSeverity::Warning,
                    category::MANAGER,
                    e.loss.event_message(),
                    None,
                    serde_json::json!({
                        "error_code": e.loss.error_code(),
                        "reason": e.reason,
                        "url": link::shown_url(&current_url),
                    }),
                );
            }
        }

        // The session ended (closed, or failed to connect or run). Reflect
        // the lost link on the device's local surfaces before we back off
        // and retry. Idempotent if already disconnected.
        deps.manager_link.set_disconnected();

        cursor = cursor.wrapping_add(1);
        tracing::info!(
            "Reconnecting to next manager URL in {}s...",
            fixed_backoff.as_secs()
        );
        tokio::time::sleep(fixed_backoff).await;
    }
}

/// Open the WebSocket to the manager at `url`, over TLS as `config` asks.
/// It takes its arguments by value so the reconnect loop can take it as a
/// plain function; the loop hands it a copy of the credentials it holds.
async fn connect_to_manager(url: String, config: ManagerConfig) -> Result<ManagerWsStream, LinkError> {
    // Enforce TLS — only wss:// connections are allowed
    if !url.starts_with("wss://") {
        return Err(LinkError::new(
            LinkLoss::Settings,
            "Manager URL must use wss:// (TLS). Plaintext ws:// connections are not allowed.",
        ));
    }

    let connector = if config.accept_self_signed_cert {
        // SECURITY: Require explicit env var to allow insecure connections.
        // This prevents accidental use in production when left in config files.
        if std::env::var("BILBYCAST_ALLOW_INSECURE").as_deref() != Ok("1") {
            return Err(LinkError::new(
                LinkLoss::Settings,
                "accept_self_signed_cert is enabled but BILBYCAST_ALLOW_INSECURE=1 is not set. \
                 This is a security safeguard — self-signed cert mode disables ALL certificate \
                 validation, making the connection vulnerable to MITM attacks. Set \
                 BILBYCAST_ALLOW_INSECURE=1 to confirm this is intentional (dev/testing only).",
            ));
        }
        tracing::warn!(
            "SECURITY WARNING: accept_self_signed_cert is enabled — ALL TLS certificate \
             validation is disabled. This makes the connection vulnerable to man-in-the-middle \
             attacks. Do NOT use this in production."
        );
        // Build a rustls ClientConfig that accepts any certificate
        let tls_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(InsecureCertVerifier))
            .with_no_client_auth();
        Some(tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(tls_config)))
    } else if let Some(ref fingerprint) = config.cert_fingerprint {
        // Certificate pinning: validate CA chain AND check fingerprint
        tracing::info!("Certificate pinning enabled (fingerprint: {}...)", &fingerprint[..fingerprint.len().min(11)]);
        let root_store = rustls::RootCertStore::from_iter(
            webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
        );
        let inner = rustls::client::WebPkiServerVerifier::builder(Arc::new(root_store))
            .build()
            .map_err(|e| {
                LinkError::new(LinkLoss::Settings, format!("Failed to build certificate verifier: {e}"))
            })?;
        let verifier = PinnedCertVerifier {
            expected_fingerprint: fingerprint.clone(),
            inner,
        };
        let tls_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        Some(tokio_tungstenite::Connector::Rustls(Arc::new(tls_config)))
    } else {
        None
    };
    let ws_stream = link::dial_manager(&url, connector, DIAL_TIMEOUT).await?;

    tracing::info!("WebSocket connected, sending auth...");

    // TOFU hint: if no cert pinning is configured, suggest it
    if config.cert_fingerprint.is_none() && !config.accept_self_signed_cert {
        tracing::info!(
            "Tip: Set \"cert_fingerprint\" in the manager config to enable certificate \
             pinning (protects against compromised CAs). Use the manager's TLS certificate \
             SHA-256 fingerprint (colon-separated hex)."
        );
    }
    Ok(ws_stream)
}

/// A frame a command handler hands the session loop to write. The loop is
/// the only writer to the socket, so the handlers, which run on their own
/// tasks, queue their replies here.
struct Outbound {
    json: String,
    /// Told once the frame has been written; dropped unsent when the session
    /// ends first. Only `rotate_secret` asks, because which secret the edge
    /// presents next depends on whether its answer left.
    written: Option<oneshot::Sender<()>>,
}

impl From<String> for Outbound {
    fn from(json: String) -> Self {
        Self { json, written: None }
    }
}

/// One manager session over an open WebSocket: authenticate, then pump
/// stats, health, thumbnails, events and commands until the connection ends.
///
/// Separate from [`connect_to_manager`] so the tests can drive it over an
/// in-memory stream against a fake manager.
///
/// Whatever it learns about the credentials goes into `creds` at once, before
/// any local `.await`, so it survives however the session ends — a close, a
/// reset, the silence watchdog or the write bound. Nothing is handed back in
/// the result.
///
/// **Link-state invariant:** on a successful `auth_ok` / `register_ack` this
/// calls `manager_link.set_connected()` mid-function (it does NOT mark the link
/// disconnected on any of its return paths). The caller (`manager_client_loop`)
/// is responsible for calling `manager_link.set_disconnected()` after every
/// return — both `Ok` and `Err`. If a future early-return is added AFTER the
/// `set_connected()` calls below, it must preserve this contract: leave the
/// disconnect to the caller's unconditional `set_disconnected()`, or the local
/// `/health` + monitor surfaces will latch a stale "Connected" state after the
/// session has actually ended.
async fn run_session<T>(
    ws_stream: tokio_tungstenite::WebSocketStream<T>,
    creds: &SharedCredentials,
    deps: &ManagerClientDeps,
    event_rx: &mut mpsc::Receiver<Event>,
    mut auth_done: Option<oneshot::Sender<()>>,
) -> Result<(), LinkError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // Destructured so the body keeps the bindings it always had.
    let ManagerClientDeps {
        flow_manager,
        tunnel_manager,
        ws_stats_tx,
        app_config,
        config_path,
        secrets_path,
        api_addr,
        monitor_addr,
        webrtc_sessions,
        resource_state,
        static_caps,
        live_gpu,
        standby_listeners,
        cellular_cache,
        starlink_cache,
        start_time,
        manager_link,
    } = deps;
    let api_addr = api_addr.as_str();
    let monitor_addr = monitor_addr.as_deref();
    let start_time = *start_time;

    let (mut ws_write, mut ws_read) = ws_stream.split();

    // Step 1: Send auth message as first frame, with the credentials as they
    // stand at this attempt.
    let auth_msg = build_auth_message(&lock_credentials(creds).config);
    if let Ok(json) = serde_json::to_string(&auth_msg) {
        // A stalled peer stops draining long before it closes, so this write
        // blocks as readily as the dial does.
        match tokio::time::timeout(AUTH_SEND_TIMEOUT, ws_write.send(Message::Text(json.into())))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(LinkError::new(LinkLoss::ConnectionError, format!("Failed to send auth: {e}")));
            }
            Err(_) => {
                return Err(LinkError::new(
                    LinkLoss::HandshakeTimeout,
                    format!("Auth send timed out after {}s", AUTH_SEND_TIMEOUT.as_secs()),
                ));
            }
        }
    }

    // Step 2: Wait for auth response (auth_ok, register_ack, or auth_error)
    let reply = match tokio::time::timeout(AUTH_REPLY_TIMEOUT, ws_read.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text,
        // A close frame — a draining manager, a proxy in front of one — ends
        // the connection as the end of the stream does; it is not a reply.
        Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
            return Err(LinkError::new(LinkLoss::ConnectionError, "Connection closed during auth"));
        }
        Ok(Some(Ok(_))) => {
            return Err(LinkError::new(LinkLoss::Protocol, "Unexpected non-text auth response"));
        }
        Ok(Some(Err(e))) => {
            return Err(LinkError::new(LinkLoss::ConnectionError, format!("WebSocket error during auth: {e}")));
        }
        Err(_) => {
            return Err(LinkError::new(
                LinkLoss::HandshakeTimeout,
                format!("Auth response timeout ({}s)", AUTH_REPLY_TIMEOUT.as_secs()),
            ));
        }
    };
    let response: serde_json::Value = serde_json::from_str(&reply)
        .map_err(|e| LinkError::new(LinkLoss::Protocol, format!("Invalid auth response: {e}")))?;

    // The reply is in hand: disarm the handshake backstop before anything
    // below awaits local state. By now the manager has acted on the auth — on
    // a registration it has spent the token and stored the secret it issued —
    // so a backstop firing from here could only cancel the work that keeps
    // what it issued. A registration cancelled while it waited on the config
    // lock left the node with a spent token and no secret, locked out even
    // across a restart. Every step before this one has its own deadline.
    if let Some(tx) = auth_done.take() {
        let _ = tx.send(());
    }

    match response["type"].as_str().unwrap_or("") {
        "auth_ok" => {
            tracing::info!("Authenticated with manager");
            // Device-local link indicator: an authenticated session is
            // now live. Surfaced on the edge's own /health + monitor UI.
            manager_link.set_connected();
            tunnel_manager.event_sender().emit(
                EventSeverity::Info,
                category::MANAGER,
                "Connected to manager",
            );
            // After a rotation the files hold the secret presented first,
            // which the manager may never have stored. Save the one it just
            // accepted, so a restart presents it too.
            let settled = {
                let mut held = lock_credentials(creds);
                held.accepted().then(|| (held.config.node_id.clone(), held.config.node_secret.clone()))
            };
            if let Some((Some(node_id), Some(node_secret))) = settled {
                match save_node_secret(app_config, config_path, secrets_path, &node_id, &node_secret).await {
                    Ok(()) => tracing::info!(
                        "Manager accepted a node secret after a rotation; saved it to {}",
                        secrets_path.display()
                    ),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to save the node secret the manager accepted: {e}; after a restart \
                             the edge may present one the manager does not hold"
                        );
                        emit_credentials_not_saved(tunnel_manager.event_sender(), "fallback_accepted", &e);
                    }
                }
            }
            // First successful auth on the new binary post-upgrade —
            // tells the boot watchdog that the new version reached
            // the network, so it can promote `pending_health → stable`
            // once the configured boot_health_window elapses.
            if let Some(ref up_cfg) = app_config.read().await.upgrades {
                crate::upgrade::watchdog::record_healthy_beat(&up_cfg.install_root);
            }
        }
        "register_ack" => {
            let payload = &response["payload"];
            let node_id = payload["node_id"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let node_secret = payload["node_secret"]
                .as_str()
                .unwrap_or("")
                .to_string();
            tracing::info!("Registered with manager: node_id={node_id}");
            // Device-local link indicator: registration counts as an
            // authenticated session for the operator-facing surfaces.
            manager_link.set_connected();
            tunnel_manager.event_sender().emit(
                EventSeverity::Info,
                category::MANAGER,
                "Connected to manager",
            );

            if !node_id.is_empty() && !node_secret.is_empty() {
                // In memory first, before anything awaits: whatever ends
                // this session from here on, the next attempt presents what
                // the manager just issued rather than the token it spent.
                lock_credentials(creds).registered(node_id.clone(), node_secret.clone());
                tunnel_manager.set_manager_node_id(node_id.clone());
                persist_credentials(
                    app_config,
                    config_path,
                    secrets_path,
                    &node_id,
                    &node_secret,
                    tunnel_manager.event_sender(),
                )
                .await;
            }
        }
        "auth_error" => {
            let msg = response["message"]
                .as_str()
                .unwrap_or("Unknown auth error");
            tunnel_manager.event_sender().emit(
                EventSeverity::Critical,
                category::MANAGER,
                format!("Manager authentication failed: {msg}"),
            );
            // Present the next candidate secret, if a rotation left one.
            lock_credentials(creds).rejected();
            return Err(LinkError::new(LinkLoss::AuthRejected, format!("Auth rejected: {msg}")));
        }
        other => {
            return Err(LinkError::new(LinkLoss::Protocol, format!("Unexpected auth response type: {other}")));
        }
    }

    // Now in the authenticated session — run the main loop
    let mut stats_rx = ws_stats_tx.subscribe();

    // Per-interface bandwidth sampler. State (last byte counters per
    // iface) lives here so deltas survive across health ticks. The
    // first sample after auth has no prior counters, so rx_bps / tx_bps
    // come back as None on tick #1; from tick #2 onwards they're real.
    let mut network_sampler = crate::util::network_interfaces::NetworkSampler::with_caches(
        cellular_cache.clone(),
        starlink_cache.clone(),
    );

    // The session's liveness clock starts here: the manager's first ping
    // arms the watchdog, its gap measured from now (see `InboundCadence`).
    let cadence = std::sync::Mutex::new(InboundCadence::new(tokio::time::Instant::now()));

    let mut ping_interval = tokio::time::interval(Duration::from_secs(15));
    // Periodic stats timer ensures tunnel-only nodes (no flows) still send
    // stats to the manager. Without this, nodes with 0 flows never fire
    // stats_rx and the manager never receives tunnel stats.
    let mut stats_interval = tokio::time::interval(Duration::from_secs(1));
    stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Outbound queue: spawned per-command handler tasks send their
    // command_ack / config_response / pong frames via this channel rather
    // than touching `ws_write` directly. The main loop is the sole writer
    // to the socket, draining `out_rx` alongside its own stats / health
    // / thumbnail / event paths. Buffer is generous (256) because every
    // command produces exactly one outbound frame and command_acks are
    // small, but a sustained burst from the manager (cluster reconcile,
    // boot-time fan-out) can pile up briefly.
    let (out_tx, mut out_rx) = mpsc::channel::<Outbound>(256);

    // Event-driven thumbnail delivery: the thumbnail generators notify this
    // shared handle on every successful capture (input switch, freeze,
    // signal change, steady-state tick). The fallback tick is a long-period
    // safety net that also covers the cold-start case after a manager
    // reconnect, where the generation counters may already be at their
    // latest value with no pending notification.
    let thumbnail_notify = flow_manager.stats().thumbnail_update_notify.clone();
    let mut thumbnail_fallback = tokio::time::interval(Duration::from_secs(15));
    thumbnail_fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Track last-sent generation per flow to avoid re-sending unchanged thumbnails
    let mut thumbnail_generations: HashMap<String, u64> = HashMap::new();

    // The manager's frames are read beside the loop, not in one of its
    // branches: see `link::read_inbound` for why. Text, binary and the end of
    // the stream reach the loop over this queue; pings stop at the reader.
    let (inbound_tx, mut inbound_rx) = mpsc::channel::<Inbound>(INBOUND_QUEUE);
    let reader = link::read_inbound(ws_read, &cadence, inbound_tx);

    // Every write below goes through `send_bounded`, so none of them can park
    // the session for good: a write the manager has stopped draining ends it
    // after WRITE_STALL_LIMIT, a failed one ends it as a close does.
    let session = async {
        // The first health frame, inside the session so the write bound
        // covers it like every other write.
        let health = build_health_message(
            flow_manager,
            api_addr,
            monitor_addr,
            resource_state,
            static_caps,
            live_gpu,
            Some(&mut network_sampler),
            Some(cellular_cache),
            Some(starlink_cache),
            start_time,
        );
        if let Ok(json) = serde_json::to_string(&health) {
            send_bounded(&mut ws_write, Message::Text(json.into())).await?;
        }

        loop {
            tokio::select! {
                stats_result = stats_rx.recv() => {
                    match stats_result {
                        Ok(stats_json) => {
                            // Collect tunnel stats alongside flow stats
                            let tunnel_statuses: Vec<serde_json::Value> = tunnel_manager
                                .list_tunnels()
                                .into_iter()
                                .map(|ts| serde_json::to_value(ts).unwrap_or_default())
                                .collect();

                            let flows_value = serde_json::from_str::<serde_json::Value>(&stats_json).unwrap_or_default();
                            let total_flows = flows_value.as_array().map_or(0, |a| a.len());

                            let standby = standby_listeners.as_ref()
                                .map(|sl| sl.snapshot().into_iter()
                                    .map(|s| serde_json::to_value(s).unwrap_or_default())
                                    .collect::<Vec<_>>());

                            let mut payload = serde_json::json!({
                                "flows": flows_value,
                                "tunnels": tunnel_statuses,
                                "uptime_secs": start_time.elapsed().as_secs(),
                                "active_flows": flow_manager.active_flow_count(),
                                "total_flows": total_flows,
                                "system_resources": build_system_resources_payload(resource_state)
                            });
                            if let Some(sb) = standby {
                                payload["standby_inputs"] = serde_json::Value::Array(sb);
                            }
                            let envelope = serde_json::json!({
                                "type": "stats",
                                "timestamp": chrono::Utc::now().to_rfc3339(),
                                "payload": payload
                            });
                            if let Ok(json) = serde_json::to_string(&envelope) {
                                send_bounded(&mut ws_write, Message::Text(json.into())).await?;
                            }
                            // Reset the periodic timer since we just sent stats
                            stats_interval.reset();
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::debug!("Manager client lagged {n} stats messages");
                        }
                        Err(_) => break,
                    }
                }

                // Periodic stats for tunnel-only nodes (no flows to trigger stats_rx)
                _ = stats_interval.tick() => {
                    let tunnel_statuses: Vec<serde_json::Value> = tunnel_manager
                        .list_tunnels()
                        .into_iter()
                        .map(|ts| serde_json::to_value(ts).unwrap_or_default())
                        .collect();

                    let standby = standby_listeners.as_ref()
                        .map(|sl| sl.snapshot().into_iter()
                            .map(|s| serde_json::to_value(s).unwrap_or_default())
                            .collect::<Vec<_>>());

                    let mut payload = serde_json::json!({
                        "flows": [],
                        "tunnels": tunnel_statuses,
                        "uptime_secs": start_time.elapsed().as_secs(),
                        "active_flows": flow_manager.active_flow_count(),
                        "total_flows": flow_manager.active_flow_count(),
                        "system_resources": build_system_resources_payload(resource_state)
                    });
                    if let Some(sb) = standby {
                        payload["standby_inputs"] = serde_json::Value::Array(sb);
                    }
                    let envelope = serde_json::json!({
                        "type": "stats",
                        "timestamp": chrono::Utc::now().to_rfc3339(),
                        "payload": payload
                    });
                    if let Ok(json) = serde_json::to_string(&envelope) {
                        send_bounded(&mut ws_write, Message::Text(json.into())).await?;
                    }
                }

                // Drain queued outbound frames produced by spawned per-command
                // handler tasks. Keeping the socket writer single-owner here
                // avoids interleaving partial Text frames from concurrent
                // tasks.
                Some(frame) = out_rx.recv() => {
                    send_bounded(&mut ws_write, Message::Text(frame.json.into())).await?;
                    if let Some(written) = frame.written {
                        let _ = written.send(());
                    }
                }

                inbound = inbound_rx.recv() => {
                    match inbound {
                        Some(Inbound::Text(text)) => {
                            // Spawn per-message so a long-running command
                            // (media upload chunk, update_config, etc.) can
                            // never park the session loop. Each handler
                            // emits its reply via `out_tx` which the loop
                            // drains alongside stats / health / thumbnails.
                            let flow_manager = flow_manager.clone();
                            let tunnel_manager = tunnel_manager.clone();
                            let app_config = app_config.clone();
                            let config_path = config_path.clone();
                            let secrets_path = secrets_path.clone();
                            let webrtc_sessions = webrtc_sessions.clone();
                            let creds = creds.clone();
                            let out_tx = out_tx.clone();
                            tokio::spawn(async move {
                                handle_manager_message(
                                    &text, &flow_manager, &tunnel_manager, &app_config,
                                    &config_path, &secrets_path, &webrtc_sessions, &creds, &out_tx,
                                ).await;
                            });
                        }
                        Some(Inbound::Binary(bytes)) => {
                            // Binary frames carry media-upload chunks with no
                            // base64 inflation. Spawn per-frame like the Text arm
                            // so a slow disk write never parks the session loop;
                            // the `command_ack` reply rides `out_tx` (single-owner
                            // writer rule).
                            let tunnel_manager = tunnel_manager.clone();
                            let out_tx = out_tx.clone();
                            tokio::spawn(async move {
                                handle_manager_binary(&bytes, &tunnel_manager, &out_tx).await;
                            });
                        }
                        Some(Inbound::Closed) | None => {
                            tracing::info!("The manager closed the connection");
                            break;
                        }
                        Some(Inbound::Failed(e)) => {
                            return Err(SessionEnd::Lost(LinkError::new(
                                LinkLoss::ConnectionError,
                                format!("WebSocket error: {e}"),
                            )));
                        }
                    }
                }

                _ = ping_interval.tick() => {
                    let pong = serde_json::json!({
                        "type": "health",
                        "timestamp": chrono::Utc::now().to_rfc3339(),
                        "payload": build_health_payload(
                            flow_manager,
                            api_addr,
                            monitor_addr,
                            resource_state,
                            static_caps,
                            live_gpu,
                            Some(&mut network_sampler),
                            Some(cellular_cache),
                            Some(starlink_cache),
                            start_time,
                        )
                    });
                    if let Ok(json) = serde_json::to_string(&pong) {
                        send_bounded(&mut ws_write, Message::Text(json.into())).await?;
                    }
                }

                // Thumbnail push — fires when any ThumbnailAccumulator stores a
                // new JPEG (input switch / freeze detection / steady-state tick).
                _ = thumbnail_notify.notified() => {
                    send_pending_thumbnails(flow_manager, &mut thumbnail_generations, &mut ws_write).await?;
                }

                // Safety-net fallback. Covers the cold-start case after reconnect
                // (the notifier may have no permit waiting) and shields against
                // any missed notification.
                _ = thumbnail_fallback.tick() => {
                    send_pending_thumbnails(flow_manager, &mut thumbnail_generations, &mut ws_write).await?;
                }

                // Forward queued events to the manager
                Some(event) = event_rx.recv() => {
                    let envelope = build_event_envelope(&event);
                    if let Ok(json) = serde_json::to_string(&envelope) {
                        send_bounded(&mut ws_write, Message::Text(json.into())).await?;
                    }
                }
            }
        }
        Ok::<(), SessionEnd>(())
    };
    link::race_session(session, reader, &cadence).await
}

/// Build the auth message sent as the first WebSocket frame.
/// Contains either registration_token OR node_id + node_secret.
/// WebSocket protocol version. Sent in auth payload so the manager can detect
/// mismatches. MUST track `bilbycast-manager/crates/manager-core/src/models/
/// ws_protocol.rs::WS_PROTOCOL_VERSION` — this edge ships the v4 surface:
/// v3 (capability bits, direction-tagged VAAPI caps, assembly hot-swap, hot
/// add/remove input) PLUS the binary media-upload frame (`Message::Binary`
/// chunk transport, no base64). The manager gates binary-frame sends on
/// `protocol_version >= 4`, so a stale advertisement would make media uploads
/// fail loudly with a compatibility alarm instead of using the binary path.
const WS_PROTOCOL_VERSION: u32 = 4;

fn build_auth_message(config: &ManagerConfig) -> serde_json::Value {
    if let (Some(node_id), Some(node_secret)) = (&config.node_id, &config.node_secret) {
        serde_json::json!({
            "type": "auth",
            "payload": {
                "node_id": node_id,
                "node_secret": node_secret,
                "software_version": env!("CARGO_PKG_VERSION"),
                "protocol_version": WS_PROTOCOL_VERSION
            }
        })
    } else if let Some(token) = &config.registration_token {
        serde_json::json!({
            "type": "auth",
            "payload": {
                "registration_token": token,
                "software_version": env!("CARGO_PKG_VERSION"),
                "protocol_version": WS_PROTOCOL_VERSION
            }
        })
    } else {
        serde_json::json!({
            "type": "auth",
            "payload": {}
        })
    }
}

fn build_health_message(
    flow_manager: &FlowManager,
    api_addr: &str,
    monitor_addr: Option<&str>,
    resource_state: &SystemResourceState,
    static_caps: &crate::engine::hardware_probe::StaticCapabilities,
    live_gpu: &crate::engine::hardware_probe::LiveUtilizationState,
    network_sampler: Option<&mut crate::util::network_interfaces::NetworkSampler>,
    cellular_cache: Option<&Arc<crate::util::cellular::CellularCache>>,
    starlink_cache: Option<&Arc<crate::util::starlink::StarlinkCache>>,
    start_time: Instant,
) -> serde_json::Value {
    serde_json::json!({
        "type": "health",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "payload": build_health_payload(flow_manager, api_addr, monitor_addr, resource_state, static_caps, live_gpu, network_sampler, cellular_cache, starlink_cache, start_time)
    })
}

pub(crate) fn build_health_payload(
    flow_manager: &FlowManager,
    api_addr: &str,
    monitor_addr: Option<&str>,
    resource_state: &SystemResourceState,
    static_caps: &crate::engine::hardware_probe::StaticCapabilities,
    live_gpu: &crate::engine::hardware_probe::LiveUtilizationState,
    network_sampler: Option<&mut crate::util::network_interfaces::NetworkSampler>,
    cellular_cache: Option<&Arc<crate::util::cellular::CellularCache>>,
    starlink_cache: Option<&Arc<crate::util::starlink::StarlinkCache>>,
    start_time: Instant,
) -> serde_json::Value {
    // Capabilities are mostly compile-time/probe-derived; the `"cellular"` bit
    // is runtime — advertised whenever the poller has at least one source
    // (configured RutOS uplink or auto-detected modem), independent of whether
    // a snapshot is currently fresh, so it stays stable while data ages out.
    let mut caps = edge_capabilities();
    if cellular_cache.map(|c| c.has_sources()).unwrap_or(false) {
        caps.push("cellular");
        // `cellular-control` advertises that an operator can wake a dormant
        // USB-modem bond leg from the manager — true only when the host
        // keep-alive daemon is running to service the request (status-file
        // heartbeat fresh). Gated so the UI never shows a dead Wake button.
        if crate::util::cellular::wake_control_available() {
            caps.push("cellular-control");
        }
    }
    // `"starlink"` is the dish-telemetry sibling of `"cellular"` — advertised
    // whenever the Starlink poller has at least one configured dish, so the UI
    // gates the dish signal strip + bond-leg strip on it.
    if starlink_cache.map(|c| c.has_sources()).unwrap_or(false) {
        caps.push("starlink");
    }
    // `"bond-broker"` advertises the shared-leg broker is active (on by
    // default) so the manager UI can render the priority-aware Shared Uplink
    // Contention card. The card itself only appears once a leg is actually
    // shared by ≥2 flows (non-empty `bond_leg_contention`).
    if crate::engine::bond_leg_broker::broker().enabled() {
        caps.push("bond-broker");
    }
    #[allow(unused_mut)]
    let mut payload = serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": start_time.elapsed().as_secs(),
        "active_flows": flow_manager.active_flow_count(),
        "total_flows": flow_manager.active_flow_count(),
        "api_addr": api_addr,
        "monitor_addr": monitor_addr,
        // Capability advertisement. The manager UI gates feature controls
        // per-node on the presence of these strings (e.g. ST 2110 form
        // sections, Phase B audio_encode block). Older edges that don't
        // include this field are treated as "no advertised features" by
        // the manager — the field is `Option` with `serde(default)` on
        // the manager side.
        "capabilities": caps,
        "system_resources": build_system_resources_payload(resource_state),
        // Static + live HW / SW resource budget. Manager UI keys off the
        // `"resources"` capability string to render the Resources card
        // and the per-flow Resource-impact widget.
        "resource_budget": build_resource_budget_payload(flow_manager, static_caps, live_gpu),
        // Hot-path scheduling status — surfaces whether the operator's
        // production tuning (mlockall, SCHED_FIFO, RLIMIT_RTPRIO) has
        // actually landed. The manager UI can flag a degraded state
        // ("running at SCHED_OTHER — expect 1–5 ms PCR_AC jitter")
        // without the operator chasing the value through logs.
        // Backward-compatible additive field — old managers ignore it.
        "scheduling_status": build_scheduling_status_payload(),
    });
    // Node-level PTP state — one-shot poll so the manager's Time page
    // shows lock status without requiring a running ST 2110 flow.
    {
        let ptp = crate::engine::st2110::ptp::poll_once_from_config();
        let ptp_settings = crate::util::ptp_config::load();
        if let Ok(v) = serde_json::to_value(&ptp) {
            let obj = payload.as_object_mut().unwrap();
            obj.insert("ptp_state".into(), v);
            obj.insert(
                "ptp_mode".into(),
                serde_json::Value::String(ptp_settings.mode.as_str().to_string()),
            );
        }
    }
    // Per-interface enumeration. Empty Vec → omit (defensive: if_addrs
    // can fail in some containerised environments). Manager UI hides
    // the card unless the `"network-info"` capability is also present.
    {
        // When a long-lived sampler is supplied (manager-client task)
        // we get rate-derivation across ticks; the monitor /health
        // endpoint passes None and falls back to static enumeration.
        let ifaces = match network_sampler {
            Some(sampler) => sampler.sample(),
            None => crate::util::network_interfaces::enumerate(),
        };
        if !ifaces.is_empty()
            && let Ok(v) = serde_json::to_value(&ifaces) {
                payload
                    .as_object_mut()
                    .map(|o| o.insert("network_interfaces".into(), v));
            }
    }
    // Shared-leg capacity-broker contention — one entry per physical uplink
    // shared by ≥1 bonded flow, each flow's demand vs. its fair-share
    // allocation. Empty → omit. Manager UI gates on the "bond-broker"
    // capability (additive field; older managers ignore it).
    {
        let contention = crate::engine::bond_leg_broker::broker().contention_snapshot();
        if !contention.is_empty()
            && let Ok(v) = serde_json::to_value(&contention) {
                payload
                    .as_object_mut()
                    .map(|o| o.insert("bond_leg_contention".into(), v));
            }
    }
    // Local-display enumeration. Linux-only and gated on the `display`
    // Cargo feature; absent on every other build so older managers /
    // non-display edges remain wire-compatible.
    #[cfg(all(feature = "display", target_os = "linux"))]
    {
        let devs = crate::display::cached_displays();
        if !devs.is_empty()
            && let Ok(json) = serde_json::to_value(devs.as_slice()) {
                payload
                    .as_object_mut()
                    .map(|o| o.insert("display_devices".into(), json));
            }
    }
    // Multiviewer heads this node can drive. Same shape and same placement as
    // `display_devices` directly above, which is the precedent
    // MULTIVIEWER_PLAN.md names for it: a head is a capability discovered from
    // the health tick, never operator-declared config.
    //
    // The manager mirrors these into `mv_heads` keyed on `(node_id, head_id)`,
    // so re-advertising the same head on every tick updates one row rather than
    // minting a new one, and `last_seen_at` is what ages a head out.
    //
    // Empty → omit the field entirely, matching every other optional block
    // here. An edge with no encoder backend advertises no head, so the manager
    // never offers a wall on a node that would refuse it at flow start.
    #[cfg(feature = "multiviewer")]
    {
        let heads = crate::engine::input_mosaic::advertised_heads();
        if !heads.is_empty()
            && let Ok(json) = serde_json::to_value(heads.as_slice()) {
                payload
                    .as_object_mut()
                    .map(|o| o.insert("mv_heads".into(), json));
            }
    }
    // Per-port DeckLink hardware status (signal lock, genlock, detected raster,
    // PCIe link). Gated on the `sdi-decklink` Cargo feature; absent on every
    // other build so older managers / non-SDI edges stay wire-compatible. A
    // lock-free atomic load — the ~25 ms SDK sweep runs on the background
    // status poller, never on this tick.
    #[cfg(feature = "sdi-decklink")]
    {
        let ports = crate::engine::decklink::status::cached();
        if !ports.is_empty()
            && let Ok(json) = serde_json::to_value(ports.as_slice()) {
                payload
                    .as_object_mut()
                    .map(|o| o.insert("sdi_devices".into(), json));
            }
    }
    // System-clock discipline (adjtimex read). Inserted only when probe()
    // returns Some — non-Linux hosts and seccomp-blocked adjtimex omit the
    // field, so older managers and clock-less hosts stay wire-compatible.
    // Manager UI hides the card unless the `"clock-sync"` capability is also
    // present. Reflects the wallclock master's underlying CLOCK_MONOTONIC
    // discipline (chrony / ntpd / phc2sys vs free-running).
    if let Some(status) = crate::util::clock_sync::probe()
        && let Ok(v) = serde_json::to_value(&status) {
            payload
                .as_object_mut()
                .map(|o| o.insert("clock_sync".into(), v));
        }
    payload
}

fn build_system_resources_payload(state: &SystemResourceState) -> serde_json::Value {
    serde_json::json!({
        "cpu_percent": state.cpu_percent_f64(),
        "ram_percent": state.ram_percent_f64(),
        "ram_used_mb": state.ram_used_mb.load(std::sync::atomic::Ordering::Relaxed),
        "ram_total_mb": state.ram_total_mb.load(std::sync::atomic::Ordering::Relaxed)
    })
}

/// Aggregate hot-path scheduling state captured at startup + accrued
/// per wire-emit thread.
///
/// The manager UI uses `sched_fifo_granted` + `sched_fifo_failed` to
/// flag a "running degraded" warning on the per-node Resources card —
/// silent fallback to SCHED_OTHER is the single most common cause of
/// elevated PCR_AC jitter in field deployments. `mlockall_status`
/// surfaces whether the operator enabled the page-fault stall guard.
fn build_scheduling_status_payload() -> serde_json::Value {
    use crate::util::runtime_diag::{
        mlockall_status, rlimit_rtprio_max, sched_fifo_failed_any, sched_fifo_granted_any,
    };
    serde_json::json!({
        "mlockall": mlockall_status(),
        "sched_fifo_granted": sched_fifo_granted_any(),
        "sched_fifo_failed": sched_fifo_failed_any(),
        "rlimit_rtprio_max": rlimit_rtprio_max(),
    })
}

fn build_resource_budget_payload(
    flow_manager: &FlowManager,
    static_caps: &crate::engine::hardware_probe::StaticCapabilities,
    live_gpu: &crate::engine::hardware_probe::LiveUtilizationState,
) -> serde_json::Value {
    let units_total = crate::engine::hardware_probe::compute_units_total(&static_caps.cpu);
    let units_used = flow_manager.total_cost_units();
    let hw_session_usage = flow_manager.total_hw_sessions();
    let live = live_gpu.snapshot();
    let mut payload = serde_json::json!({
        "hw_encoders": static_caps.hw_encoders,
        "hw_decoders": static_caps.hw_decoders,
        "cpu": static_caps.cpu,
        "sw_capacity": static_caps.sw_capacity,
        "units_total": units_total,
        "units_used": units_used,
        "hw_session_usage": hw_session_usage,
        "live": live,
    });
    // Per-family session limits — additive on the wire; older managers
    // ignore unknown fields. Only emit when at least one family was
    // probed so we don't waste 18 bytes of `{}` per health tick on
    // hosts that have no HW accelerators or where probing was disabled.
    if !static_caps.hw_encoder_session_limits.is_empty()
        && let Ok(v) = serde_json::to_value(&static_caps.hw_encoder_session_limits) {
            payload
                .as_object_mut()
                .map(|o| o.insert("hw_encoder_session_limits".into(), v));
        }
    if !static_caps.hw_decoder_session_limits.is_empty()
        && let Ok(v) = serde_json::to_value(&static_caps.hw_decoder_session_limits) {
            payload
                .as_object_mut()
                .map(|o| o.insert("hw_decoder_session_limits".into(), v));
        }
    if !static_caps.hw_encoder_chroma.is_empty()
        && let Ok(v) = serde_json::to_value(&static_caps.hw_encoder_chroma) {
            payload
                .as_object_mut()
                .map(|o| o.insert("hw_encoder_chroma".into(), v));
        }
    // VAAPI direction-tagged capability (WS_PROTOCOL_VERSION ≥ 2). Older
    // managers ignore the field; newer ones prefer it over the legacy
    // `hw_encoders.{h264,hevc}_vaapi` mirror, which we keep populating
    // for backwards compatibility.
    if !static_caps.vaapi.is_empty()
        && let Ok(v) = serde_json::to_value(&static_caps.vaapi) {
            payload
                .as_object_mut()
                .map(|o| o.insert("vaapi".into(), v));
        }
    // Why a hardware encoder family is unusable here — "blocked" (GPU
    // present but the sandbox / permissions won't let us open it),
    // "busy" (session slots exhausted), "no_driver" (no such GPU on this
    // box) or "not_built" (the GPU is present and healthy; this binary
    // simply has no encoder for it — the `video-encoder-*` features are
    // off by default). Additive; present whenever at least one family
    // answered one of those, so a healthy host sends nothing and so does
    // a host whose missing families have no hardware behind them. A
    // no-HW-encoder build on a box with a GPU now DOES send this, which
    // is the whole point of `not_built` — the manager must not fold an
    // unrecognised status into "blocked", or an idle-but-fine GPU reads
    // as a misconfigured one.
    if let Some(diags) = &static_caps.hw_encoder_diagnostics
        && let Ok(v) = serde_json::to_value(diags) {
            payload
                .as_object_mut()
                .map(|o| o.insert("hw_encoder_diagnostics".into(), v));
        }
    // Live thread inventory — counts of hot-path OS threads currently
    // running. Surfaces the Stage 1 codec-thread fleet, Stage 2 PID-bus
    // threads (when wired), and Stage 3 PCR PLL sampler threads (when
    // wired). The wire-emit count comes from active outputs (one
    // wire-emit thread per UDP-socket-owning output). Additive on the
    // wire — older managers ignore the field.
    let threads_payload = serde_json::json!({
        "codec_pool_count": crate::util::runtime_diag::codec_thread_count(),
    });
    payload
        .as_object_mut()
        .map(|o| o.insert("threads".into(), threads_payload));
    payload
}

/// Return the list of capability strings advertised by this build.
///
/// Always includes the ST 2110 Phase 1 capabilities (the default build
/// ships them all) and the Phase B `audio-encode` capability (the
/// ffmpeg-sidecar audio encoder is unconditionally compiled into every
/// build — ffmpeg itself is a runtime dependency, gated lazily on the
/// per-output `audio_encode` block). The `ptp-internal` feature is
/// reflected as an additional `"ptp-internal"` string for completeness.
/// Every Cargo feature compiled into this binary, resolved purely by `cfg!`.
///
/// Deliberately distinct from [`edge_capabilities`], and the difference is the
/// whole point. A capability answers "can this node offer X, here, now" — for
/// several bits that means a feature **and** a boot probe that found hardware,
/// so a cold call omits `display`, `sdi-decklink` and the `video-decoder-*`
/// bits even in a binary that contains them. This answers "did feature X reach
/// the binary at all", which is the question a release-artefact assertion has
/// to ask: the `*-full` binaries before v0.103.0 shipped with no
/// `sdi-decklink` in them while the release notes said otherwise, and every one
/// of those builds was green.
///
/// `pub` rather than `pub(crate)`: this crate has both a lib and a bin root and
/// each compiles this module, so a `pub(crate)` version is unreachable from the
/// *lib* crate, `dead_code` fires, and `cargo clippy -- -D warnings` fails the
/// CI gate. `pub` in a `pub mod` silences that honestly rather than with an
/// `#[allow]`.
///
/// Ordered as in `Cargo.toml`'s `[features]` block rather than alphabetically,
/// so a reviewer can diff the two by eye.
pub fn compiled_features() -> Vec<&'static str> {
    let mut f: Vec<&'static str> = Vec::new();
    if cfg!(feature = "replay") { f.push("replay"); }
    if cfg!(feature = "fdk-aac") { f.push("fdk-aac"); }
    if cfg!(feature = "media-codecs") { f.push("media-codecs"); }
    if cfg!(feature = "video-encoder-x264") { f.push("video-encoder-x264"); }
    if cfg!(feature = "video-encoder-x265") { f.push("video-encoder-x265"); }
    if cfg!(feature = "video-encoder-nvenc") { f.push("video-encoder-nvenc"); }
    if cfg!(feature = "video-encoder-qsv") { f.push("video-encoder-qsv"); }
    if cfg!(feature = "video-encoder-vaapi") { f.push("video-encoder-vaapi"); }
    if cfg!(feature = "video-encoder-rkmpp") { f.push("video-encoder-rkmpp"); }
    if cfg!(feature = "video-encoders-full") { f.push("video-encoders-full"); }
    if cfg!(feature = "multiviewer") { f.push("multiviewer"); }
    if cfg!(feature = "display") { f.push("display"); }
    if cfg!(feature = "mxl") { f.push("mxl"); }
    if cfg!(feature = "sdi-decklink") { f.push("sdi-decklink"); }
    if cfg!(feature = "mxl-not-built") { f.push("mxl-not-built"); }
    if cfg!(feature = "video-decoder-nvdec") { f.push("video-decoder-nvdec"); }
    if cfg!(feature = "video-decoder-qsv") { f.push("video-decoder-qsv"); }
    if cfg!(feature = "video-decoder-vaapi") { f.push("video-decoder-vaapi"); }
    if cfg!(feature = "video-decoder-rkmpp") { f.push("video-decoder-rkmpp"); }
    if cfg!(feature = "rga-transfer") { f.push("rga-transfer"); }
    if cfg!(feature = "tls") { f.push("tls"); }
    if cfg!(feature = "webrtc") { f.push("webrtc"); }
    if cfg!(feature = "hardware-monitor-nvml") { f.push("hardware-monitor-nvml"); }
    if cfg!(feature = "ptp-internal") { f.push("ptp-internal"); }
    f
}

pub fn edge_capabilities() -> Vec<&'static str> {
    let mut caps = vec![
        // SMPTE ST 2110 Phase 1 (audio + ancillary)
        "st2110-30",
        "st2110-31",
        "st2110-40",
        // SMPTE ST 2110 Phase 2 (uncompressed video, RFC 4175)
        "st2110-20",
        "st2110-23",
        "ptp",
        "is-04",
        "is-05",
        "is-08",
        "bcp-004",
        "redundancy-2022-7",
        // Phase B compressed-audio bridge: ffmpeg-sidecar audio encoder
        // on RTMP / HLS / WebRTC outputs.
        "audio-encode",
        // This edge supports flows with no input — standalone output
        // definitions whose input is connected at runtime by the manager.
        "optional-input",
        // Resource budget: HW encoder/decoder probe + SW capacity
        // estimate + live unit-utilization. Manager UI keys the
        // Resources card + per-flow Resource-impact widget off this.
        "resources",
        // ETSI TR 101 290 priorities 1, 2, and 3 (P2-extended PTS / CAT
        // / PCR-repetition split + P3 NIT / SDT / EIT / TDT / RST /
        // Unreferenced_PID counters). The manager UI gates the new
        // sub-panel on this — older edges still expose the P1-only
        // surface they always have.
        "tr101290_full",
        // SMPTE 2022-7 seq-aware hitless on the PID-bus pre-bus path —
        // EsPacket carries upstream_seq (the datagram's sequence number
        // and the packet's place in it), and the assembly Hitless variant
        // accepts a `mode = seq_aware` selector.
        // Manager UI gates the SeqAware option on this capability.
        "hitless_2022_7",
        // Operator-driven N-input switch slot in Flow Assembly. The
        // assembly `SlotSource::Switch` variant carries 1..=64 legs and
        // an `initial_input_id`; `ActivateInput` flips every Switch
        // slot whose leg list contains the named input, with PMT
        // version bump + DI=1 + monotonic CC so receivers stay locked
        // without re-tuning. Manager UI gates the Switch option in
        // Pick Tracks + Advanced editor on this capability so older
        // edges hide the source type.
        "pid_bus_switch_slot",
        // The assembler's clock check judges what two slots can play
        // together, so the legs of a Switch slot may be on different
        // clocks. Older edges judged every leg as if all of them played
        // at once and refused such a plan; the manager gates on this.
        "pid_bus_switch_clocks",
        // An assembled program carries the PCR its input sends on a PID of
        // its own, which no slot reads, on its PCR_PID, and a Take or a plan
        // swap to such an input waits for that PCR (edge#233). Older edges
        // sent such a program with no PCR, and a Take to it held the program
        // off air: the manager's warning of that is for them alone.
        "pid_bus_pcr_feed",
        // `add_input`, and a roster edit bringing back a saved member that
        // is not running, start an input the running assembly reads as a
        // Hitless leg, and the slot takes it in place (edge#247). Older
        // edges refused it `hitless_leg_change_requires_restart`: a manager
        // refusing such an add ahead of the edge refuses it for them alone.
        "hitless_leg_hot_add",
        // PES Switch redesign Phase 3: the elementary-stream bus is
        // node-wide (Phase 1) and accepts cross-flow assembly slot
        // references (Phase 2.1+); foreign-input Essence slots resolve
        // against the owning flow's PSI catalogue (Phase 2.2b). Manager
        // UI gates the Node Bus matrix view + the bus_route switcher
        // preset action + the master-clock badge in the input picker
        // on this capability — older edges keep the per-flow assembly
        // editor only, with no matrix surface.
        "node_bus",
        // PES Switch redesign Phase 4 (audio-aligned splice MVP): the
        // `SwitchActiveInput` handler honours `splice_mode = pes_aligned`
        // on audio switch slots — buffers the slot's outbound bytes at
        // the from-leg's last fully-emitted PES boundary and concatenates
        // the to-leg's next aligned PES; on budget exhaust falls back to
        // PmtBump and emits `pes_splice_timeout`. Non-audio slots fall
        // through to PmtBump silently (video splice is a follow-up).
        // Manager UI gates the splice_mode dropdown in the assembly
        // editor on this capability so older edges hide it cleanly.
        "pes_splice",
        // Remote binary upgrade: edge accepts `upgrade_binary` WS
        // commands and stages a Sigstore-verified release tarball,
        // atomically swaps the `current` symlink, then drains and exits
        // for systemd respawn. Manager UI gates the upgrade button on
        // this capability so older edges (no upgrade module) hide it.
        "upgrade",
        // Per-flow A/V sync mux + master clock (source PCR PLL / PTP /
        // wallclock fallback). Manager UI gates the master-clock
        // telemetry card + lipsync trim knob on this. FlowStats carries
        // master_clock and the WS dispatcher accepts
        // `set_master_clock_lipsync` commands — older edges return
        // `unknown_action`.
        "master_clock",
        // Edge-added A/V skew (exact lip-sync error from PTS-touching
        // stages, stats::av_skew) + the renamed A/V mux-interleave
        // metric (FlowStats.av_interleave_flow / OutputStats.
        // av_interleave, formerly av_sync*). ADVISORY today: the
        // manager UI gates the split strips on field presence (the
        // master_clock precedent), not on this bit — advertised so
        // future tooling / fleet dashboards can detect the metric
        // generation without parsing stats shapes.
        "av-skew",
        // Per-NIC enumeration on every health tick: name, IPv4/IPv6,
        // MAC, MTU, link speed (Linux), up/down (Linux). Manager UI
        // gates the "Network Interfaces" card on this so older edges
        // hide the surface cleanly. Multi-homed edges expose every
        // wired/virtual interface — operators no longer have to SSH
        // in to find which IP is on which port.
        "network-info",
        // Egress de-jitter: compressed UDP/RTP outputs run a closed-loop
        // release-rate servo + bounded residence-cap shed in `wire_emit`,
        // so a source-rate-vs-wallclock offset or network burst is absorbed
        // (rate-matched) or shed instead of integrating into output latency
        // (the diagnosed latency runaway). Per-output `egress_buffer_ms`
        // tunes the servo setpoint; `OutputStats.egress_shed` +
        // `wire_emit_depth` report it. Manager UI gates the egress-buffer
        // knob + the de-jitter telemetry card on this so older edges hide
        // the surface. ST 2110 keeps strict raster/SO_TXTIME pacing.
        "egress_dejitter",
        // Per-output egress pacing model: compressed UDP/RTP outputs accept
        // `egress_pacing: forward | pcr | servo` (+ `egress_buffer_ms`
        // cushion, servo-only) as plain config — fully manager-configurable,
        // no env vars. Unset = auto, resolved at flow start (`pcr` when the
        // flow has a bonded input, else `forward`). Edges WITHOUT this bit
        // silently ignore the field on config push (serde unknown-field
        // tolerance), so the manager UI MUST gate the pacing dropdown on
        // this capability to avoid the silent-no-op trap.
        "egress_pacing",
        // Epoch-locked egress: cross-node release alignment for
        // compressed UDP/RTP outputs (issue #79). Independent edges
        // forwarding the same contribution feed emit the same content at
        // the same wall instant, so a downstream switcher can cut between
        // them without a timing discontinuity.
        //
        // Requires, and validation enforces: an explicit
        // `egress_pacing: "pcr"`; a single, non-assembled flow; a
        // non-transcoded output with an unambiguous PCR PID; and every
        // input either `bonded` or carrying `passthrough_clock: true` —
        // that last one is what makes the PCR content-invariant rather
        // than carrying this node's own ingest latency.
        //
        // Alignment additionally needs a group anchor, minted by the
        // manager and pushed to every member via `set_epoch_anchor`. An
        // edge WITHOUT this bit ignores the config field silently (serde
        // unknown-field tolerance), which looks exactly like success — so
        // the manager UI must gate on it.
        "epoch_lock",
        // Ingress de-jitter: raw UDP / RTP inputs run the ingress
        // counterpart to the egress servo — recover the source rate from
        // inter-PCR observations and release packets paced at that rate
        // (leaky bucket + fill servo + residence-cap shed), so every
        // downstream consumer (analysers, PCR PLL, PID bus, SRT/RIST
        // outputs) sees a smooth cadence regardless of network PDV.
        // Per-input `ingress_dejitter_ms` tunes the setpoint;
        // `InputStats.ingress_dejitter_shed` + `ingress_buffer_depth`
        // report it. Cooperates with SMPTE 2022-7 (runs after the merger).
        // Manager UI gates the per-input de-jitter knob on this.
        "ingress_dejitter",
        // Node-wide `tuning` block: the ingress de-jitter defaults
        // (`ingress_dejitter_ms` / `ingress_residence_ms`) and the startup
        // hardware-probe switches (`probe_session_limits` / `probe_4k`),
        // plus the per-input `ingress_residence_ms` override. Each of
        // these used to be an environment variable only, so an edge
        // WITHOUT this bit accepts the fields on a config push and
        // silently ignores them (serde unknown-field tolerance) — which
        // looks exactly like success. Manager UI gates the Tuning surface
        // and the per-input residence field on it.
        "node_tuning",
        // The `tuning` block ALSO carries the two media-player defaults
        // (`media_player_controller` / `media_player_pcr_deadlines`) and
        // the per-input `pcr_deadlines` override. Deliberately a separate
        // bit from `node_tuning` rather than widening it: these landed
        // after `node_tuning` shipped, so an edge from that release
        // advertises `node_tuning`, accepts the new fields on a push, and
        // ignores them — the exact accept-and-ignore trap `node_tuning`
        // itself was added to close. Reusing the bit would have recreated
        // it one release later.
        "media_player_tuning",
        // Per-input/per-output `interface_binding` field is honoured
        // (loose source-IP binding via NIC name lookup, plus per-leg
        // binding inside 2022-7 redundancy and per-endpoint binding
        // inside SRT bonding). Manager UI keys the picker dropdown off
        // this. Always present from this release on; the strict
        // companion below is conditional on CAP_NET_RAW.
        "interface-binding",
        // Media-aware multi-path bonding (bilbycast-bonding): `bonded`
        // input/output types, adaptive capacity scheduler + congestion
        // knobs, gateway-mode policy routing, session-epoch reset,
        // interface-watcher rebuilds, hold telemetry (`hold_ms`), and
        // the bond stats block on Input/OutputStats. NOTE: the manager
        // UI must NOT hide the bonded surface when this bit is absent
        // — the bonded engine shipped releases before the bit did, so
        // absence is the normal state for already-deployed bonding-
        // capable edges. The bit exists so a future manager can gate
        // NEW bonding sub-features (introduced alongside it) cleanly.
        "bonding",
        // Native plain-UDP tunnel transport (no QUIC): `TunnelConfig.transport
        // = "udp"` carries SRT/RIST over the relay's UDP rendezvous plane (or
        // direct) without QUIC's overhead / second congestion controller.
        // Manager UI gates the "Native (no QUIC)" relay option on this so it's
        // never pushed to an older edge that would reject the transport.
        "native-udp-tunnel",
        // Per-tunnel uplink (NIC) pinning on the native plain-UDP carrier:
        // `TunnelConfig.{interface, source, gateway}` send each tunnel out a
        // specific interface / source IP / gateway — same SO_BINDTODEVICE +
        // policy-route mechanism as a bonded UDP leg. Lets a path-aggregation
        // bond carried over per-leg tunnels use a distinct uplink (5G vs
        // Starlink vs ISP) per leg instead of collapsing onto the default
        // route. Manager UI gates the per-tunnel uplink picker on this so the
        // fields are never pushed to an older edge that would ignore them.
        "tunnel-nic-pin",
        // `video_encode.scan` (`auto` | `progressive` | `interlaced`) is
        // honoured: `auto` field-codes an interlaced H.264 / MPEG-2 source
        // on TS re-encodes (in the source's field order, when unscaled and
        // the resolved backend can — libx264 MBAFF, h264_nvenc / h264_qsv
        // field pictures), `interlaced` forces it.
        // An edge WITHOUT this bit ignores the field on a push (serde
        // unknown-field tolerance) and codes progressive, which looks like
        // success — so the manager UI must gate the scan picker on it.
        "video-encode-scan",
        // `audio_encode.ts_signalling` (`auto` | `dvb` | `atsc`) is
        // honoured: under `auto` an AC-3 re-encode of a DVB-flavoured
        // source goes out as stream_type 0x06 + AC-3 descriptor, `atsc`
        // pins 0x81, `dvb` pins 0x06. The field shipped in the same
        // release as `video-encode-scan`, so a manager may gate on either
        // bit; this one names the feature it gates. An edge advertising
        // neither this bit nor `video-encode-scan` (older than 0.112.0)
        // accepts the field on a push, ignores it (serde unknown-field
        // tolerance) and always signals AC-3 as 0x81, so gate on either
        // bit, never on this one alone.
        "audio-ts-signalling",
        // `redundancy.path_differential_ms` on an SRT input is honoured:
        // the 2022-7 pair holds each packet that long and releases in seq
        // order, as the RTP input does. An edge WITHOUT this bit accepts
        // the field on a push and ignores it (serde unknown-field
        // tolerance), merging unbuffered, which looks like success — so
        // the manager UI must gate the SRT field on it.
        "srt-path-differential",
    ];
    // Strict mode (`SO_BINDTODEVICE`) requires `CAP_NET_RAW`. Probed
    // once at startup; advertised only when the setsockopt actually
    // succeeds. Operators grant the cap via the
    // `packaging/strict-binding.conf` systemd drop-in. Manager UI
    // gates the strict checkbox on this — no-cap edges still see the
    // (loose-only) picker, just without the strict toggle.
    if crate::util::socket::probe_strict_binding_supported() {
        caps.push("interface-binding-strict");
    }
    if cfg!(feature = "ptp-internal") {
        caps.push("ptp-internal");
    }
    // Bond leg pre-flight test (Phase 1): the manager UI gates the "Test
    // leg" button on this. Emits zero packets, never touches live traffic.
    caps.push("bond-leg-test");
    // Bond leg active capacity probe + peer responder (Phase 2): gates the
    // "Measure capacity" flow. Idle-gated + bounded + isolated — see
    // engine::bond_leg_probe + docs/leg-bandwidth-test.md.
    caps.push("bond-leg-capacity");
    caps.push("bond-probe-responder");
    // A native-UDP relay tunnel or relayed bond leg with two relays follows
    // its peer to whichever relay both reach, and fails back to the primary
    // with it, reading the liveness a relay after v0.20.0 adds to its Acks
    // (`tunnel::native_meet`). An edge without this bit moves only when its
    // relay stops answering, or on any refused datagram, and never back, so
    // a pair with one such edge can split. Advertised for the vintage: the
    // rule is compiled in on every build. The manager's tunnel modal reads
    // it, with the relays' `udp-peer-liveness`, to say when a tunnel's backup
    // works the old way.
    caps.push("native-relay-meet");
    // Media-player operator control (Phase 3b). Now default-on, so advertise
    // unless the node-wide `BILBYCAST_MEDIA_PLAYER_CONTROLLER=0` escape hatch
    // disables it (passing `None` = "no per-input override" resolves to the
    // node default). A specific input can still be pinned to the legacy loop
    // via `operator_control: false`, in which case the edge answers
    // `media_player_control_unavailable` for that flow.
    if crate::engine::input_media_player::controller::controller_enabled(None) {
        caps.push("media-player-control-v1");
    }
    // Audio-only playout (Phase 7, §12): a no-video MP4/MOV or TS plays as an
    // audio-only TS (PCR carried on the audio PID). This is a media *layout*
    // the edge's existing MP4/TS paths now handle, not a new source kind, so
    // it is advertised unconditionally. The `generate_black` layout policy
    // (synthesised video for receivers that require it) is a later addition.
    caps.push("media-player-audio-only-v1");
    if cfg!(feature = "replay") {
        // Replay-server: continuous flow recording + clip-based playback.
        // The manager UI gates the Replay tab on the presence of this string.
        caps.push("replay");
        // Phase 2 — Replay v2 surface: pre-buffer / ring-buffer recording,
        // variable-speed playback (0.1×–1.0×) with PCR/PTS rewrite, frame
        // step, multi-cam sync (start_at_unix_ms anchor), per-flow stall
        // alarms. Manager UI checks for `replay-v2` before exposing the
        // speed slider / step buttons / pre-buffer field / sync-group tab,
        // so a Phase 1 edge keeps the Phase 1 surface unchanged.
        caps.push("replay-v2");
        // Stage 2 of the replay UX plan — filmstrip thumbnails on disk
        // for the manager `/replay` scrubber strip. UI checks for this
        // before showing the filmstrip-cadence field on the flow form
        // and before fetching `…/replay/filmstrip` on the timeline.
        caps.push("replay-filmstrip");
        // MP4 export — TS→fMP4 remuxer for the Recordings library
        // download surface. UI uses this to light up the ⬇ MP4 button
        // alongside ⬇ TS. H.264+AAC only; HEVC / non-AAC streams
        // surface `replay_export_format_unsupported`.
        caps.push("replay_export_mp4");
    }
    // DVR clip export — this binary runs the clip poller, so a DVR session
    // pointed at it will actually have its marks cut.
    //
    // Advertised for the vintage, not for a feature flag: `engine::cmaf::clips`
    // is compiled in unconditionally, and an edge that predates it simply never
    // polls, so every mark a viewer makes stays pending on the relay for the
    // life of the session while the node streams perfectly. That failure is
    // indistinguishable from success from every surface an operator looks at,
    // which is exactly the shape the capability rule exists for.
    //
    // It says "clips will be cut", not "cut to the frame". Frame-exact cutting
    // additionally needs the `replay` recorder (above) plus an encoder; without
    // them the exporter still answers, on segment boundaries.
    caps.push("clip-export");
    if cfg!(any(
        feature = "video-encoder-x264",
        feature = "video-encoder-x265",
        feature = "video-encoder-nvenc",
        feature = "video-encoder-qsv",
        feature = "video-encoder-rkmpp"
    )) {
        caps.push("video-encode");
    }
    if cfg!(feature = "video-encoder-x264") {
        caps.push("video-encoder-x264");
    }
    if cfg!(feature = "video-encoder-x265") {
        caps.push("video-encoder-x265");
    }
    if cfg!(feature = "video-encoder-nvenc") {
        caps.push("video-encoder-nvenc");
    }
    if cfg!(feature = "video-encoder-qsv") {
        caps.push("video-encoder-qsv");
    }
    if cfg!(feature = "video-encoder-vaapi") {
        caps.push("video-encoder-vaapi");
    }
    if cfg!(feature = "video-encoder-rkmpp") {
        caps.push("video-encoder-rkmpp");
    }
    // HW decoder capability strings — used by both the display output
    // and the transcode input-decode path. Advertised when the matching
    // `video-decoder-*` Cargo feature is on AND the runtime probe found
    // at least one decoder in that family usable. The manager UI reads
    // these to populate the "HW Decoder" dropdown on transcode flow
    // outputs (separate from the display-output decoder dropdown which
    // keys off the legacy `display-*` strings emitted below).
    if cfg!(feature = "video-decoder-nvdec")
        && let Some(c) = crate::engine::hardware_probe::static_capabilities()
            && (c.hw_decoders.h264_nvenc || c.hw_decoders.hevc_nvenc) {
                caps.push("video-decoder-nvdec");
            }
    if cfg!(feature = "video-decoder-qsv")
        && let Some(c) = crate::engine::hardware_probe::static_capabilities()
            && (c.hw_decoders.h264_qsv || c.hw_decoders.hevc_qsv) {
                caps.push("video-decoder-qsv");
            }
    if cfg!(feature = "video-decoder-vaapi")
        && let Some(c) = crate::engine::hardware_probe::static_capabilities()
            && (c.hw_decoders.h264_vaapi || c.hw_decoders.hevc_vaapi) {
                caps.push("video-decoder-vaapi");
            }
    if cfg!(feature = "video-decoder-rkmpp")
        && let Some(c) = crate::engine::hardware_probe::static_capabilities()
            && (c.hw_decoders.h264_rkmpp || c.hw_decoders.hevc_rkmpp) {
                caps.push("video-decoder-rkmpp");
            }
    if cfg!(feature = "fdk-aac") {
        caps.push("fdk-aac");
    }
    if cfg!(feature = "media-codecs") {
        caps.push("media-codecs");
    }
    if cfg!(feature = "webrtc") {
        caps.push("webrtc");
    }
    if cfg!(feature = "tls") {
        caps.push("tls");
    }
    // Mosaic compositor (multiviewer stream head). Advertised only when the
    // `multiviewer` feature is compiled in **and** a video encoder is, because
    // a wall that cannot encode its canvas has nothing to publish — the flow
    // bus carries MPEG-TS, so a composite reaches an output by being encoded
    // and muxed, never by being handed over.
    //
    // Gating on both is what stops the manager offering a wall on a node that
    // would refuse it at start. An edge advertising the bit can run one; an
    // edge without it hides the surface entirely, which is the same contract
    // `display` and `sdi-decklink` follow.
    #[cfg(feature = "multiviewer")]
    {
        if crate::engine::input_test_pattern::select_video_backend().is_some() {
            caps.push("mv-compositor");
        }
    }
    // Local-display output. Advertised only when (a) the `display`
    // Cargo feature is on, AND (b) the host actually has at least one
    // KMS connector enumerated (so headless build servers don't see
    // the option in the manager UI).
    #[cfg(all(feature = "display", target_os = "linux"))]
    {
        if !crate::display::cached_displays().is_empty() {
            caps.push("display");

            // Per-backend HW-decode capabilities for the display output
            // are advertised via the `video-decoder-{nvdec,qsv,vaapi}`
            // strings pushed earlier — those decoders are shared
            // between transcode and the display output, so the manager
            // UI keys the display "Video Decoder" dropdown off the
            // same capability strings as the transcode resolver.
        }
    }
    // Native SDI capture + playout via Blackmagic DeckLink. Advertised only
    // when the feature is compiled in, the boot probe reached the SDK (Desktop
    // Video installed), and a card is present *now* — the device list comes
    // from the status poller, so it tracks hot-plug in both directions rather
    // than freezing whatever was true at boot. A host with no card therefore
    // never offers SDI in the manager UI, and one that gains a card starts
    // offering it within a poll interval without a restart — unless it runs
    // under the packaged systemd unit, whose `DeviceAllow=` path rules resolve
    // when the service starts, so device nodes created after that stay denied
    // (and enumerate nothing) until a restart.
    #[cfg(feature = "sdi-decklink")]
    {
        if crate::engine::decklink::domain::probe_succeeded()
            && !crate::engine::decklink::status::cached().is_empty()
        {
            caps.push("sdi-decklink");
        }
    }
    // Kernel-paced wire emission via SO_TXTIME — gates the per-output
    // `wire_pacing` config knob on ST 2110-20 / -23 outputs in the
    // manager UI. Linux ≥ 4.19 typically advertises; non-Linux + older
    // kernels don't. Note: capability says the kernel ACCEPTS SO_TXTIME
    // — operator-side ETF qdisc setup is still required for actual
    // pacing (see packaging/setup-etf-qdisc.sh).
    if let Some(c) = crate::engine::hardware_probe::static_capabilities()
        && c.wire_pacing_txtime {
            caps.push("wire_pacing_txtime");
        }
    // System-clock discipline indicator. Advertised only when the adjtimex
    // read succeeds (Linux + syscall permitted). Manager UI gates the "Clock
    // Sync" card on this so non-Linux / seccomp-blocked / older edges hide
    // the surface cleanly. Reflects whether the wallclock master's
    // underlying CLOCK_MONOTONIC is disciplined or free-running.
    if crate::util::clock_sync::probe().is_some() {
        caps.push("clock-sync");
    }
    // MXL (Media eXchange Layer) — advertised per-essence only when the
    // `mxl` Cargo feature is on AND the boot probe successfully dlopen'd
    // libmxl.so. Manager UI keys MXL option dropdowns off these bits.
    // Three per-essence bits parallel the ST 2110-20/-30/-40 pattern so
    // future per-essence build slicing stays clean.
    #[cfg(feature = "mxl")]
    {
        if crate::engine::mxl::domain::probe_succeeded() {
            caps.push("mxl-video");
            caps.push("mxl-audio");
            caps.push("mxl-anc");
        }
    }
    caps
}

/// Save the credentials the manager issued at registration, in the running
/// config and in `secrets.json` / `config.json`, and close the setup wizard.
///
/// `secrets.json` decides, as it does for [`save_node_secret`]: it is written
/// first and on its own, and it carries the node ID with the secret
/// (`SecretsConfig::manager_node_id`), so once it lands a restart
/// authenticates whatever `config.json` then does. The node ID used to live in
/// `config.json` alone, written by the same two-file save: a `config.json`
/// that could not be written — a full disk fails the bigger file alone — left
/// a restart with the issued secret, no node ID to present it with, and a
/// spent registration token.
///
/// Unlike a rotation there is nothing to refuse: the manager spent the token
/// and stored the secret before it answered. So the running config takes the
/// credentials whatever the files do, and the next save that succeeds writes
/// them. A `secrets.json` that cannot take them is reported, since until then
/// a restart presents the spent token; a `config.json` that cannot be
/// rewritten is only logged. It still has the setup wizard open, but a
/// restart reads the closure from `secrets.json` too: that `config.json` does
/// not hold the node ID the secret was issued for
/// (`SecretsConfig::registered_since`).
async fn persist_credentials(
    app_config: &Arc<RwLock<AppConfig>>,
    config_path: &Path,
    secrets_path: &Path,
    node_id: &str,
    node_secret: &str,
    events: &super::events::EventSender,
) {
    let mut cfg = app_config.write().await;
    if let Some(ref mut mgr) = cfg.manager {
        mgr.registration_token = None;
        mgr.node_id = Some(node_id.to_string());
        mgr.node_secret = Some(node_secret.to_string());
    }
    // Node is now provisioned — close the setup wizard so /setup stops
    // accepting reconfiguration. Idempotent on reconnect.
    if cfg.setup_enabled {
        cfg.setup_enabled = false;
        // Clear the one-shot setup-wizard bearer token: the secret should not
        // outlive its purpose. /setup is already gated on setup_enabled, so
        // this is forensic hygiene rather than additional access control.
        cfg.setup_token = None;
        tracing::info!(
            "Setup wizard disabled and one-shot token cleared after successful manager registration"
        );
    }
    if let Err(e) = save_split_secrets_async(secrets_path.to_path_buf(), cfg.clone()).await {
        tracing::warn!(
            "Failed to save the credentials the manager issued to {}: {e}; until a later save \
             succeeds, a restart presents the spent registration token",
            secrets_path.display()
        );
        emit_credentials_not_saved(events, "registration", &e.to_string());
        return;
    }
    tracing::info!("Manager credentials saved (node_secret → {})", secrets_path.display());
    if let Err(e) = save_split_config_async(config_path.to_path_buf(), cfg.clone()).await {
        tracing::warn!(
            "The credentials the manager issued are saved to {}, but {} could not be rewritten: {e}",
            secrets_path.display(),
            config_path.display()
        );
    }
}

/// Save `node_secret` as the secret this node presents, with the node ID it
/// belongs to, in the running config and in `config.json` / `secrets.json`.
///
/// `Ok` and `Err` say what `secrets.json` holds, because that file alone
/// decides which secret a restart presents. It is written first and on its
/// own, from a copy: `Err` means it could not be written and is as it was,
/// and so is the running config. Once it holds the secret the running config
/// takes it too, whatever `config.json` then does — a two-file save that
/// failed at `config.json` used to be reported as nothing saved, with the
/// new secret already in `secrets.json`, so a rotation was refused and the
/// next restart presented the secret the manager had been told to discard.
/// A `config.json` that cannot be rewritten is only logged: it holds the
/// node ID, which a rotation does not change, and none of the secrets.
/// The registration token goes: a node presenting a secret has spent it.
///
/// Only ever writes a secret, never clears one, so it also puts back a
/// `node_secret` the running config has lost — as a `PUT /api/v1/config` of
/// the masked `GET` body used to lose it.
async fn save_node_secret(
    app_config: &Arc<RwLock<AppConfig>>,
    config_path: &Path,
    secrets_path: &Path,
    node_id: &str,
    node_secret: &str,
) -> Result<(), String> {
    let mut cfg = app_config.write().await;
    let mut next = cfg.clone();
    let mgr = next
        .manager
        .as_mut()
        .ok_or_else(|| "the running config has no manager section to save it in".to_string())?;
    mgr.node_id = Some(node_id.to_string());
    mgr.node_secret = Some(node_secret.to_string());
    mgr.registration_token = None;
    save_split_secrets_async(secrets_path.to_path_buf(), next.clone())
        .await
        .map_err(|e| e.to_string())?;
    *cfg = next;
    if let Err(e) = save_split_config_async(config_path.to_path_buf(), cfg.clone()).await {
        tracing::warn!(
            "The node secret is saved to {}, but {} could not be rewritten: {e}",
            secrets_path.display(),
            config_path.display()
        );
    }
    Ok(())
}

/// The node's credentials could not be written to disk. `during` names what
/// was being saved; the message is constant so the manager coalesces repeats.
fn emit_credentials_not_saved(events: &super::events::EventSender, during: &str, reason: &str) {
    events.emit_with_details(
        EventSeverity::Warning,
        category::MANAGER,
        "Node credentials could not be saved",
        None,
        serde_json::json!({
            "error_code": "manager_credentials_not_saved",
            "during": during,
            "reason": reason,
        }),
    );
}

/// `rotate_secret`: save the manager's new secret for this node, answer, and
/// present it from the next authentication.
///
/// The order is save, answer, adopt — bilbycast-relay's, for the same
/// reasons. A secret the edge could not write to `secrets.json` is refused
/// (`success: false`, `config_persist_failed`): the manager keeps the old
/// one, and the edge goes on presenting it, as `secrets.json` does.
/// Acknowledging it instead would have the manager store a secret a restart
/// does not present, and the node would be locked out at its next restart.
/// One `secrets.json` took is acknowledged even when `config.json` could not
/// be rewritten — see [`save_node_secret`].
///
/// Which secret goes first afterwards depends on whether the answer left —
/// see [`LinkCredentials::rotating`]. When it never did, the manager cannot
/// have read it, so the files go straight back to the secret the edge
/// presents first: the session that failed may stay down a while (a manager
/// outage, say), and a restart in that time must not present a secret the
/// manager never stored.
///
/// Handled here, beside the credentials, rather than in `execute_command`:
/// it is the one command whose outcome changes what the reconnect loop
/// presents.
async fn rotate_node_secret(
    command_id: &str,
    action: &serde_json::Value,
    creds: &SharedCredentials,
    app_config: &Arc<RwLock<AppConfig>>,
    config_path: &Path,
    secrets_path: &Path,
    events: &super::events::EventSender,
    out_tx: &mpsc::Sender<Outbound>,
) {
    let saved: Result<String, CommandError> = match action["new_secret"].as_str() {
        None => Err("Missing new_secret in rotate_secret command".into()),
        Some("") => Err("Empty new_secret in rotate_secret command".into()),
        Some(new_secret) => {
            tracing::info!("Manager command: rotate_secret — updating node authentication secret");
            let node_id = lock_credentials(creds).config.node_id.clone();
            match node_id {
                None => Err("This node has not registered, so it has no secret to rotate".into()),
                Some(node_id) => {
                    match save_node_secret(app_config, config_path, secrets_path, &node_id, new_secret).await {
                        Ok(()) => Ok(new_secret.to_string()),
                        Err(e) => {
                            tracing::warn!("Failed to persist rotated secret: {e}");
                            emit_credentials_not_saved(events, "rotate_secret", &e);
                            Err(CommandError::with_code(
                                format!("The edge could not save the new secret, so it keeps its current one: {e}"),
                                "config_persist_failed",
                            ))
                        }
                    }
                }
            }
        }
    };

    let mut payload = serde_json::json!({
        "command_id": command_id,
        "success": saved.is_ok(),
    });
    if let Err(e) = &saved {
        payload["error"] = serde_json::Value::String(e.message.clone());
        if let Some(code) = &e.code {
            payload["error_code"] = serde_json::Value::String(code.clone());
        }
    }
    let ack = serde_json::json!({
        "type": "command_ack",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "payload": payload
    });
    let Ok(json) = serde_json::to_string(&ack) else {
        return;
    };
    let Ok(new_secret) = saved else {
        let _ = out_tx.send(json.into()).await;
        return;
    };

    // A candidate before the answer is even queued, so a reconnect that
    // starts before this handler hears back still reaches it.
    lock_credentials(creds).rotating(new_secret.clone());
    let (written_tx, written_rx) = oneshot::channel();
    let _ = out_tx.send(Outbound { json, written: Some(written_tx) }).await;
    // An answer the session never wrote — it ended first, or the send to it
    // failed — drops the sender unused.
    if written_rx.await.is_ok() {
        lock_credentials(creds).rotation_acknowledged(&new_secret);
        tracing::info!("Node secret rotated and persisted; the next authentication presents it");
        // Surface a manager-visible confirmation so the UI can show the
        // rotation actually landed on disk.
        events.emit(
            EventSeverity::Info,
            category::MANAGER,
            "Node authentication secret rotated and persisted",
        );
    } else {
        tracing::warn!(
            "Node secret rotated and persisted, but the acknowledgement did not reach the manager; \
             the edge keeps presenting the previous secret first"
        );
        let presented = {
            let held = lock_credentials(creds);
            (held.config.node_id.clone(), held.config.node_secret.clone())
        };
        if let (Some(node_id), Some(node_secret)) = presented
            && let Err(e) = save_node_secret(app_config, config_path, secrets_path, &node_id, &node_secret).await
        {
            tracing::warn!(
                "Failed to put the previous node secret back on disk: {e}; a restart before the next \
                 authentication would present one the manager does not hold"
            );
            emit_credentials_not_saved(events, "rotation_rollback", &e);
        }
    }
}

/// Scan every flow's thumbnail accumulators (flow-level + per-input) and
/// push any JPEG whose generation counter has advanced since the last send.
/// Each write goes through `send_bounded`, and its `Err` ends the session —
/// the same as the stats / health / event send sites.
///
/// The flows and their per-input accumulators are copied out of the stats
/// maps before anything is written. Iterating a `DashMap` holds a read guard
/// on each shard it visits, and a write can wait up to `WRITE_STALL_LIMIT`
/// for a manager that has stopped reading: held across that wait, the guard
/// blocks every writer to the shard — a flow starting or stopping registers
/// and unregisters there — and blocks its thread, not just its task.
async fn send_pending_thumbnails<S>(
    flow_manager: &Arc<FlowManager>,
    thumbnail_generations: &mut HashMap<String, u64>,
    ws_write: &mut futures_util::stream::SplitSink<S, Message>,
) -> Result<(), SessionEnd>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    use base64::Engine;
    let flows: Vec<_> = flow_manager
        .stats()
        .flow_stats
        .iter()
        .map(|entry| (entry.key().clone(), entry.value().clone()))
        .collect();
    for (flow_id, acc) in flows {
        // Flow-level thumbnail (what outputs are sending).
        if let Some(thumb_acc) = acc.thumbnail.get() {
            let thumb_gen = thumb_acc.generation.load(std::sync::atomic::Ordering::Relaxed);
            let gen_key = format!("flow:{flow_id}");
            let prev = thumbnail_generations.get(&gen_key).copied().unwrap_or(0);
            // `!=` not `>` — on flow stop+start the accumulator is rebuilt
            // with `generation = 0`, so a freshly-captured `gen = 1` is
            // *less than* the stale `prev` from the previous flow lifetime.
            // Using `>` silently gated every push until the new generation
            // overtook the old (~7 min for a flow that ran ~7 min). `!=`
            // catches both forward progress and the reset-to-zero case.
            if thumb_gen != prev && thumb_gen != 0 {
                let jpeg_clone = thumb_acc.latest_jpeg.lock().unwrap()
                    .as_ref()
                    .map(|(jpeg, _)| jpeg.clone());
                if let Some(jpeg) = jpeg_clone {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                    let envelope = serde_json::json!({
                        "type": "thumbnail",
                        "timestamp": chrono::Utc::now().to_rfc3339(),
                        "payload": {
                            "flow_id": flow_id,
                            "data": b64,
                            "width": 320,
                            "height": 180
                        }
                    });
                    if let Ok(json) = serde_json::to_string(&envelope) {
                        send_bounded(ws_write, Message::Text(json.into())).await?;
                    }
                    thumbnail_generations.insert(gen_key, thumb_gen);
                }
            }
        }

        // Per-input thumbnails (what each source is receiving).
        let inputs: Vec<_> = acc
            .per_input_thumbnails
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().clone()))
            .collect();
        for (input_id, thumb_acc) in inputs {
            let thumb_gen = thumb_acc.generation.load(std::sync::atomic::Ordering::Relaxed);
            let gen_key = format!("input:{flow_id}:{input_id}");
            let prev = thumbnail_generations.get(&gen_key).copied().unwrap_or(0);
            // See the flow-level note above — same reset-on-restart trap.
            if thumb_gen != prev && thumb_gen != 0 {
                let jpeg_clone = thumb_acc.latest_jpeg.lock().unwrap()
                    .as_ref()
                    .map(|(jpeg, _)| jpeg.clone());
                if let Some(jpeg) = jpeg_clone {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                    let envelope = serde_json::json!({
                        "type": "thumbnail",
                        "timestamp": chrono::Utc::now().to_rfc3339(),
                        "payload": {
                            "flow_id": flow_id,
                            "input_id": input_id,
                            "data": b64,
                            "width": 320,
                            "height": 180
                        }
                    });
                    if let Ok(json) = serde_json::to_string(&envelope) {
                        send_bounded(ws_write, Message::Text(json.into())).await?;
                    }
                    thumbnail_generations.insert(gen_key, thumb_gen);
                }
            }
        }
    }
    Ok(())
}

/// Magic byte prefixing every manager→edge binary WS frame (sanity guard so a
/// stray binary frame from a buggy/old peer is rejected loudly, not misparsed).
const BINARY_FRAME_MAGIC: u8 = 0xBC;
/// Binary frame kind: a single media-library upload chunk.
const BINARY_FRAME_KIND_MEDIA_CHUNK: u8 = 0x01;

/// Handle a binary WS frame from the manager. The only binary frame defined
/// today is a media-upload chunk, framed as:
///
/// ```text
/// [0]        magic   = 0xBC
/// [1]        kind    = 0x01 (media upload chunk)
/// [2..6]     header_len: u32 big-endian
/// [6..6+L]   header JSON: { command_id, name, chunk_index, total_chunks, total_bytes }
/// [6+L..]    raw chunk bytes (no base64)
/// ```
///
/// A structurally unparseable / unknown-kind frame raises a Warning event (the
/// compatibility alarm) and is dropped — there is no `command_id` to ack
/// against, so the manager's per-chunk timeout surfaces the failure. A frame
/// that parses but whose write fails replies with a `command_ack`
/// `success: false` so the manager fails fast instead of waiting out the
/// timeout. Reply rides `out_tx` (single-owner writer rule).
async fn handle_manager_binary(
    frame: &[u8],
    tunnel_manager: &Arc<TunnelManager>,
    out_tx: &mpsc::Sender<Outbound>,
) {
    let alarm = |msg: String| {
        tracing::warn!("{msg}");
        tunnel_manager
            .event_sender()
            .emit(EventSeverity::Warning, category::MANAGER, msg);
    };

    if frame.len() < 6 {
        alarm(format!(
            "manager binary frame too short ({} bytes, need ≥ 6)",
            frame.len()
        ));
        return;
    }
    if frame[0] != BINARY_FRAME_MAGIC {
        alarm(format!(
            "manager binary frame bad magic 0x{:02x} (expected 0x{BINARY_FRAME_MAGIC:02x})",
            frame[0]
        ));
        return;
    }
    if frame[1] != BINARY_FRAME_KIND_MEDIA_CHUNK {
        alarm(format!(
            "manager binary frame unknown kind 0x{:02x} — edge cannot handle it (upgrade mismatch?)",
            frame[1]
        ));
        return;
    }
    let header_len = u32::from_be_bytes([frame[2], frame[3], frame[4], frame[5]]) as usize;
    let header_end = 6usize.saturating_add(header_len);
    if header_end > frame.len() {
        alarm(format!(
            "manager binary frame header_len {header_len} exceeds frame size {}",
            frame.len()
        ));
        return;
    }
    let header: serde_json::Value = match serde_json::from_slice(&frame[6..header_end]) {
        Ok(h) => h,
        Err(e) => {
            alarm(format!("manager binary frame header is not valid JSON: {e}"));
            return;
        }
    };
    let command_id = header["command_id"].as_str().unwrap_or("").to_string();
    if command_id.is_empty() {
        alarm("manager binary frame header missing 'command_id'".to_string());
        return;
    }
    let payload = &frame[header_end..];

    // Past this point we have a command_id, so any failure acks success:false
    // (fail fast) rather than letting the manager time out.
    let result = apply_binary_media_chunk(&header, payload).await;

    let mut ack_payload = serde_json::json!({
        "command_id": command_id,
        "success": result.is_ok(),
    });
    match result {
        Ok(data) => {
            ack_payload["data"] = data;
        }
        Err(e) => {
            ack_payload["error"] = serde_json::Value::String(e);
        }
    }
    let ack = serde_json::json!({
        "type": "command_ack",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "payload": ack_payload,
    });
    if let Ok(json) = serde_json::to_string(&ack) {
        let _ = out_tx.send(json.into()).await;
    }
}

/// Parse the media-upload header fields and apply the raw chunk to the library.
/// Returns the serialised `UploadProgress` for the ack's `data` field.
async fn apply_binary_media_chunk(
    header: &serde_json::Value,
    payload: &[u8],
) -> Result<serde_json::Value, String> {
    let name = header["name"]
        .as_str()
        .ok_or("binary upload: missing 'name'")?;
    let chunk_index = header["chunk_index"]
        .as_u64()
        .ok_or("binary upload: missing or invalid 'chunk_index'")? as u32;
    let total_chunks = header["total_chunks"]
        .as_u64()
        .ok_or("binary upload: missing or invalid 'total_chunks'")? as u32;
    let total_bytes = header["total_bytes"]
        .as_u64()
        .ok_or("binary upload: missing or invalid 'total_bytes'")?;
    let progress = crate::media::global()
        .apply_chunk_raw(name, chunk_index, total_chunks, total_bytes, payload)
        .await
        .map_err(|e| format!("binary upload failed: {e}"))?;
    Ok(serde_json::to_value(&progress).unwrap_or_default())
}

/// Handle a message from the manager.
///
/// Replies are queued onto `out_tx` rather than written to the socket
/// directly so this function can run on a `tokio::spawn`ed task — keeping
/// long-running commands (media-chunk upload, update_config, transcoder
/// bring-up) off the WS receive loop. The main loop drains `out_tx` and
/// is the single owner of the underlying socket writer.
async fn handle_manager_message(
    text: &str,
    flow_manager: &Arc<FlowManager>,
    tunnel_manager: &Arc<TunnelManager>,
    app_config: &Arc<RwLock<AppConfig>>,
    config_path: &Path,
    secrets_path: &Path,
    webrtc_sessions: &WebrtcRegistry,
    creds: &SharedCredentials,
    out_tx: &mpsc::Sender<Outbound>,
) {
    let envelope: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Invalid message from manager: {e}");
            return;
        }
    };

    let msg_type = envelope["type"].as_str().unwrap_or("");
    let payload = &envelope["payload"];

    match msg_type {
        "ping" => {
            let pong = serde_json::json!({
                "type": "pong",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "payload": null
            });
            if let Ok(json) = serde_json::to_string(&pong) {
                let _ = out_tx.send(json.into()).await;
            }
        }
        "command" => {
            let command_id = payload["command_id"].as_str().unwrap_or("unknown");
            let action = &payload["action"];
            let action_type = action["type"].as_str().unwrap_or("");

            // Handle get_config specially — it sends a config_response, not a command_ack
            if action_type == "get_config" {
                tracing::info!("Manager command: get_config");
                let cfg = app_config.read().await;
                // Strip infrastructure secrets (node credentials, TLS, tunnel keys)
                // before sending — flow parameters are preserved for UI visibility
                let mut safe_cfg = (*cfg).clone();
                safe_cfg.strip_secrets();
                let config_json = serde_json::to_value(&safe_cfg).unwrap_or_default();
                let response = serde_json::json!({
                    "type": "config_response",
                    "timestamp": chrono::Utc::now().to_rfc3339(),
                    "payload": config_json
                });
                if let Ok(json) = serde_json::to_string(&response) {
                    let _ = out_tx.send(json.into()).await;
                }
                return;
            }

            if action_type == "rotate_secret" {
                rotate_node_secret(
                    command_id, action, creds, app_config, config_path, secrets_path,
                    tunnel_manager.event_sender(), out_tx,
                )
                .await;
                return;
            }

            let result = execute_command(
                action_type, action, flow_manager, tunnel_manager,
                app_config, config_path, secrets_path, webrtc_sessions,
            )
            .await;

            let mut payload = serde_json::json!({
                "command_id": command_id,
                "success": result.is_ok(),
            });
            match &result {
                Ok(Some(data)) => { payload["data"] = data.clone(); }
                Err(e) => {
                    payload["error"] = serde_json::Value::String(e.message.clone());
                    if let Some(code) = &e.code {
                        payload["error_code"] = serde_json::Value::String(code.clone());
                    }
                }
                _ => {}
            }
            let ack = serde_json::json!({
                "type": "command_ack",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "payload": payload
            });
            if let Ok(json) = serde_json::to_string(&ack) {
                let _ = out_tx.send(json.into()).await;
            }
        }
        "register_ack" => {
            // Handled during initial auth handshake; ignore if received later
            tracing::debug!("Late register_ack received, ignoring");
        }
        _ => {
            tracing::debug!("Unknown message type from manager: {msg_type}");
        }
    }
}

/// Maximum window we wait after a flow spawn for the runtime input/output
/// bind to either succeed (no event) or surface a Critical event with a
/// known `error_code`. 600ms is enough for a UDP/TCP bind to complete on a
/// healthy host but short enough that the manager doesn't perceive the
/// command as hanging when no failure occurs.
const FIRST_BIND_WAIT: Duration = Duration::from_millis(600);
/// Polling interval inside the wait window. 60ms gives ~10 polls per window.
const FIRST_BIND_POLL: Duration = Duration::from_millis(60);

/// Poll the in-process recent-event tracker for a Critical port_conflict /
/// bind_failed event scoped to `flow_id` that occurred at or after
/// `spawn_started_at`. Returns the corresponding [`CommandError`] if one is
/// found within [`FIRST_BIND_WAIT`].
async fn wait_for_first_bind_failure(
    events: &super::events::EventSender,
    flow_id: &str,
    spawn_started_at: std::time::Instant,
) -> Option<CommandError> {
    poll_for_bind_failure(spawn_started_at, || {
        events.take_recent_bind_failure_for_flow(flow_id, spawn_started_at)
    })
    .await
}

/// [`wait_for_first_bind_failure`] for one input of `flow_id`: only a bind
/// failure `input_id` raised itself counts. Another member's — a standby
/// whose port something else holds, say — says nothing about this input.
async fn wait_for_input_bind_failure(
    events: &super::events::EventSender,
    flow_id: &str,
    input_id: &str,
    spawn_started_at: std::time::Instant,
) -> Option<CommandError> {
    poll_for_bind_failure(spawn_started_at, || {
        events.take_recent_bind_failure_for_input(flow_id, input_id, spawn_started_at)
    })
    .await
}

/// The polling loop behind both waits; `take` reads the tracker's bind
/// failures in the caller's scope. Only those are surfaced on the ack —
/// other critical events (codec init failure, an RTSP input's unplayable
/// URL, etc.) ride through the generic flow error path, and the tracker
/// keeps them apart so they cannot stand in for a bind failure either
/// ([`super::events::surfaces_as_bind_failure`]).
async fn poll_for_bind_failure(
    spawn_started_at: std::time::Instant,
    mut take: impl FnMut() -> Option<super::events::RecentCritical>,
) -> Option<CommandError> {
    let deadline = spawn_started_at + FIRST_BIND_WAIT;
    loop {
        if let Some(critical) = take() {
            let code = critical.error_code.unwrap_or_else(|| "bind_failed".to_string());
            return Some(CommandError::with_code(critical.event.message.clone(), code));
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(FIRST_BIND_POLL).await;
    }
}

/// Structured failure returned to the manager via `command_ack`. Old managers
/// ignore the optional `code`; new managers (>=0.25.x) read it as a stable
/// machine identifier (`"port_conflict"`, `"validation_error"`, etc.) so the
/// UI can render targeted error messages.
#[derive(Debug, Clone)]
pub(crate) struct CommandError {
    pub message: String,
    pub code: Option<String>,
}

impl CommandError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None }
    }
    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self { message: message.into(), code: Some(code.into()) }
    }

    /// Inspect a configuration validation error and pick the right code.
    /// Validation messages with the prefix "Port conflict:" come from
    /// `validate_port_conflicts` and map to the `port_conflict` code so the
    /// manager UI can highlight the offending field. Everything else falls
    /// back to `validation_error`.
    pub fn from_validation(prefix: &str, e: impl std::fmt::Display) -> Self {
        let inner = format!("{e}");
        let code = if inner.starts_with("Port conflict:") {
            "port_conflict"
        } else {
            "validation_error"
        };
        Self::with_code(format!("{prefix}: {inner}"), code)
    }
}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        Self::new(message.to_string())
    }
}

/// Start `resolved` and see the edited input's bind through, so `Ok` means
/// the flow is running with `input_id` up: create the runtime, register its
/// WHIP/WHEP channels, and wait out [`FIRST_BIND_WAIT`] for the
/// `port_conflict` / `bind_failed` a listener only reports after the spawn
/// has returned. Only `input_id`'s own bind failure counts. Another
/// member's is a fault the flow already had — a standby whose port
/// something else holds fails on every start — so the flow runs with it, as
/// it did before the edit. A flow on which the edited input failed to bind
/// is torn down again before the error is returned.
async fn start_flow_awaiting_input_bind(
    flow_manager: &Arc<FlowManager>,
    resolved: ResolvedFlow,
    input_id: &str,
    _webrtc_sessions: &WebrtcRegistry,
) -> Result<(), CommandError> {
    let flow_id = resolved.config.id.clone();
    let spawn_started_at = Instant::now();
    let _runtime = flow_manager
        .create_flow(resolved)
        .await
        .map_err(|e| CommandError::new(e.to_string()))?;
    #[cfg(feature = "webrtc")]
    register_whip_if_needed(_webrtc_sessions, &_runtime);
    #[cfg(feature = "webrtc")]
    register_whep_if_needed(_webrtc_sessions, &_runtime);
    if let Some(err) = wait_for_input_bind_failure(
        flow_manager.event_sender(),
        &flow_id,
        input_id,
        spawn_started_at,
    )
    .await
    {
        let _ = flow_manager.destroy_flow(&flow_id).await;
        return Err(err);
    }
    Ok(())
}

/// Rebuild the running `flow` after an input edit replaced one of its
/// members. `cfg.inputs[idx]` already holds the edit; `previous` is the
/// definition the flow is running on. Shared by the `update_input` command
/// and `PUT /api/v1/inputs/{input_id}`.
///
/// `Ok` only when the flow is running on the edit, the edited input's bind
/// window included. While flow starts are gated (`gate_flows` with
/// resources critical) the flow is not touched: `cfg` goes back to
/// `previous` and the edit is refused with `input_resource_critical`. A flow
/// that will not come up on the edit is put back on `previous` — in `cfg`
/// too, so the refused edit is never persisted — and the edit is refused
/// with `input_update_flow_restart_failed`. If the flow cannot be started on
/// `previous` either, it is down and the error is
/// `input_update_rollback_failed`, the only one that leaves the flow down;
/// `cfg` keeps `previous`, the definition it last ran on. Before this a
/// failed rebuild was logged, the edit persisted and the command acked
/// success with the flow off air — which the manager, and its assistant's
/// plan executor, took as applied.
pub(crate) async fn restart_flow_for_input_update(
    flow_manager: &Arc<FlowManager>,
    cfg: &mut AppConfig,
    flow: &FlowConfig,
    idx: usize,
    previous: InputDefinition,
    webrtc_sessions: &WebrtcRegistry,
) -> Result<(), CommandError> {
    let flow_id = flow.id.as_str();
    let input_id = previous.id.clone();
    // Checked before anything is stopped. Every start is refused while the
    // gate is shut, the rollback's included, so stopping the flow to apply
    // the edit would leave it down.
    if flow_manager.flow_starts_gated() {
        cfg.inputs[idx] = previous;
        flow_manager.event_sender().emit_flow_with_details(
            EventSeverity::Warning,
            category::SYSTEM_RESOURCES,
            format!(
                "Update of input '{input_id}' blocked: it restarts flow '{flow_id}', and flow \
                 starts are gated while system resources are critical"
            ),
            flow_id,
            serde_json::json!({
                "error_code": "input_resource_critical",
                "flow_id": flow_id,
                "input_id": input_id,
            }),
        );
        return Err(CommandError::with_code(
            format!(
                "Input '{input_id}' was not updated: applying it restarts flow '{flow_id}', and \
                 flow starts are blocked while system resources are critical. The flow is \
                 running on the previous definition, which is kept."
            ),
            "input_resource_critical",
        ));
    }
    // Resolved before anything is stopped too: a rebuild that cannot even be
    // resolved leaves the flow running on what it has.
    let resolved = match cfg.resolve_flow(flow) {
        Ok(resolved) => resolved,
        Err(e) => {
            cfg.inputs[idx] = previous;
            let cause = CommandError::new(e.to_string());
            return Err(refuse_input_update(
                flow_manager,
                flow_id,
                &input_id,
                &cause,
            ));
        }
    };
    let _ = flow_manager.destroy_flow(flow_id).await;
    let Err(cause) =
        start_flow_awaiting_input_bind(flow_manager, resolved, &input_id, webrtc_sessions).await
    else {
        tracing::info!("Restarted flow '{flow_id}' after input update");
        return Ok(());
    };
    tracing::warn!(
        "Flow '{flow_id}' did not restart on the edited input '{input_id}': {} — restoring the \
         previous definition",
        cause.message
    );
    cfg.inputs[idx] = previous;
    // Not held to the bind window: this puts back the flow that was running,
    // so whatever failed in it before the edit (an output's start-time
    // Critical, say) fails the same way again and reports through its own
    // events, as at any start. Tearing it down for that would take off air a
    // flow the edit found running.
    let restored = match cfg.resolve_flow(flow) {
        Ok(resolved) => flow_manager
            .create_flow(resolved)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let rollback = match restored {
        Ok(_runtime) => {
            #[cfg(feature = "webrtc")]
            register_whip_if_needed(webrtc_sessions, &_runtime);
            #[cfg(feature = "webrtc")]
            register_whep_if_needed(webrtc_sessions, &_runtime);
            return Err(refuse_input_update(
                flow_manager,
                flow_id,
                &input_id,
                &cause,
            ));
        }
        Err(rollback) => rollback,
    };
    tracing::error!(
        "Flow '{flow_id}' is down: it restarted on neither the edited nor the previous \
         definition of input '{input_id}': {rollback}"
    );
    flow_manager.event_sender().emit_flow_with_details(
        EventSeverity::Critical,
        category::FLOW,
        format!(
            "Flow '{flow_id}' is down: it could not be restarted with the edited input \
             '{input_id}' ({}) nor with that input's previous definition ({rollback})",
            cause.message
        ),
        flow_id,
        serde_json::json!({
            "error_code": "input_update_rollback_failed",
            "flow_id": flow_id,
            "input_id": input_id,
            "error": cause.message,
            "cause_error_code": cause.code,
            "rollback_error": rollback,
        }),
    );
    Err(CommandError::with_code(
        format!(
            "Input '{input_id}' was not updated, and flow '{flow_id}' is DOWN: it could not be \
             restarted with the new definition ({}) nor with the previous one ({rollback}). The \
             previous definition is kept; restart the flow once the cause is cleared.",
            cause.message
        ),
        "input_update_rollback_failed",
    ))
}

/// The refusal `restart_flow_for_input_update` returns when the flow is on
/// its previous definition: a Warning event, and the error for the ack.
fn refuse_input_update(
    flow_manager: &FlowManager,
    flow_id: &str,
    input_id: &str,
    cause: &CommandError,
) -> CommandError {
    flow_manager.event_sender().emit_flow_with_details(
        EventSeverity::Warning,
        category::FLOW,
        format!(
            "Input '{input_id}' update refused: flow '{flow_id}' could not be restarted with it \
             and is running on the previous definition: {}",
            cause.message
        ),
        flow_id,
        serde_json::json!({
            "error_code": "input_update_flow_restart_failed",
            "flow_id": flow_id,
            "input_id": input_id,
            "error": cause.message,
            "cause_error_code": cause.code,
        }),
    );
    CommandError::with_code(
        format!(
            "Input '{input_id}' was not updated: flow '{flow_id}' could not be restarted with the \
             new definition ({}). It is running on the previous definition, which is kept.",
            cause.message
        ),
        "input_update_flow_restart_failed",
    )
}

async fn execute_command(
    action_type: &str,
    action: &serde_json::Value,
    flow_manager: &Arc<FlowManager>,
    tunnel_manager: &Arc<TunnelManager>,
    app_config: &Arc<RwLock<AppConfig>>,
    config_path: &Path,
    secrets_path: &Path,
    _webrtc_sessions: &WebrtcRegistry,
) -> Result<Option<serde_json::Value>, CommandError> {
    match action_type {
        "create_flow" => {
            let flow: FlowConfig = serde_json::from_value(action["flow"].clone())
                .map_err(|e| format!("Invalid flow config: {e}"))?;
            validate_flow(&flow).map_err(|e| CommandError::from_validation("Invalid flow config", e))?;
            crate::config::validation::validate_written_assembly(flow.assembly.as_ref(), None, &format!("Flow '{}'", flow.id))
                .map_err(|e| CommandError::with_code(format!("Invalid flow config: {e}"), e.code))?;
            // Check for duplicate flow ID
            {
                let cfg = app_config.read().await;
                if cfg.flows.iter().any(|f| f.id == flow.id) {
                    return Err(CommandError::new(format!("Duplicate flow ID '{}'", flow.id)));
                }
                crate::config::validation::validate_flow_hitless_legs(&flow, &cfg).map_err(|e| {
                    CommandError::with_code(
                        format!("Invalid flow config: {e}"),
                        "hitless_seq_aware_leg_unsequenced",
                    )
                })?;
                // Judged as running: this route starts every flow it
                // creates, whatever its `enabled` says.
                crate::config::validation::validate_flow_input_assignment(&flow, true, &cfg, |id| {
                    flow_manager.is_running(id)
                })
                .map_err(|e| CommandError::from_validation("Invalid flow config", e))?;
            }
            tracing::info!("Manager command: create flow '{}'", flow.id);
            let resolved = {
                let cfg = app_config.read().await;
                cfg.resolve_flow(&flow).map_err(|e| e.to_string())?
            };
            let spawn_started_at = std::time::Instant::now();
            let _runtime = flow_manager
                .create_flow(resolved)
                .await
                .map_err(|e| e.to_string())?;
            #[cfg(feature = "webrtc")]
            register_whip_if_needed(_webrtc_sessions, &_runtime);
            #[cfg(feature = "webrtc")]
            register_whep_if_needed(_webrtc_sessions, &_runtime);
            // Wait briefly for the runtime spawn to bind. If a port conflict
            // or bind failure is reported within the window, surface it on
            // the command_ack with `error_code` so the manager UI can
            // attribute the failure to the just-submitted change instead of
            // racing the events page.
            if let Some(err) = wait_for_first_bind_failure(flow_manager.event_sender(), &flow.id, spawn_started_at).await {
                let _ = flow_manager.destroy_flow(&flow.id).await;
                return Err(err);
            }
            // Persist to config
            let mut cfg = app_config.write().await;
            cfg.flows.push(flow);
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "update_flow" => {
            let mut new_flow: FlowConfig = serde_json::from_value(action["flow"].clone())
                .map_err(|e| format!("Invalid flow config: {e}"))?;
            let flow_id = action["flow_id"]
                .as_str()
                .unwrap_or(&new_flow.id)
                .to_string();
            let flow_id = flow_id.as_str();
            // `recording` has a second owner — `configure_recording` — so a
            // payload that does not model the field must not clear it. See
            // `hold_recording` for why that matters: `recording` is in
            // `flow_fields_requiring_restart`, so losing it both disarms a live
            // DVR session's recorder and takes the flow off air to do it.
            if !action["flow"]
                .as_object()
                .is_some_and(|o| o.contains_key("recording"))
                && let Some(prev) = {
                    let cfg = app_config.read().await;
                    cfg.flows.iter().find(|f| f.id == flow_id).and_then(|f| f.recording.clone())
                }
            {
                new_flow.recording = Some(prev);
            }
            validate_flow(&new_flow).map_err(|e| CommandError::from_validation("Invalid flow config", e))?;
            {
                let cfg = app_config.read().await;
                // Judged as the flow it replaces: an assembly that flow holds
                // unchanged is not judged for what only the write routes
                // refuse of one, and the inputs it keeps are held by it.
                let replacing = FlowConfig { id: flow_id.to_string(), ..new_flow.clone() };
                let held = cfg.flows.iter().find(|f| f.id == flow_id);
                crate::config::validation::validate_changed_assembly(held, &replacing)
                    .map_err(|e| CommandError::with_code(format!("Invalid flow config: {e}"), e.code))?;
                crate::config::validation::validate_flow_hitless_legs(&new_flow, &cfg).map_err(|e| {
                    CommandError::with_code(
                        format!("Invalid flow config: {e}"),
                        "hitless_seq_aware_leg_unsequenced",
                    )
                })?;
                crate::config::validation::validate_flow_input_assignment(
                    &replacing,
                    replacing.enabled,
                    &cfg,
                    |id| flow_manager.is_running(id),
                )
                .map_err(|e| CommandError::from_validation("Invalid flow config", e))?;
            }
            tracing::info!("Manager command: update flow '{flow_id}' (diff-based)");

            // Get old flow config for comparison
            let old_flow = {
                let cfg = app_config.read().await;
                cfg.flows.iter().find(|f| f.id == flow_id).cloned()
            };

            let was_running = flow_manager.is_running(flow_id);
            // Inputs the edit adds that the engine refused; left out of the
            // flow saved below, and the command fails with the engine's code.
            let mut refused_adds: Vec<RefusedAdd> = Vec::new();

            if let Some(old_flow) = old_flow {
                if was_running && new_flow.enabled {
                    // Flow exists and should keep running — diff it.
                    //
                    // Only fields that actively affect the running task graph
                    // force a restart. `name` is cosmetic; `thumbnail` and
                    // `media_analysis` are subscriber-task toggles whose
                    // current runtime binding is baked in at flow spawn —
                    // the new flag is persisted for the *next* start-up, but
                    // toggling mid-flight is not yet wired through the
                    // FlowManager, so we avoid the disruptive restart here.
                    let input_changed = input_set_changed(&old_flow.input_ids, &new_flow.input_ids);
                    let restart_fields = flow_fields_requiring_restart(&old_flow, &new_flow);
                    let restart_required = !restart_fields.is_empty();
                    let persist_only_meta_changed = old_flow.name != new_flow.name
                        || old_flow.media_analysis != new_flow.media_analysis
                        || old_flow.thumbnail != new_flow.thumbnail
                        || old_flow.thumbnail_interval_secs != new_flow.thumbnail_interval_secs;
                    if persist_only_meta_changed && !(input_changed || restart_required) {
                        tracing::info!(
                            "Update flow '{flow_id}': metadata-only change (name/thumbnail/thumbnail_interval/media_analysis) — persisting without restart; thumbnail_interval applies live (below), thumbnail on/off + media_analysis take effect at next flow restart"
                        );
                    }

                    // A saved-roster change that adds or removes an input a
                    // Hitless slot reads falls back to a full restart: the
                    // engine will not take a running leg out
                    // (`remove_input`). An added leg the engine would start
                    // in place (`add_input`), but this restarts it as it
                    // always has. A leg already in the saved roster but not
                    // running is not seen here and is started by
                    // `diff_inputs` below. For every other input-set delta
                    // the surgical add_input / remove_input paths apply
                    // without dropping outputs.
                    let input_touches_hitless = if input_changed {
                        input_delta_touches_hitless(
                            flow_manager,
                            flow_id,
                            &old_flow.input_ids,
                            &new_flow.input_ids,
                        )
                        .await
                    } else {
                        false
                    };
                    let force_restart = input_touches_hitless || restart_required;

                    // What the surgical reconcile below could not apply in
                    // place. Both halves report into these and the escalation
                    // after the chain is shared, because an output-only edit
                    // against a flow that is between lives needs exactly the
                    // rebuild an input edit does — and used to get nothing at
                    // all, since only the input half had a caller looking.
                    let mut unreconciled_inputs: Vec<String> = Vec::new();
                    let mut outputs_deferred = false;

                    if force_restart {
                        // Input change that touches a hitless leg, or any of
                        // the flow-level fields baked in at start — must
                        // restart the entire flow.
                        tracing::info!(
                            "Update flow '{flow_id}': restarting (input_touches_hitless={input_touches_hitless}, fields changed=[{}])",
                            restart_fields.join(", ")
                        );
                        let _ = flow_manager.destroy_flow(flow_id).await;
                        let resolved = {
                            let cfg = app_config.read().await;
                            cfg.resolve_flow(&new_flow).map_err(|e| e.to_string())?
                        };
                        let spawn_started_at = std::time::Instant::now();
                        let _runtime = flow_manager
                            .create_flow(resolved)
                            .await
                            .map_err(|e| e.to_string())?;
                        #[cfg(feature = "webrtc")]
                        register_whip_if_needed(_webrtc_sessions, &_runtime);
                        #[cfg(feature = "webrtc")]
                        register_whep_if_needed(_webrtc_sessions, &_runtime);
                        if let Some(err) = wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at).await {
                            let _ = flow_manager.destroy_flow(flow_id).await;
                            return Err(err);
                        }
                    } else if input_changed {
                        // Surgical input + output reconcile — outputs keep
                        // running across the edit. Reconcile inputs first
                        // so an added input is publishing before outputs
                        // are added, and removed inputs are gone before
                        // outputs that depended on them get dropped.
                        tracing::info!(
                            "Update flow '{flow_id}': surgical input + output reconcile (inputs old→new: {} → {}, outputs old→new: {} → {})",
                            old_flow.input_ids.len(),
                            new_flow.input_ids.len(),
                            old_flow.output_ids.len(),
                            new_flow.output_ids.len(),
                        );
                        let cfg = app_config.read().await;
                        let InputDiffOutcome {
                            unreconciled,
                            forced_active,
                            refused_adds: refused,
                        } = diff_inputs(
                            flow_manager,
                            flow_id,
                            &new_flow.input_ids,
                            &cfg.inputs,
                            _webrtc_sessions,
                        )
                        .await;
                        // Left out of the flow from here on — the restart
                        // below, should one be needed, and what is saved — as
                        // a restart with them would be refused whole.
                        RefusedAdd::leave_out(&refused, &mut new_flow);
                        refused_adds = refused;
                        outputs_deferred =
                            diff_outputs(flow_manager, flow_id, &new_flow.output_ids, &cfg)
                                .await
                                .deferred_to_restart;
                        drop(cfg);
                        unreconciled_inputs = unreconciled;
                        // The reconciler put a survivor on air because this push
                        // deleted the input that was active. Record it, or
                        // config.json stops tracking the runtime and the flow's
                        // next restart comes up with no active member at all (#87).
                        if let Some(survivor) = forced_active.as_deref() {
                            let mut cfg = app_config.write().await;
                            apply_forced_active(&mut cfg, flow_id, survivor);
                        }
                    } else {
                        // Only outputs changed — diff surgically against the runtime.
                        // `old_flow.output_ids` is intentionally unused here; see
                        // `diff_outputs_inner` for why runtime state is authoritative.
                        tracing::info!(
                            "Update flow '{flow_id}': input unchanged, reconciling outputs (config old→new: {} → {})",
                            old_flow.output_ids.len(),
                            new_flow.output_ids.len(),
                        );
                        let cfg = app_config.read().await;
                        outputs_deferred =
                            diff_outputs(flow_manager, flow_id, &new_flow.output_ids, &cfg)
                                .await
                                .deferred_to_restart;
                    }

                    // An input the engine would not surrender means the runtime
                    // is now carrying something the new config does not contain;
                    // a deferred output reconcile means the runtime never saw
                    // the edit at all. Escalating to a restart is the only
                    // honest outcome for either: the alternative is to ack
                    // success on a flow that did not take the change.
                    if !unreconciled_inputs.is_empty() || outputs_deferred {
                        let why = if unreconciled_inputs.is_empty() {
                            "the output reconcile found no runtime to diff against".to_string()
                        } else {
                            format!(
                                "inputs [{}] could not be reconciled in place",
                                unreconciled_inputs.join(", ")
                            )
                        };
                        tracing::warn!("Update flow '{flow_id}': restarting — {why}");
                        // Resolve BEFORE destroying. This restart is a
                        // recovery action on a flow nobody asked to
                        // restart, so a rebuild that cannot even be
                        // resolved must leave the flow alone rather than
                        // take it off air to discover that.
                        let resolved = {
                            let cfg = app_config.read().await;
                            cfg.resolve_flow(&new_flow).map_err(|e| e.to_string())?
                        };
                        let _ = flow_manager.destroy_flow(flow_id).await;
                        let spawn_started_at = std::time::Instant::now();
                        let _runtime = flow_manager
                            .create_flow(resolved)
                            .await
                            .map_err(|e| e.to_string())?;
                        #[cfg(feature = "webrtc")]
                        register_whip_if_needed(_webrtc_sessions, &_runtime);
                        #[cfg(feature = "webrtc")]
                        register_whep_if_needed(_webrtc_sessions, &_runtime);
                        // Same bind-failure gate the `force_restart` arm
                        // above runs, for the same reason: without it a
                        // flow that came back up unable to bind reports
                        // success and only says otherwise in the journal.
                        if let Some(err) = wait_for_first_bind_failure(
                            flow_manager.event_sender(),
                            flow_id,
                            spawn_started_at,
                        )
                        .await
                        {
                            let _ = flow_manager.destroy_flow(flow_id).await;
                            return Err(err);
                        }
                    }

                    // Thumbnail cadence applies LIVE — push it to the running
                    // generators so it takes effect immediately instead of at
                    // the next flow restart. Skip when the flow was restarted
                    // above (a restart respawns the generators with the new
                    // config already).
                    if !force_restart
                        && old_flow.thumbnail_interval_secs != new_flow.thumbnail_interval_secs
                    {
                        match flow_manager
                            .apply_thumbnail_interval(flow_id, new_flow.thumbnail_interval_secs)
                        {
                            Ok(()) => tracing::info!(
                                "Update flow '{flow_id}': applied thumbnail cadence live ({:?})",
                                new_flow.thumbnail_interval_secs
                            ),
                            Err(e) => {
                                tracing::debug!("Live thumbnail cadence apply skipped: {e}")
                            }
                        }
                    }
                } else if was_running && !new_flow.enabled {
                    // Disable
                    tracing::info!("Update flow '{flow_id}': disabling");
                    let _ = flow_manager.destroy_flow(flow_id).await;
                } else if !was_running && new_flow.enabled {
                    // Enable / start
                    tracing::info!("Update flow '{flow_id}': starting");
                    let resolved = {
                        let cfg = app_config.read().await;
                        cfg.resolve_flow(&new_flow).map_err(|e| e.to_string())?
                    };
                    let spawn_started_at = std::time::Instant::now();
                    let _runtime = flow_manager
                        .create_flow(resolved)
                        .await
                        .map_err(|e| e.to_string())?;
                    #[cfg(feature = "webrtc")]
                    register_whip_if_needed(_webrtc_sessions, &_runtime);
                    #[cfg(feature = "webrtc")]
                    register_whep_if_needed(_webrtc_sessions, &_runtime);
                    if let Some(err) = wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at).await {
                        let _ = flow_manager.destroy_flow(flow_id).await;
                        return Err(err);
                    }
                }
            } else {
                // No old flow — create new
                tracing::info!("Update flow '{flow_id}': creating (no previous config)");
                let _ = flow_manager.destroy_flow(flow_id).await; // in case running without config
                let resolved = {
                    let cfg = app_config.read().await;
                    cfg.resolve_flow(&new_flow).map_err(|e| e.to_string())?
                };
                let spawn_started_at = std::time::Instant::now();
                let _runtime = flow_manager
                    .create_flow(resolved)
                    .await
                    .map_err(|e| e.to_string())?;
                #[cfg(feature = "webrtc")]
                register_whip_if_needed(_webrtc_sessions, &_runtime);
                #[cfg(feature = "webrtc")]
                register_whep_if_needed(_webrtc_sessions, &_runtime);
                if let Some(err) = wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at).await {
                    let _ = flow_manager.destroy_flow(flow_id).await;
                    return Err(err);
                }
            }

            // Update config
            let mut cfg = app_config.write().await;
            if let Some(pos) = cfg.flows.iter().position(|f| f.id == flow_id) {
                cfg.flows[pos] = new_flow;
            } else {
                cfg.flows.push(new_flow);
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            if !refused_adds.is_empty() {
                return Err(refused_adds_error(&refused_adds));
            }
            Ok(None)
        }
        "update_flow_assembly" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            let new_assembly: FlowAssembly = serde_json::from_value(action["assembly"].clone())
                .map_err(|e| format!("Invalid assembly: {e}"))?;
            // Optional per-swap splice request (additive field; absent on
            // older managers). Slot retargeting via plan replacement is
            // inherently a PMT-bump cut — `pes_aligned` can't be honoured
            // there and the assembler emits `splice_override_ignored` so
            // the operator's choice is never silently dropped.
            let splice_mode_override: Option<crate::config::models::SpliceMode> =
                action.get("splice_mode_override").and_then(|v| match v {
                    serde_json::Value::String(s) => match s.as_str() {
                        "pmt_bump" => Some(crate::config::models::SpliceMode::PmtBump),
                        "pes_aligned" => Some(crate::config::models::SpliceMode::PesAligned),
                        _ => None,
                    },
                    _ => None,
                });
            // Schema validation — the hot-swap path bypasses validate_flow
            // (config-load / create_flow / update_flow only), so without
            // this an assembly with out-of-range PIDs or out_pid/pmt_pid
            // collisions reached the running assembler unchecked.
            crate::config::validation::validate_assembly_for_hotswap(
                &new_assembly,
                &format!("Flow '{flow_id}'"),
            )
            .map_err(|e| CommandError::from_validation("Invalid assembly", e))?;
            // A seq-aware Hitless leg must carry an upstream sequence number,
            // which depends on the leg inputs' own config: checked against
            // the node's, which also says how long each leg holds a packet,
            // whichever flow owns its input.
            let leg_holds = {
                let cfg = app_config.read().await;
                // Over the plan the flow holds: a slot it has already is not
                // brought by the swap.
                let held = cfg.flows.iter().find(|f| f.id == flow_id).and_then(|f| f.assembly.as_ref());
                crate::config::validation::validate_written_assembly(
                    Some(&new_assembly),
                    held,
                    &format!("Flow '{flow_id}'"),
                )
                .map_err(|e| CommandError::with_code(format!("Invalid assembly: {e}"), e.code))?;
                crate::config::validation::validate_hitless_seq_aware_legs(
                    &new_assembly,
                    flow_id,
                    &cfg,
                )
                .map_err(|e| {
                    CommandError::with_code(
                        format!("Invalid assembly: {e}"),
                        "hitless_seq_aware_leg_unsequenced",
                    )
                })?;
                crate::engine::ts_es_hitless::LegHolds::of(&new_assembly, &cfg)
            };
            tracing::info!(
                "Manager command: update_flow_assembly '{flow_id}' (kind={:?}, programs={})",
                new_assembly.kind,
                new_assembly.programs.len(),
            );

            // Look up the running flow.
            let runtime = match flow_manager.get_runtime(flow_id) {
                Some(r) => r,
                None => {
                    return Err(CommandError::with_code(
                        format!("Flow '{flow_id}' is not running"),
                        "flow_not_running",
                    ));
                }
            };

            // The no-op check, the swap and the persist, under one swap: a
            // concurrent swap over REST waits for this one to be persisted,
            // so `config.json` ends on the plan the runtime runs.
            let mut swap = runtime.begin_assembly_swap().await;
            // No-op short-circuit — preserves CC/PSI continuity by not
            // taking the merger/assembler through a transient state.
            if swap.runs(&new_assembly).await {
                tracing::info!(
                    "update_flow_assembly '{flow_id}': no-op (assembly unchanged)"
                );
                return Ok(None);
            }

            // Hot-swap the running plan. `replace_assembly` validates,
            // resolves essence, keeps or replaces Hitless mergers, and
            // dispatches PlanCommand::ReplacePlan to the running assembler. On
            // failure it emits a Critical event carrying the structured
            // `pid_bus_*` `error_code` before bubbling the anyhow error
            // (see `build_assembly_plan` + `essence_error_to_event` in
            // `engine/flow.rs`). Recover that code from the in-process
            // recent-critical tracker so the manager UI can map it onto
            // a specific assembly-editor field. Without this, the UI
            // banner says the right thing but no field gets highlighted.
            // A failure that raises no Critical — an unresponsive assembler
            // — carries its code on the error itself (`AssemblySwapError`).
            let swap_start = std::time::Instant::now();
            let swap_failed = |e: anyhow::Error| {
                let code = e
                    .downcast_ref::<crate::engine::flow::AssemblySwapError>()
                    .map(|swap_error| swap_error.code.to_string())
                    .or_else(|| {
                        runtime
                            .event_sender
                            .take_recent_critical_for_flow(flow_id, swap_start)
                            .and_then(|c| c.error_code)
                    });
                match code {
                    Some(c) => CommandError::with_code(e.to_string(), c),
                    None => CommandError::new(e.to_string()),
                }
            };
            let outcome = swap
                .replace(new_assembly.clone(), leg_holds, splice_mode_override)
                .await
                .map_err(swap_failed)?;

            // Persist to config.json so the change survives restart — an
            // unconfirmed swap too, since the stalled assembler runs it when it
            // resumes — unless the flow was restarted or stopped under the swap.
            let mut cfg = app_config.write().await;
            swap.record(&mut cfg, new_assembly).map_err(|e| {
                match e.downcast_ref::<crate::engine::flow::AssemblySwapError>() {
                    Some(swap_error) => CommandError::with_code(e.to_string(), swap_error.code),
                    None => CommandError::new(e.to_string()),
                }
            })?;
            persist_config(&cfg, config_path, secrets_path).await?;
            drop(cfg);
            drop(swap);
            match outcome {
                crate::engine::flow::SwapOutcome::OnAir => Ok(None),
                crate::engine::flow::SwapOutcome::Unconfirmed(e) => Err(swap_failed(e)),
            }
        }
        "delete_flow" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            tracing::info!("Manager command: delete flow '{flow_id}'");
            if flow_manager.is_running(flow_id) {
                flow_manager
                    .destroy_flow(flow_id)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            // Remove from config
            let mut cfg = app_config.write().await;
            cfg.flows.retain(|f| f.id != flow_id);
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "stop_flow" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            tracing::info!("Manager command: stop flow '{flow_id}'");
            flow_manager
                .stop_flow(flow_id)
                .await
                .map_err(|e| e.to_string())?;
            // Mark disabled in config
            let mut cfg = app_config.write().await;
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id) {
                flow.enabled = false;
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "start_flow" | "restart_flow" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            // Started, the flow is saved enabled: it may not take an input
            // another enabled flow holds.
            {
                let cfg = app_config.read().await;
                if let Some(flow) = cfg.flows.iter().find(|f| f.id == flow_id) {
                    crate::config::validation::validate_flow_input_assignment(flow, true, &cfg, |id| {
                        flow_manager.is_running(id)
                    })
                    .map_err(|e| CommandError::from_validation("Invalid flow config", e))?;
                }
            }
            tracing::info!("Manager command: {action_type} flow '{flow_id}'");
            // If restarting, stop first (ignore error if not running)
            if action_type == "restart_flow" {
                let _ = flow_manager.destroy_flow(flow_id).await;
            }
            // Find flow config and start it
            let resolved = {
                let cfg = app_config.read().await;
                let flow_config = cfg.flows
                    .iter()
                    .find(|f| f.id == flow_id)
                    .ok_or_else(|| format!("Flow '{flow_id}' not found in config"))?;
                cfg.resolve_flow(flow_config).map_err(|e| e.to_string())?
            };
            let _runtime = flow_manager
                .create_flow(resolved)
                .await
                .map_err(|e| e.to_string())?;
            #[cfg(feature = "webrtc")]
            register_whip_if_needed(_webrtc_sessions, &_runtime);
            #[cfg(feature = "webrtc")]
            register_whep_if_needed(_webrtc_sessions, &_runtime);
            // Mark enabled in config
            let mut cfg = app_config.write().await;
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id) {
                flow.enabled = true;
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "add_output" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            let mut output: OutputConfig =
                serde_json::from_value(action["output"].clone())
                    .map_err(|e| format!("Invalid output config: {e}"))?;
            validate_output_edit(&output).map_err(|e| CommandError::from_validation("Invalid output config", e))?;
            {
                let cfg = app_config.read().await;
                // Cheap pre-check so an obviously-clashing output never reaches
                // the runtime at all. NOT authoritative — see the re-check below.
                validate_port_conflicts_with_output(&cfg, &output)
                    .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
                crate::config::validation::validate_changed_output_delay(
                    cfg.outputs.iter().find(|o| o.id() == output.id()),
                    &output,
                )
                .map_err(|e| CommandError::from_validation("Invalid output config", e))?;
                // An existing id keeps its stored flag, which `activate_output`
                // owns; a command with no `active` key parses as true. A new id
                // takes the value it was given.
                if let Some(stored) = cfg.outputs.iter().find(|o| o.id() == output.id()) {
                    output.set_active(stored.active());
                }
            }
            tracing::info!("Manager command: add output to flow '{flow_id}'");
            flow_manager
                .replace_output(flow_id, output.clone())
                .await
                .map_err(|e| e.to_string())?;
            // Add to config: store output in top-level outputs and reference from flow
            let mut cfg = app_config.write().await;
            let output_id = output.id().to_string();
            // Authoritative check, atomic with the mutation below because it
            // runs under the same write guard. The pre-check above released
            // its read guard before `add_output().await`, and commands are
            // spawned per inbound WS message, so two concurrent hot-adds could
            // both pass it and both persist — writing exactly the config.json
            // that refuses to boot on the next restart. Losing the race here
            // costs a runtime rollback; losing it there costs a crash-loop.
            if let Err(e) = validate_port_conflicts_with_output(&cfg, &output) {
                drop(cfg);
                // A passive output never ran, so there is nothing to roll back.
                if flow_manager.output_is_running(flow_id, &output_id).await
                    && let Err(rollback) = flow_manager.remove_output(flow_id, &output_id).await
                {
                    tracing::warn!(
                        "Failed to roll back output '{output_id}' after a losing \
                         port-conflict race on flow '{flow_id}': {rollback}"
                    );
                }
                return Err(CommandError::with_code(e.to_string(), "port_conflict"));
            }
            // Store what was started, so the stored definition and the running
            // one are the same. The flag comes from the live config: a press can
            // land while the output starts.
            if let Some(stored) = cfg.outputs.iter_mut().find(|o| o.id() == output_id) {
                output.set_active(stored.active());
                *stored = output;
            } else {
                cfg.outputs.push(output);
            }
            // Add output_id reference to the flow
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id)
                && !flow.output_ids.contains(&output_id) {
                    flow.output_ids.push(output_id);
                }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "remove_output" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            let output_id = action["output_id"].as_str().ok_or("Missing output_id")?;
            tracing::info!("Manager command: remove output '{output_id}' from flow '{flow_id}'");
            // Stopping the running instance is best-effort; **detaching it
            // from the flow is the job** — but only once the runtime has been
            // asked whether it really has nothing to stop.
            //
            // This used to abort on any runtime failure, before the config
            // below was touched, which left an output that is in the config
            // but not running impossible to remove at all: this path refused
            // because the runtime had no such output ("not found in flow"),
            // and `delete_output` refused because the config still listed it
            // ("is assigned to a flow — unassign first"). Two contradictory
            // answers about one output, and no way out of it. Observed on the
            // demo rig: two CMAF outputs that never started sat permanently
            // attached to a flow after their DVR session had been deleted,
            // with the manager reporting the removal as successful. An output
            // is spawned only when `OutputConfig::active()` (see the start
            // loop in `FlowRuntime::start`), so a passive one has no handle
            // for the whole life of the flow and that refusal was permanent.
            //
            // Swallowing *every* failure fixes that and opens a worse one,
            // because the two errors `FlowManager::remove_output` can return
            // do not mean the same thing:
            //
            //   "Output '<id>' not found in flow '<flow>'" — the flow is
            //     running and holds no handle for this output. Authoritative:
            //     nothing of it is on the wire, and the config is the only
            //     plane left to edit.
            //   "Flow '<flow>' is not running" — says nothing whatsoever
            //     about the output. `destroy_flow` removes the flow from the
            //     registry BEFORE awaiting a stop that runs to tens of
            //     seconds, and `create_flow` only inserts it once every task
            //     has spawned; WS commands are spawned per frame and overlap
            //     freely, so a restart in flight answers this too. Read as
            //     "not present" it drops the output from the config while the
            //     rebuild brings it back up from the snapshot it resolved —
            //     running, absent from the config, invisible to the manager,
            //     and removable by nobody, which is where this started.
            //
            // So classify rather than swallow — `classify_failed_output_removal`,
            // on the same runtime-vs-registry evidence `diff_inputs` uses for
            // #88 (and unit-tested against a live `FlowManager` for the same
            // reason: every bug in that family was in how the helpers compose
            // against a real runtime). `is_stopping` covers the
            // teardown half of a restart and `enabled` in the config covers
            // the rest of it — a flow that is enabled yet absent from the
            // registry is between lives, and wants a retry rather than a
            // config edit made against a runtime nobody can see. The cost of
            // that is a flow which is enabled and permanently failed to start:
            // its outputs cannot be detached until it is disabled, which the
            // refusal says. That is the same trade `activate_input` makes a
            // few hundred lines up, for the same ambiguity.
            //
            // The write guard is taken before the decision and held through
            // it, so `enabled` cannot move between being read and being acted
            // on. Lock order is app_config → output_handles, matching every
            // other caller here (`diff_outputs` runs under a read guard);
            // nothing under `src/engine/` touches `app_config`, so there is no
            // inversion to create.
            //
            // The classification, the event and the two refusals all live in
            // `resolve_failed_output_removal` rather than here, because this
            // is not the only surface that detaches an output:
            // `DELETE /api/v1/flows/{id}/outputs/{id}` does the same edit
            // against the same two planes. It had its own copy of this logic
            // and its own answer (gate on `is_running`, swallow the result),
            // which is how the two ended up disagreeing about a flow that is
            // between lives — one refusing, one editing the config anyway.
            let runtime_removal = flow_manager.remove_output(flow_id, output_id).await;
            // Remove output_id reference from the flow (and optionally from top-level outputs)
            let mut cfg = app_config.write().await;
            if let Err(e) = runtime_removal {
                let enabled = cfg.flows.iter().any(|f| f.id == flow_id && f.enabled);
                if let Err(refusal) =
                    resolve_failed_output_removal(flow_manager, flow_id, output_id, enabled, &e)
                        .await
                {
                    // Same two refusals, spelled for this surface: the manager
                    // reads `command_ack.error_code`, so the retryable one
                    // carries `flow_not_running` and the other carries none.
                    return Err(match refusal {
                        OutputDetachRefusal::StillAttached(msg) => CommandError::new(msg),
                        OutputDetachRefusal::BetweenLives(msg) => {
                            CommandError::with_code(msg, "flow_not_running")
                        }
                    });
                }
            }
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id) {
                flow.output_ids.retain(|id| id != output_id);
            }
            // Remove from top-level outputs if no other flow references it
            let still_referenced = cfg.flows.iter().any(|f| f.output_ids.iter().any(|id| id == output_id));
            if !still_referenced {
                cfg.outputs.retain(|o| o.id() != output_id);
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "add_input" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?.to_string();
            let input: InputDefinition =
                serde_json::from_value(action["input"].clone())
                    .map_err(|e| format!("Invalid input config: {e}"))?;
            validate_input_edit(&input)
                .map_err(|e| CommandError::from_validation("Invalid input config", e))?;
            // What the node's config must allow of the input: an id that is
            // not reserved, if the input is new; no other flow holding it; no
            // port another entity holds; and, the flow taking it on, no
            // seq-aware Hitless leg left without the sequence number it
            // merges on — its own definition or the flow's clock regeneration
            // could take it.
            let refusal = |cfg: &AppConfig| {
                if !cfg.inputs.iter().any(|i| i.id == input.id) {
                    crate::config::validation::validate_new_input_id(&input.id).map_err(|e| {
                        CommandError::with_code(
                            format!("Invalid input config: {e}"),
                            "input_id_reserved",
                        )
                    })?;
                }
                crate::config::validation::validate_add_input_assignment(&flow_id, &input.id, cfg, |id| {
                    flow_manager.is_running(id)
                })
                .map_err(|e| CommandError::from_validation("Invalid input config", e))?;
                validate_port_conflicts_with_input(cfg, &input)
                    .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
                crate::config::validation::validate_add_input_hitless_legs(&flow_id, &input, cfg)
                    .map_err(|e| {
                        CommandError::with_code(
                            format!("Invalid input config: {e}"),
                            "hitless_seq_aware_leg_unsequenced",
                        )
                    })
            };
            // Cheap pre-check so an obviously-clashing input never reaches the
            // runtime at all. NOT authoritative — see the re-check below.
            refusal(&*app_config.read().await)?;
            let input_id = input.id.clone();
            tracing::info!(
                "Manager command: add input '{input_id}' to flow '{flow_id}' (hot-add)"
            );

            let spawn_started_at = std::time::Instant::now();
            let hot_added = match flow_manager.add_input(&flow_id, input.clone()).await {
                Ok(info) => info,
                Err(e) => {
                    // Recover structured InputMembershipError code if present.
                    if let Some(membership_err) =
                        e.downcast_ref::<crate::engine::flow::InputMembershipError>()
                    {
                        return Err(CommandError::with_code(
                            membership_err.message.clone(),
                            membership_err.code,
                        ));
                    }
                    return Err(CommandError::new(e.to_string()));
                }
            };

            // Listener inputs (SRT-listener, RIST, RTSP, WHIP server) bind
            // asynchronously. Watch the event channel briefly for a bind
            // failure scoped to this flow; if one fires, roll back via
            // `roll_back_added_input` and surface a structured
            // `port_conflict` / `bind_failed` on the ack so the manager UI
            // can highlight the offending field.
            if let Some(err) = wait_for_first_bind_failure(
                flow_manager.event_sender(),
                &flow_id,
                spawn_started_at,
            )
            .await
            {
                if let Err(rollback) = flow_manager.roll_back_added_input(&flow_id, &input_id).await {
                    tracing::warn!(
                        "Failed to roll back input '{input_id}' on flow '{flow_id}' after it \
                         failed to bind: {rollback}"
                    );
                }
                return Err(err);
            }

            // Register the WHIP-server session channel with the WebrtcSessionRegistry
            // so browsers can pair against the hot-added input without restarting
            // the flow. Pre-Phase-1 behaviour was to spawn the input task but skip
            // registry registration (operators had to restart). Surfacing
            // `whip_info` from `add_input` closes that gap.
            #[cfg(feature = "webrtc")]
            if let Some((tx, bearer_token)) = hot_added.whip_info
                && let Some(registry) = _webrtc_sessions {
                    registry.register_whip_input(&flow_id, tx, bearer_token);
                    tracing::info!(
                        "Registered hot-added WHIP input '{input_id}' for flow '{flow_id}'"
                    );
                }
            // Suppress unused-variable warnings when webrtc feature is off.
            #[cfg(not(feature = "webrtc"))]
            let _ = hot_added;

            // Persist: ensure the input definition exists in cfg.inputs and
            // the flow's input_ids carries the id.
            let mut cfg = app_config.write().await;
            // Authoritative check, atomic with the mutation below because it
            // runs under the same write guard — see the equivalent comment in
            // `add_output`. The pre-check released its read guard before
            // `add_input().await`, so on its own it cannot stop two concurrent
            // edits from both persisting a conflicting config.
            if let Err(e) = refusal(&cfg) {
                drop(cfg);
                if let Err(rollback) = flow_manager.roll_back_added_input(&flow_id, &input_id).await {
                    tracing::warn!(
                        "Failed to roll back input '{input_id}' after losing a race \
                         to a conflicting edit on flow '{flow_id}': {rollback}"
                    );
                }
                return Err(e);
            }
            // The definition saved is the one the flow now runs, which the
            // checks above judged: an input the node already has takes the
            // definition sent, keeping its `active` flag, which only
            // `activate_input` moves. It used to keep the definition it had,
            // so the flow ran one input and `config.json` named another.
            match cfg.inputs.iter_mut().find(|i| i.id == input_id) {
                Some(existing) => {
                    let active = existing.active;
                    *existing = input;
                    existing.active = active;
                }
                None => cfg.inputs.push(input),
            }
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id)
                && !flow.input_ids.contains(&input_id) {
                    flow.input_ids.push(input_id.clone());
                }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "remove_input" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?.to_string();
            let input_id = action["input_id"].as_str().ok_or("Missing input_id")?.to_string();
            tracing::info!(
                "Manager command: remove input '{input_id}' from flow '{flow_id}' (hot-remove)"
            );

            if let Err(e) = flow_manager.remove_input(&flow_id, &input_id).await {
                if let Some(membership_err) =
                    e.downcast_ref::<crate::engine::flow::InputMembershipError>()
                {
                    return Err(CommandError::with_code(
                        membership_err.message.clone(),
                        membership_err.code,
                    ));
                }
                return Err(CommandError::new(e.to_string()));
            }

            // Persist: drop the id from the flow's input_ids, then garbage-
            // collect the top-level inputs entry if no other flow still
            // references it. Mirrors the symmetric `add_input` persist.
            let mut cfg = app_config.write().await;
            if let Some(flow) = cfg.flows.iter_mut().find(|f| f.id == flow_id) {
                flow.input_ids.retain(|id| id != &input_id);
            }
            let still_referenced = cfg
                .flows
                .iter()
                .any(|f| f.input_ids.iter().any(|id| id == &input_id));
            if !still_referenced {
                cfg.inputs.retain(|i| i.id != input_id);
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        // ── Independent input CRUD ──
        "create_input" => {
            let input: InputDefinition = serde_json::from_value(action["input"].clone())
                .map_err(|e| format!("Invalid input config: {e}"))?;
            validate_input_edit(&input).map_err(|e| CommandError::from_validation("Invalid input", e))?;
            crate::config::validation::validate_new_input_id(&input.id).map_err(|e| {
                CommandError::with_code(format!("Invalid input: {e}"), "input_id_reserved")
            })?;
            tracing::info!("Manager command: create input '{}' ({})", input.id, input.config.type_name());
            let mut cfg = app_config.write().await;
            validate_port_conflicts_with_input(&cfg, &input)
                .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
            if cfg.inputs.iter().any(|i| i.id == input.id) {
                return Err(CommandError::new(format!("Input '{}' already exists", input.id)));
            }
            // A seq-aware slot may already name this id — a targeted
            // `create_flow` accepts a leg not yet defined — and the input
            // created under it must carry the sequence that slot merges on.
            crate::config::validation::validate_input_hitless_legs(&input, &cfg).map_err(|e| {
                CommandError::with_code(format!("Invalid input: {e}"), "hitless_seq_aware_leg_unsequenced")
            })?;
            let id = input.id.clone();
            cfg.inputs.push(input);
            persist_config(&cfg, config_path, secrets_path).await?;
            flow_manager.event_sender().emit_input(
                EventSeverity::Info, category::FLOW,
                format!("Input '{}' created", id), &id,
            );
            Ok(None)
        }
        "update_input" => {
            let input_id = action["input_id"].as_str().ok_or("Missing input_id")?;
            let mut input: InputDefinition = serde_json::from_value(action["input"].clone())
                .map_err(|e| format!("Invalid input config: {e}"))?;
            // The command id is authoritative — the slot is looked up by it and
            // the flow's `input_ids` reference it. Mirror the REST handler and
            // force the body to match, otherwise the port-conflict probe (which
            // substitutes by id) would exclude the wrong entity and reject a
            // rename against the entity it is meant to be replacing.
            input.id = input_id.to_string();
            validate_input_edit(&input).map_err(|e| CommandError::from_validation("Invalid input", e))?;
            tracing::info!("Manager command: update input '{input_id}'");
            let mut cfg = app_config.write().await;
            let idx = cfg.inputs.iter().position(|i| i.id == input_id)
                .ok_or_else(|| format!("Input '{input_id}' not found"))?;
            validate_port_conflicts_with_input(&cfg, &input)
                .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
            crate::config::validation::validate_input_hitless_legs(&input, &cfg).map_err(|e| {
                CommandError::with_code(format!("Invalid input: {e}"), "hitless_seq_aware_leg_unsequenced")
            })?;
            let old = cfg.inputs[idx].clone();
            // Activation is owned by the `activate_input` command. Edits to
            // an input's config must never change its active state.
            input.active = old.active;
            let config_or_meta_changed =
                old.config != input.config || old.name != input.name || old.group != input.group;
            cfg.inputs[idx] = input.clone();
            if let Some(flow) = cfg.flow_using_input(input_id).cloned()
                && flow.enabled && flow_manager.is_running(&flow.id) && config_or_meta_changed {
                    // Fails — and leaves `cfg` on `old` — whenever the flow
                    // does not come back up on the edit.
                    restart_flow_for_input_update(
                        flow_manager,
                        &mut cfg,
                        &flow,
                        idx,
                        old,
                        _webrtc_sessions,
                    )
                    .await?;
                }
            persist_config(&cfg, config_path, secrets_path).await?;
            flow_manager.event_sender().emit_input(
                EventSeverity::Info, category::FLOW,
                format!("Input '{}' updated", input_id), input_id,
            );
            Ok(None)
        }
        "activate_input" => {
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?.to_string();
            let input_id = action["input_id"].as_str().ok_or("Missing input_id")?.to_string();
            // PES Switch Phase 4 — optional per-switch override.
            // Beats the slot's config-time `splice_mode` for this one
            // switch only; the persisted config is untouched. Manager
            // UI surfaces (Switcher preset, Assembly editor Take) emit
            // this when the operator wants to force a specific splice
            // path. Unknown/invalid values fall through to None so old
            // edges still accept the command.
            let splice_mode_override: Option<crate::config::models::SpliceMode> =
                action.get("splice_mode_override").and_then(|v| match v {
                    serde_json::Value::String(s) => match s.as_str() {
                        "pmt_bump" => Some(crate::config::models::SpliceMode::PmtBump),
                        "pes_aligned" => Some(crate::config::models::SpliceMode::PesAligned),
                        _ => None,
                    },
                    _ => None,
                });
            tracing::info!(
                "Manager command: activate_input '{input_id}' on flow '{flow_id}' splice_mode_override={:?}",
                splice_mode_override,
            );
            let mut cfg = app_config.write().await;
            let flow_idx = cfg
                .flows
                .iter()
                .position(|f| f.id == flow_id)
                .ok_or_else(|| format!("Flow '{flow_id}' not found"))?;
            if !cfg.flows[flow_idx].input_ids.iter().any(|id| id == &input_id) {
                return Err(CommandError::new(format!(
                    "Input '{input_id}' is not a member of flow '{flow_id}'"
                )));
            }
            // Assembled flows: activate_input only drives Switch-slot legs.
            // A flow whose slots are all pinned (Pid / Essence / Hitless)
            // used to ACK success and emit "active input switched" while
            // the media kept playing the pinned source — a silent lie that
            // made the switcher look broken. Refuse with a structured code
            // so the manager can route the Take through a bus_route swap
            // (its activate-input proxy does this for SPTS) or tell the
            // operator to re-point via the Node Bus matrix.
            if let Some(asm) = cfg.flows[flow_idx].assembly.as_ref().filter(|a| {
                !matches!(a.kind, crate::config::models::AssemblyKind::Passthrough)
            }) {
                let has_matching_leg = asm.programs.iter().any(|p| {
                    p.streams.iter().any(|s| match &s.source {
                        crate::config::models::SlotSource::Switch { legs, .. } => {
                            legs.iter().any(|l| l.input_id() == input_id)
                        }
                        _ => false,
                    })
                });
                if !has_matching_leg {
                    return Err(CommandError::with_code(
                        format!(
                            "Flow '{flow_id}' is assembled and no switch slot carries a \
                             leg for input '{input_id}' — activate_input would have no \
                             effect on the media. Re-point the program via the Node Bus \
                             Swap (bus_route), or author switch legs on the slots."
                        ),
                        "pid_bus_activate_input_no_switch_slots",
                    ));
                }
            }
            // Drive the runtime switch BEFORE flipping the config's active
            // flags — a failed switch must not persist a config that claims
            // the new input is active (and the error must reach the ack
            // instead of being swallowed into a tracing::warn). A Take the
            // assembler refused, nothing switched, answers with its code
            // (`pid_bus_take_stream_type_mismatch`,
            // `pid_bus_assembler_unresponsive`).
            if flow_manager.is_running(&flow_id) {
                flow_manager
                    .switch_active_input(&flow_id, &input_id, splice_mode_override)
                    .await
                    .map_err(|e| {
                        let message = format!("activate_input failed: {e}");
                        match e.downcast_ref::<crate::engine::ts_assembler::TakeRefused>() {
                            Some(refused) => CommandError::with_code(message, refused.code),
                            None => CommandError::new(message),
                        }
                    })?;
            } else if cfg.flows[flow_idx].enabled {
                // Enabled but not in the registry: the flow is mid-restart —
                // `destroy_flow` removes it before awaiting a stop that can run
                // to tens of seconds, and WS commands are spawned per frame so
                // they overlap freely. Skipping the switch here while still
                // flipping `active` below and acking `Ok` meant an operator
                // pressed Take, the UI said it worked, `config.json` said it
                // worked, and the source never went to air — the rebuild then
                // resolved from a config the Take had never reached. Fail
                // loudly instead; the manager retries or the operator sees it.
                //
                // A flow that is *disabled* is a different case and still falls
                // through: recording which member is active on a stopped flow is
                // exactly what this command is for, and it comes up on it.
                return Err(CommandError::with_code(
                    format!(
                        "Flow '{flow_id}' is enabled but not currently running — it is \
                         most likely restarting. Refusing to record input '{input_id}' as \
                         active without performing the switch, because that would report \
                         success for a Take that never reached the media. Retry shortly."
                    ),
                    "flow_not_running",
                ));
            }
            let member_ids: Vec<String> = cfg.flows[flow_idx].input_ids.clone();
            for def in cfg.inputs.iter_mut() {
                if member_ids.contains(&def.id) {
                    def.active = def.id == input_id;
                }
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "activate_output" => {
            // `flow_id` is only a hint, named in the log and allowed to be
            // empty: `apply_output_activation` finds the flow to act on.
            let flow_id = action["flow_id"].as_str().ok_or("Missing flow_id")?;
            let output_id = action["output_id"].as_str().ok_or("Missing output_id")?;
            let active = action["active"].as_bool().ok_or("Missing active flag")?;
            tracing::info!(
                "Manager command: activate_output '{output_id}' on flow '{flow_id}' → active={active}"
            );
            let mut cfg = app_config.write().await;
            let outcome = apply_output_activation(flow_manager, &mut cfg, output_id, active).await?;
            persist_config(&cfg, config_path, secrets_path).await?;
            if let OutputActivation::Failed(message) = outcome {
                return Err(CommandError::with_code(message, "output_activate_failed"));
            }
            Ok(None)
        }
        "delete_input" => {
            let input_id = action["input_id"].as_str().ok_or("Missing input_id")?;
            tracing::info!("Manager command: delete input '{input_id}'");
            let mut cfg = app_config.write().await;
            if cfg.flow_using_input(input_id).is_some() {
                return Err(CommandError::new(format!("Input '{input_id}' is assigned to a flow — unassign first")));
            }
            let before = cfg.inputs.len();
            cfg.inputs.retain(|i| i.id != input_id);
            if cfg.inputs.len() == before {
                return Err(CommandError::new(format!("Input '{input_id}' not found")));
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            flow_manager.event_sender().emit_input(
                EventSeverity::Info, category::FLOW,
                format!("Input '{}' deleted", input_id), input_id,
            );
            Ok(None)
        }
        // ── Independent output CRUD ──
        "create_output" => {
            let output: OutputConfig = serde_json::from_value(action["output"].clone())
                .map_err(|e| format!("Invalid output config: {e}"))?;
            validate_output_edit(&output).map_err(|e| CommandError::from_validation("Invalid output", e))?;
            crate::config::validation::validate_changed_output_delay(None, &output)
                .map_err(|e| CommandError::from_validation("Invalid output", e))?;
            tracing::info!("Manager command: create output '{}' ({})", output.id(), output.type_name());
            let mut cfg = app_config.write().await;
            validate_port_conflicts_with_output(&cfg, &output)
                .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
            if cfg.outputs.iter().any(|o| o.id() == output.id()) {
                return Err(CommandError::new(format!("Output '{}' already exists", output.id())));
            }
            let id = output.id().to_string();
            cfg.outputs.push(output);
            persist_config(&cfg, config_path, secrets_path).await?;
            flow_manager.event_sender().emit_output(
                EventSeverity::Info, category::FLOW,
                format!("Output '{}' created", id), &id,
            );
            Ok(None)
        }
        "update_output" => {
            let output_id = action["output_id"].as_str().ok_or("Missing output_id")?;
            let mut output: OutputConfig = serde_json::from_value(action["output"].clone())
                .map_err(|e| format!("Invalid output config: {e}"))?;
            // The command id is authoritative (see `update_input`). `OutputConfig`
            // carries its id inside the variant, so mirror the REST handler and
            // reject a mismatch rather than rewriting it.
            if output.id() != output_id {
                return Err(CommandError::new(format!(
                    "Command output_id '{output_id}' does not match body id '{}'",
                    output.id()
                )));
            }
            validate_output_edit(&output).map_err(|e| CommandError::from_validation("Invalid output", e))?;
            tracing::info!("Manager command: update output '{output_id}'");
            let mut cfg = app_config.write().await;
            let idx = cfg.outputs.iter().position(|o| o.id() == output_id)
                .ok_or_else(|| format!("Output '{output_id}' not found"))?;
            crate::config::validation::validate_changed_output_delay(Some(&cfg.outputs[idx]), &output)
                .map_err(|e| CommandError::from_validation("Invalid output", e))?;
            validate_port_conflicts_with_output(&cfg, &output)
                .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
            let old_output = cfg.outputs[idx].clone();
            // The stored flag stands: `activate_output` owns it, and a body with
            // no `active` key parses as true. A passive output's edit therefore
            // only persists, and activation later starts the edited definition.
            output.set_active(old_output.active());
            cfg.outputs[idx] = output.clone();
            // Hot-swap on the running flow if the config actually changed.
            // Surface a failed swap to the operator instead of swallowing it
            // with `let _ =`: a silent failure leaves the runtime on the OLD
            // definition (or with no output at all, if remove succeeded but
            // add failed) while the manager believes the edit applied — the
            // exact trap behind "I changed the display connector and nothing
            // happened, had to restart the node".
            let mut swap_error: Option<String> = None;
            if old_output != output
                && let Some(flow_id) = running_flow_listing_output(flow_manager, &cfg, output_id)
                && let Err(e) = flow_manager.replace_output(&flow_id, output.clone()).await
            {
                tracing::warn!("update_output '{output_id}': hot-swap on flow '{flow_id}' failed: {e}");
                swap_error = Some(e.to_string());
            }
            // Persist regardless: config.json is the operator's stated intent
            // and the change still takes effect at the next (re)start even if
            // the live hot-swap failed.
            persist_config(&cfg, config_path, secrets_path).await?;
            if let Some(e) = &swap_error {
                flow_manager.event_sender().emit_output(
                    EventSeverity::Warning, category::FLOW,
                    format!("Output '{output_id}' saved but live hot-swap failed: {e}"),
                    output_id,
                );
                return Err(CommandError::with_code(
                    format!(
                        "output '{output_id}' configuration saved but the running output could \
                         not be restarted with the new settings: {e}"
                    ),
                    "output_hotswap_failed",
                ));
            }
            flow_manager.event_sender().emit_output(
                EventSeverity::Info, category::FLOW,
                format!("Output '{}' updated", output_id), output_id,
            );
            Ok(None)
        }
        "delete_output" => {
            let output_id = action["output_id"].as_str().ok_or("Missing output_id")?;
            tracing::info!("Manager command: delete output '{output_id}'");
            let mut cfg = app_config.write().await;
            if cfg.flow_using_output(output_id).is_some() {
                return Err(CommandError::new(format!("Output '{output_id}' is assigned to a flow — unassign first")));
            }
            let before = cfg.outputs.len();
            cfg.outputs.retain(|o| o.id() != output_id);
            if cfg.outputs.len() == before {
                return Err(CommandError::new(format!("Output '{output_id}' not found")));
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            flow_manager.event_sender().emit_output(
                EventSeverity::Info, category::FLOW,
                format!("Output '{}' deleted", output_id), output_id,
            );
            Ok(None)
        }
        "create_tunnel" => {
            let mut tunnel: TunnelConfig = serde_json::from_value(action["tunnel"].clone())
                .map_err(|e| format!("Invalid tunnel config: {e}"))?;
            tunnel.normalize_relay_addrs();
            // Cheap pre-check so an obviously-clashing tunnel never reaches the
            // runtime at all (NOT authoritative — see the re-check below), plus
            // a snapshot of the definition this upsert may be replacing, so a
            // losing race can put the previous tunnel back.
            //
            // Each secret the command leaves out keeps the one the tunnel
            // holds (`keep_held_secrets`), and what results is validated, a
            // direct tunnel's PSK included, before the upsert tears the
            // running tunnel down (`validate_tunnel_write`).
            let replaced_tunnel = {
                let cfg = app_config.read().await;
                let held = cfg.tunnels.iter().find(|t| t.id == tunnel.id).cloned();
                tunnel.keep_held_secrets(held.as_ref());
                validate_tunnel_write(&tunnel)
                    .map_err(|e| CommandError::from_validation("Invalid tunnel config", e))?;
                validate_port_conflicts_with_tunnel(&cfg, &tunnel)
                    .map_err(|e| CommandError::with_code(e.to_string(), "port_conflict"))?;
                held
            };
            tracing::info!("Manager command: create tunnel '{}'", tunnel.id);
            tunnel_manager
                .create_tunnel(tunnel.clone())
                .await
                .map_err(|e| e.to_string())?;
            // Upsert in config: replace existing entry or append new
            let mut cfg = app_config.write().await;
            // Authoritative check, atomic with the upsert below — see the
            // equivalent comment in `add_output`.
            if let Err(e) = validate_port_conflicts_with_tunnel(&cfg, &tunnel) {
                drop(cfg);
                if let Err(rollback) = tunnel_manager.destroy_tunnel(&tunnel.id).await {
                    tracing::warn!(
                        "Failed to tear down tunnel '{}' after a losing port-conflict \
                         race: {rollback}",
                        tunnel.id
                    );
                }
                // This was an edit, not a create: config still names the old
                // definition, so leave the runtime matching it rather than
                // silently empty until the next restart.
                if let Some(prev) = replaced_tunnel
                    && let Err(restore) = tunnel_manager.create_tunnel(prev).await
                {
                    tracing::error!(
                        "Rolled back tunnel '{}' but could not restore its previous \
                         definition — runtime and config.json now disagree until \
                         restart: {restore}",
                        tunnel.id
                    );
                }
                return Err(CommandError::with_code(e.to_string(), "port_conflict"));
            }
            if let Some(existing) = cfg.tunnels.iter_mut().find(|t| t.id == tunnel.id) {
                *existing = tunnel;
            } else {
                cfg.tunnels.push(tunnel);
            }
            persist_config(&cfg, config_path, secrets_path).await?;
            Ok(None)
        }
        "delete_tunnel" => {
            let tunnel_id = action["tunnel_id"].as_str().ok_or("Missing tunnel_id")?;
            tracing::info!("Manager command: delete tunnel '{tunnel_id}'");
            // Tolerate a tunnel that already self-evicted from the runtime
            // registry (failed to establish): destroy_tunnel returns Ok(false)
            // rather than erroring, so we still reconcile it out of config.json
            // and persist. Otherwise an orphaned entry could never be deleted
            // ("Tunnel not found") and would resurrect on the next restart.
            let was_live = tunnel_manager
                .destroy_tunnel(tunnel_id)
                .await
                .map_err(|e| e.to_string())?;
            let mut cfg = app_config.write().await;
            let before = cfg.tunnels.len();
            cfg.tunnels.retain(|t| t.id != tunnel_id);
            let removed_from_config = cfg.tunnels.len() != before;
            if was_live || removed_from_config {
                persist_config(&cfg, config_path, secrets_path).await?;
            }
            Ok(None)
        }
        "set_bond_uplinks" => {
            // Merge/upsert (or replace) the host-level `bond_uplinks` the
            // shared-leg capacity broker uses, WITHOUT a whole-config round-trip
            // — the edge mutates its own running config so real secrets stay
            // intact (no redaction/clobber hazard). Drives the bonded-link
            // wizard's uplink-capacity capture + the AI configurator's
            // `set_bond_uplinks` action. Applies live on the broker's next tick.
            let replace = action["replace"].as_bool().unwrap_or(false);
            let incoming: Vec<crate::config::models::BondUplinkConfig> = serde_json::from_value(
                action.get("bond_uplinks").cloned().unwrap_or(serde_json::json!([])),
            )
            .map_err(|e| format!("Invalid bond_uplinks: {e}"))?;
            let mut cfg = app_config.write().await;
            if replace {
                cfg.bond_uplinks = incoming;
            } else {
                for u in incoming {
                    if let Some(ex) =
                        cfg.bond_uplinks.iter_mut().find(|x| x.interface == u.interface)
                    {
                        *ex = u;
                    } else {
                        cfg.bond_uplinks.push(u);
                    }
                }
            }
            if let Some(v) = action.get("shared_leg_broker") {
                if v.is_null() {
                    cfg.shared_leg_broker = None;
                } else if let Some(b) = v.as_bool() {
                    cfg.shared_leg_broker = Some(b);
                }
            }
            crate::config::validation::validate_bond_uplinks(&cfg.bond_uplinks)
                .map_err(|e| e.to_string())?;
            persist_config(&cfg, config_path, secrets_path).await?;
            crate::engine::bond_leg_broker::broker()
                .configure(&cfg.bond_uplinks, cfg.shared_leg_broker);
            let n = cfg.bond_uplinks.len();
            drop(cfg);
            tracing::info!("Manager command: set_bond_uplinks → {n} uplink(s), broker enabled={}",
                crate::engine::bond_leg_broker::broker().enabled());
            Ok(Some(serde_json::json!({ "bond_uplinks_count": n })))
        }
        "update_config" => {
            let mut new_config: AppConfig = serde_json::from_value(action["config"].clone())
                .map_err(|e| format!("Invalid config: {e}"))?;

            // Migrate any legacy `tunnel.relay_addr` fields into `relay_addrs`
            // before validation and secret merging.
            for tunnel in &mut new_config.tunnels {
                tunnel.normalize_relay_addrs();
            }

            // The manager doesn't have infrastructure secrets (GetConfig strips
            // node credentials, TLS, and tunnel keys), so merge the node's
            // existing secrets into the incoming config before validation.
            //
            // Drop anything the manager supplied for the node-local fields
            // first. `merge_into` only fills an *absent* value, so without this
            // a push naming `server.auth` explicitly would win and then be
            // committed wholesale below — letting a compromised manager
            // disable this node's own API authentication. See
            // `AppConfig::clear_node_local_secrets` for why the list is
            // narrow (tunnel keys really are manager-supplied).
            let old_config = app_config.read().await.clone();
            new_config.clear_node_local_secrets();
            let existing_secrets = SecretsConfig::extract_from(&old_config);
            existing_secrets.merge_into(&mut new_config);

            // The manager doesn't manage these local-only fields. Preserve the
            // node's existing values so an update_config push doesn't wipe
            // operator-configured local settings.
            if new_config.upgrades.is_none() {
                new_config.upgrades = old_config.upgrades.clone();
            }
            if new_config.monitor.is_none() {
                new_config.monitor = old_config.monitor.clone();
            }
            if new_config.resource_limits.is_none() {
                new_config.resource_limits = old_config.resource_limits.clone();
            }
            if new_config.logging.is_none() {
                new_config.logging = old_config.logging.clone();
            }
            if new_config.nmos_registration.is_none() {
                new_config.nmos_registration = old_config.nmos_registration.clone();
            }
            if new_config.device_name.is_none() {
                new_config.device_name = old_config.device_name.clone();
            }
            // Node tuning is preserved when the push omits it, like the blocks
            // above — but for a sharper reason than "don't lose an operator's
            // setting". `tuning.ingress_dejitter_ms` now ENABLES the ingress
            // de-jitter buffer for raw UDP/RTP inputs with no per-input
            // setpoint, so treating an absent block as "clear it" would let any
            // push that does not carry `tuning` — a device rename, a visual
            // deploy, a config restore, a reconcile retry — silently switch a
            // live buffer off on every such input.
            //
            // Clearing the block is therefore an explicit empty object
            // (`"tuning": {}`), which deserialises to all-`None` and resolves
            // to the built-in defaults, NOT an absent key. The manager's Tuning
            // tab sends `{}` for exactly this reason; see `config/tuning.js`.
            if new_config.tuning.is_none() {
                new_config.tuning = old_config.tuning.clone();
            }

            // Activation is owned by the `activate_input` command, so a
            // whole-config push must not move what is on air. Runs before
            // validation and before the flow diff, so every later stage —
            // including `resolve_flow` on a restart — sees the held value.
            hold_active_inputs(&old_config, &mut new_config);
            // Same rule for outputs, which `activate_output` owns.
            hold_active_outputs(&old_config, &mut new_config);
            // Same rule for the recorder, which `configure_recording` owns.
            hold_recording(&old_config, &mut new_config, &action["config"]);

            // A whole config repairs the Hitless slots earlier releases
            // accepted rather than being refused for them, as at load: the
            // manager may be replaying what it cached before the upgrade.
            let hitless_repairs = crate::config::validation::repair_hitless_slots(&mut new_config);
            // So are the AAC channel counts validation began refusing.
            let aac_repairs = crate::config::validation::repair_aac_channel_counts(&mut new_config);
            // And the RTSP `timeout_secs`; an `rtsp_url` an edit would
            // refuse is kept and reported.
            let rtsp_repairs = crate::config::validation::repair_rtsp_inputs(&mut new_config);
            validate_config(&new_config).map_err(|e| CommandError::from_validation("Invalid config", e))?;
            crate::config::validation::validate_changed_assemblies(&old_config, &new_config)
                .map_err(|e| CommandError::with_code(format!("Invalid config: {e}"), e.code))?;
            crate::config::validation::validate_changed_output_delays(&old_config, &new_config)
                .map_err(|e| CommandError::from_validation("Invalid config", e))?;
            crate::config::validation::validate_changed_bond_legs(&old_config, &new_config)
                .map_err(|e| CommandError::from_validation("Invalid config", e))?;
            // A tunnel the push adds or changes is held to what
            // `create_tunnel` holds it to, before the diff below tears a
            // changed one down to start its new definition.
            crate::config::validation::validate_changed_tunnels(&old_config.tunnels, &new_config.tunnels)
                .map_err(|e| CommandError::from_validation("Invalid config", e))?;
            hitless_repairs.report(flow_manager.event_sender());
            aac_repairs.report(flow_manager.event_sender());
            rtsp_repairs.report(flow_manager.event_sender());
            tracing::info!("Manager command: update_config (diff-based)");

            tracing::info!("Config diff: old={} flows/{} tunnels, new={} flows/{} tunnels",
                old_config.flows.len(), old_config.tunnels.len(),
                new_config.flows.len(), new_config.tunnels.len());

            // Re-apply shared-leg capacity-broker uplinks so bond_uplinks /
            // shared_leg_broker edits take effect on reload (not just at boot).
            // Runs before the flow diff so restarted bonded flows register
            // against the new config; a disable reverts live legs to
            // unconstrained.
            crate::engine::bond_leg_broker::broker()
                .configure(&new_config.bond_uplinks, new_config.shared_leg_broker);

            // Same reason, for the node `tuning` block: without this, a value
            // set on the manager's Tuning tab validated, persisted and echoed
            // back on GetConfig while the running process kept whatever it
            // booted with. The two ingress knobs are read on every input
            // spawn, so re-installing them here is enough for a flow restart —
            // or a hot input swap — to pick them up.
            //
            // The two probe switches are NOT re-applied: the hardware probe
            // runs once at startup and there is nothing to re-run. Changing
            // one raises a Warning so the operator is told the node needs a
            // restart instead of being left to infer it from an unchanged
            // Resources card.
            {
                let (tuning, _) = crate::config::env_compat::resolve_tuning(new_config.tuning.as_ref());
                crate::engine::ingress_dejitter::install_node_defaults(
                    crate::engine::ingress_dejitter::IngressDejitterDefaults {
                        dejitter_ms: tuning.ingress_dejitter_ms,
                        residence_ms: tuning.ingress_residence_ms,
                    },
                );
                // Same re-install reasoning as the ingress pair: read at input
                // spawn, so a push reaches the next spawned media player (and
                // the next health tick's capability list) without a restart.
                crate::engine::input_media_player::controller::install_media_player_defaults(
                    crate::engine::input_media_player::controller::MediaPlayerDefaults {
                        controller: tuning.media_player_controller,
                        pcr_deadlines: tuning.media_player_pcr_deadlines,
                    },
                );
                let (old_tuning, _) =
                    crate::config::env_compat::resolve_tuning(old_config.tuning.as_ref());
                if old_tuning.probe_session_limits != tuning.probe_session_limits
                    || old_tuning.probe_4k != tuning.probe_4k
                {
                    let msg = format!(
                        "tuning.probe_session_limits / tuning.probe_4k changed \
                         (session_limits {} → {}, probe_4k {} → {}). The hardware \
                         session-capacity probe runs once at node start, so this \
                         takes effect at the node's next restart.",
                        old_tuning.probe_session_limits,
                        tuning.probe_session_limits,
                        old_tuning.probe_4k,
                        tuning.probe_4k
                    );
                    tracing::warn!("{msg}");
                    flow_manager.event_sender().emit_with_details(
                        crate::manager::events::EventSeverity::Warning,
                        crate::manager::events::category::CONFIG,
                        msg,
                        None,
                        serde_json::json!({
                            "error_code": "tuning_requires_restart",
                            "fields": ["tuning.probe_session_limits", "tuning.probe_4k"],
                        }),
                    );
                }
            }

            // --- Diff flows ---
            let old_flow_map: HashMap<&str, &FlowConfig> =
                old_config.flows.iter().map(|f| (f.id.as_str(), f)).collect();
            let new_flow_map: HashMap<&str, &FlowConfig> =
                new_config.flows.iter().map(|f| (f.id.as_str(), f)).collect();

            // Removed flows: in old but not in new
            for &id in old_flow_map.keys() {
                if !new_flow_map.contains_key(id) {
                    tracing::info!("Config diff: removing flow '{id}'");
                    let _ = flow_manager.destroy_flow(id).await;
                }
            }

            // Takes the reconciler was forced to perform because a push deleted
            // the input that was on air. Collected here rather than applied in
            // place because `new_flow_map` holds an immutable borrow of
            // `new_config` for the whole loop; applied below, before the config
            // is persisted (#87).
            let mut forced_actives: Vec<(String, String)> = Vec::new();
            // Inputs the push adds to a running flow that the engine refused:
            // left out of their flows before the config is persisted, the
            // push then failing with the engine's code. Collected for the
            // same borrow.
            let mut refused_adds: Vec<RefusedAdd> = Vec::new();
            // What a flow's turn holds back while another running flow still
            // holds what it needs; see below.
            let mut held = HeldBack::default();

            // Added or changed flows: the disabled first, then those that run
            // in the order a boot starts them (a flow owning an input another
            // flow's assembly reads ahead of that flow). A disabled flow is
            // only ever stopped here, and validation holds inputs and outputs
            // unique among the enabled flows alone, so a push that turns one
            // flow off and another on over the same input or output stops the
            // first before the second binds it. Stopped after, the first held
            // the port the second's start needed, and its stop then took the
            // second's input publisher out of the registry.
            //
            // A push can also move an input from one running flow to another,
            // or an address an input binds, and list the flow gaining it
            // first. That flow adds the input, swaps a member onto the
            // address, or starts, once the flow holding it (an input of the
            // id, or one binding the address) has let it go, not before
            // (edge#244): at the end of every turn what was held back is made
            // where its holder has let go ([`drain_held_back`]). A flow whose
            // input on air goes waits to take it off air while the member to
            // go on air in its place is held back so, or binds the address
            // of the input on air. A flow waiting so on itself, and flows
            // waiting on each other so, each to take on air the input on air
            // in the next, are settled after the last turn by rebuilding one
            // of them with the member its take waits for on air: a flow
            // waiting on itself first, then the first of a cycle in start
            // order ([`settle_held_back`]). Taken on while the
            // other flow still ran it, a port-binding input met its own port
            // and ended, and the other flow's removal of it then took the new
            // owner's input publisher out of the registry.
            let in_start_order: Vec<&FlowConfig> = new_config
                .flows
                .iter()
                .filter(|f| !f.enabled)
                .chain(new_config.flows_in_start_order())
                .collect();
            let start_order: Vec<&str> = in_start_order.iter().map(|f| f.id.as_str()).collect();
            for new_flow in in_start_order {
                let id = new_flow.id.as_str();
                let was_running = flow_manager.is_running(id);
                match old_flow_map.get(id) {
                    None => {
                        // Brand-new flow
                        if new_flow.enabled {
                            tracing::info!("Config diff: creating new flow '{id}'");
                            match new_config.resolve_flow(new_flow) {
                                Ok(resolved) => {
                                    start_or_hold(
                                        flow_manager,
                                        _webrtc_sessions,
                                        &mut held,
                                        resolved,
                                        StartKind::New,
                                    )
                                    .await
                                }
                                Err(e) => tracing::warn!("Failed to resolve new flow '{id}': {e}"),
                            }
                        }
                    }
                    Some(&old_flow) => {
                        // Flow exists in both old and new config
                        let should_run = new_flow.enabled;

                        if was_running && !should_run {
                            // Was running, now disabled → stop
                            tracing::info!("Config diff: disabling flow '{id}'");
                            let _ = flow_manager.destroy_flow(id).await;
                        } else if !was_running && should_run {
                            // Was stopped, now enabled → start
                            tracing::info!("Config diff: enabling flow '{id}'");
                            match new_config.resolve_flow(new_flow) {
                                Ok(resolved) => {
                                    start_or_hold(
                                        flow_manager,
                                        _webrtc_sessions,
                                        &mut held,
                                        resolved,
                                        StartKind::Enabled,
                                    )
                                    .await
                                }
                                Err(e) => tracing::warn!("Failed to resolve flow '{id}': {e}"),
                            }
                        } else if was_running && should_run {
                            // Both running — check what changed. Only fields
                            // bound into the running task graph force a
                            // restart; rename and thumbnail/media_analysis
                            // toggles just persist (they take effect at next
                            // start-up, since mid-flight subscriber toggle
                            // is not yet wired through FlowManager).
                            let input_changed = input_set_changed(&old_flow.input_ids, &new_flow.input_ids);
                            // Members whose *definition* changed. The roster
                            // diff below only reconciles which ids belong, so
                            // without this an edit to an input that stayed a
                            // member was persisted and never applied. An input
                            // the flow gains is the roster diff's, with its
                            // new definition, edited or not.
                            let edited_inputs = changed_input_definitions(
                                &old_flow.input_ids,
                                &new_flow.input_ids,
                                &old_config.inputs,
                                &new_config.inputs,
                            );
                            // Same predicate the `update_flow` command uses, so
                            // the two routes cannot disagree about what a
                            // running flow has to be rebuilt for.
                            let restart_fields =
                                flow_fields_requiring_restart(old_flow, new_flow);
                            let flow_restart_required = !restart_fields.is_empty();
                            let persist_only_meta_changed = old_flow.name != new_flow.name
                                || old_flow.media_analysis != new_flow.media_analysis
                                || old_flow.thumbnail != new_flow.thumbnail
                                || old_flow.thumbnail_interval_secs != new_flow.thumbnail_interval_secs;
                            if persist_only_meta_changed
                                && !(input_changed
                                    || flow_restart_required
                                    || !edited_inputs.is_empty())
                            {
                                tracing::info!(
                                    "Config diff: flow '{id}' metadata-only change — persisting without restart; thumbnail/media_analysis settings apply at next flow restart"
                                );
                            }

                            // A saved-roster change that adds or removes an
                            // input a Hitless slot reads falls back to a full
                            // restart, as on the `update_flow` route; every
                            // other input-set change uses the surgical
                            // add/remove path so outputs keep running, a
                            // saved leg that is not running included.
                            let input_touches_hitless = if input_changed {
                                input_delta_touches_hitless(
                                    flow_manager,
                                    id,
                                    &old_flow.input_ids,
                                    &new_flow.input_ids,
                                )
                                .await
                            } else {
                                false
                            };

                            // An edited member is swapped in place where the
                            // engine allows it, so re-pointing a standby input
                            // no longer takes the on-air one off air with it.
                            let restart_covers_edits = flow_restart_required
                                || input_touches_hitless
                                || edited_includes_active_input(
                                    &edited_inputs,
                                    &old_config.inputs,
                                );
                            // A new definition another running flow still
                            // holds the address of is held back, not swapped.
                            let (unswappable_inputs, held_swaps) =
                                if edited_inputs.is_empty() || restart_covers_edits {
                                    (edited_inputs.clone(), Vec::new())
                                } else {
                                    replace_edited_inputs(
                                        flow_manager,
                                        id,
                                        &edited_inputs,
                                        &new_config.inputs,
                                        _webrtc_sessions,
                                    )
                                    .await
                                };
                            let swaps_held: std::collections::HashSet<String> =
                                held_swaps.iter().map(|swap| swap.def.id.clone()).collect();
                            held.adds.extend(held_swaps);
                            let force_restart = input_touches_hitless
                                || flow_restart_required
                                || !unswappable_inputs.is_empty();

                            // What the surgical reconcile below could not apply
                            // in place. Both halves report into these and the
                            // escalation after the chain is shared — the same
                            // shape the per-flow `update_flow` route uses, and
                            // for the same reason: an output-only edit against a
                            // flow that is between lives needs exactly the
                            // rebuild an input edit does.
                            let mut unreconciled_inputs: Vec<String> = Vec::new();
                            let mut outputs_deferred = false;

                            if force_restart {
                                tracing::info!(
                                    "Config diff: restarting flow '{id}' (input_touches_hitless={input_touches_hitless}, fields changed=[{}], inputs needing restart=[{}])",
                                    restart_fields.join(", "),
                                    unswappable_inputs.join(", ")
                                );
                                let _ = flow_manager.destroy_flow(id).await;
                                held.purge(id);
                                match new_config.resolve_flow(new_flow) {
                                    Ok(resolved) => {
                                        start_or_hold(
                                            flow_manager,
                                            _webrtc_sessions,
                                            &mut held,
                                            resolved,
                                            StartKind::Restart,
                                        )
                                        .await
                                    }
                                    Err(e) => tracing::warn!("Failed to resolve flow '{id}': {e}"),
                                }
                            } else if input_changed {
                                tracing::info!(
                                    "Config diff: flow '{id}' surgical input + output reconcile (inputs: {} → {}, outputs: {} → {})",
                                    old_flow.input_ids.len(),
                                    new_flow.input_ids.len(),
                                    old_flow.output_ids.len(),
                                    new_flow.output_ids.len(),
                                );
                                let (
                                    InputDiffOutcome {
                                        unreconciled,
                                        forced_active,
                                        refused_adds: refused,
                                    },
                                    held_adds,
                                    waiting,
                                ) = reconcile_inputs(
                                    flow_manager,
                                    id,
                                    &new_flow.input_ids,
                                    &new_config.inputs,
                                    _webrtc_sessions,
                                    Some(&swaps_held),
                                    is_assembled(new_flow),
                                )
                                .await;
                                refused_adds.extend(refused);
                                held.adds.extend(held_adds);
                                held.takes.extend(waiting);
                                // Same write-back as the per-flow route. This
                                // one matters more: `new_config` is what gets
                                // persisted below, so without it the drift
                                // ships (#87).
                                if let Some(survivor) = forced_active {
                                    forced_actives.push((id.to_string(), survivor));
                                }
                                outputs_deferred = diff_outputs_with_configs(
                                    flow_manager,
                                    id,
                                    &new_flow.output_ids,
                                    &old_config,
                                    &new_config,
                                )
                                .await
                                .deferred_to_restart;
                                unreconciled_inputs = unreconciled;
                            } else {
                                // Roster unchanged — any definition edit was
                                // already swapped in place above; reconcile
                                // outputs against the runtime.
                                tracing::info!(
                                    "Config diff: flow '{id}' roster unchanged ({} input definition edit(s) applied in place), reconciling outputs (config old→new: {} → {})",
                                    edited_inputs.len(),
                                    old_flow.output_ids.len(),
                                    new_flow.output_ids.len(),
                                );
                                outputs_deferred = diff_outputs_with_configs(
                                    flow_manager,
                                    id,
                                    &new_flow.output_ids,
                                    &old_config,
                                    &new_config,
                                )
                                .await
                                .deferred_to_restart;
                            }

                            // Same escalation as the per-flow update path:
                            // an input the engine kept is an input this
                            // config push did not actually apply, and a
                            // deferred output reconcile is a push the
                            // runtime never saw at all. Rebuild the flow
                            // from the config rather than leave the two
                            // disagreeing.
                            if !unreconciled_inputs.is_empty() || outputs_deferred {
                                let why = if unreconciled_inputs.is_empty() {
                                    "the output reconcile found no runtime to diff against"
                                        .to_string()
                                } else {
                                    format!(
                                        "inputs [{}] could not be reconciled in place",
                                        unreconciled_inputs.join(", ")
                                    )
                                };
                                tracing::warn!(
                                    "Config diff: flow '{id}' restarting — {why}"
                                );
                                rebuild_flow(
                                    flow_manager,
                                    _webrtc_sessions,
                                    &new_config,
                                    new_flow,
                                    &refused_adds,
                                    None,
                                    &mut held,
                                )
                                .await;
                            }
                        }
                        // else: !was_running && !should_run → no-op
                    }
                }
                drain_held_back(
                    flow_manager,
                    _webrtc_sessions,
                    &new_config,
                    &mut held,
                    &mut forced_actives,
                    &mut refused_adds,
                )
                .await;
            }
            settle_held_back(
                flow_manager,
                _webrtc_sessions,
                &new_config,
                &start_order,
                &mut held,
                &mut forced_actives,
                &mut refused_adds,
            )
            .await;

            // Now that `new_flow_map`'s borrow is done, record every forced Take
            // into the config that is about to be written. Without this the push
            // persists a member set in which no input is active, and the flow's
            // next restart comes up black while reporting healthy (#87).
            drop(new_flow_map);
            drop(old_flow_map);
            for (flow_id, survivor) in &forced_actives {
                apply_forced_active(&mut new_config, flow_id, survivor);
            }
            for flow in &mut new_config.flows {
                RefusedAdd::leave_out(&refused_adds, flow);
            }

            // --- Diff tunnels ---
            let old_tunnel_map: HashMap<&str, &TunnelConfig> =
                old_config.tunnels.iter().map(|t| (t.id.as_str(), t)).collect();
            let new_tunnel_map: HashMap<&str, &TunnelConfig> =
                new_config.tunnels.iter().map(|t| (t.id.as_str(), t)).collect();

            // Removed tunnels
            for &id in old_tunnel_map.keys() {
                if !new_tunnel_map.contains_key(id) {
                    tracing::info!("Config diff: removing tunnel '{id}'");
                    let _ = tunnel_manager.destroy_tunnel(id).await;
                }
            }

            // Added or changed tunnels
            for (&id, &new_tunnel) in &new_tunnel_map {
                match old_tunnel_map.get(id) {
                    None => {
                        tracing::info!("Config diff: creating new tunnel '{id}'");
                        if let Err(e) = tunnel_manager.create_tunnel(new_tunnel.clone()).await {
                            tracing::warn!("Failed to start new tunnel '{id}': {e}");
                        }
                    }
                    Some(&old_tunnel) => {
                        if old_tunnel != new_tunnel {
                            tracing::warn!("Config diff: RESTARTING tunnel '{id}' — old: {:?}, new: {:?}",
                                serde_json::to_value(old_tunnel).ok(), serde_json::to_value(new_tunnel).ok());
                            let _ = tunnel_manager.destroy_tunnel(id).await;
                            if let Err(e) = tunnel_manager.create_tunnel(new_tunnel.clone()).await {
                                tracing::warn!("Failed to restart tunnel '{id}': {e}");
                            }
                        } else {
                            tracing::info!("Config diff: tunnel '{id}' unchanged");
                        }
                    }
                }
            }

            // Apply new config and persist
            {
                let mut cfg = app_config.write().await;
                // The hold above read a copy taken when the push began, and the
                // diff held no guard, so a press can have landed since. Its flag
                // stands; the runtime may disagree until the next push or press
                // reconciles it.
                hold_active_outputs(&cfg, &mut new_config);
                cfg.inputs = new_config.inputs.clone();
                cfg.outputs = new_config.outputs.clone();
                cfg.flows = new_config.flows.clone();
                cfg.tunnels = new_config.tunnels.clone();
                cfg.server = new_config.server.clone();
                cfg.monitor = new_config.monitor.clone();
                cfg.flow_groups = new_config.flow_groups.clone();
                cfg.device_name = new_config.device_name.clone();
                cfg.resource_limits = new_config.resource_limits.clone();
                // Cellular monitoring uplinks (RutOS routers). The slow poller
                // reads these from the live AppConfig each cycle; without this
                // copy a manager-added uplink is parsed + ACKed but silently
                // dropped on apply (never reaches the poller or config.json).
                cfg.cellular_uplinks = new_config.cellular_uplinks.clone();
                // Starlink dish telemetry sources — same live-poller + silent-drop
                // class as cellular_uplinks above; the poller re-reads these from
                // the live AppConfig each cycle.
                cfg.starlink_uplinks = new_config.starlink_uplinks.clone();
                // Shared-leg broker config — same silent-drop class. `configure()`
                // was already re-applied live above, but without copying these the
                // in-memory config + config.json keep the OLD value, so a UI
                // add/edit/remove of a policy cap (or the broker toggle) is ACKed
                // yet reverts on the next config fetch / restart.
                cfg.bond_uplinks = new_config.bond_uplinks.clone();
                cfg.shared_leg_broker = new_config.shared_leg_broker;
                // Same silent-drop class as cellular_uplinks above: these were
                // restored-if-None from old_config earlier, but a manager-pushed
                // NEW value must also be applied here or it's ACKed yet lost.
                cfg.logging = new_config.logging.clone();
                cfg.nmos_registration = new_config.nmos_registration.clone();
                cfg.upgrades = new_config.upgrades.clone();
                // Node tuning — the same silent-drop class again, and the one
                // that hurts most now that the block actually does something.
                // `install_node_defaults` above applies it to the LIVE policy,
                // so a push visibly changes the media path; without this copy
                // the value never reaches `AppConfig` or `config.json`, so
                // `GetConfig` echoes whatever the node booted with, the Tuning
                // tab says "saved" and then reads back blank, and the change is
                // gone at the next restart with the node's real ingress policy
                // recorded nowhere.
                //
                // Deliberately a straight copy, NOT restore-if-None like
                // `logging` / `upgrades` above: the UI clears the block with
                // `delete cfg.tuning`, so preserving an absent one would make
                // it un-clearable.
                cfg.tuning = new_config.tuning.clone();
                if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                    tracing::error!("Failed to persist config after manager command: {e}");
                    tunnel_manager.event_sender().emit(
                        EventSeverity::Warning,
                        category::CONFIG,
                        format!("Failed to persist configuration: {e}"),
                    );
                    // Surface the failure to the manager rather than acking
                    // success: the diff was applied to the live engine + the
                    // in-memory config, but config.json on disk is now stale, so
                    // a restart would revert it (e.g. resurrect a removed
                    // tunnel) — the same Issue-16 divergence the dedicated
                    // create/delete_tunnel handlers now guard against.
                    return Err(CommandError::with_code(
                        format!("config change applied in memory but failed to persist to disk: {e}"),
                        "config_persist_failed",
                    ));
                }
            }

            tunnel_manager.event_sender().emit(
                EventSeverity::Info,
                category::CONFIG,
                "Configuration updated",
            );

            if !refused_adds.is_empty() {
                return Err(refused_adds_error(&refused_adds));
            }
            Ok(None)
        }
        // ── SMPTE ST 2110 read commands ──
        //
        // Edges connect outbound to the manager over WS, typically behind
        // NAT, so the manager can't call the edge's REST `/x-nmos/`
        // endpoints directly. These WS commands are the data path the
        // manager uses instead. For each, we read the live state from the
        // globally-registered handle (set at startup) and return it as
        // `data` on the command ack. Unknown/unregistered state returns an
        // empty object rather than failing — the UI handles "no data".
        "get_audio_channel_map" => {
            let data = match crate::engine::audio_transcode::subscribe_global_is08() {
                Some(rx) => {
                    let snapshot = rx.borrow().clone();
                    serde_json::to_value(&*snapshot).unwrap_or_else(|_| serde_json::json!({}))
                }
                None => serde_json::json!({}),
            };
            Ok(Some(data))
        }
        // ── Cellular monitoring: one-shot reachability probe ──
        // Powers the manager UI "Test reachability" button: builds a transient
        // RutOS source from the supplied (or stored) credentials, performs
        // login + modem-status fetch, and returns pass/fail with the exact
        // cause — so creds / API access are validated at config time instead of
        // save-and-pray.
        "test_cellular_uplink" => {
            use crate::config::models::CellularUplinkConfig;
            let interface = action["interface"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("test")
                .to_string();
            let address = action["address"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("test_cellular_uplink: missing 'address'")?
                .to_string();
            let username = action["username"].as_str().map(|s| s.to_string());
            // Password: use the supplied one; if blank, fall back to the stored
            // secret for this interface (edit-mode "leave blank to keep").
            let mut password = action["password"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if password.is_none() {
                let cfg = app_config.read().await;
                password = cfg
                    .cellular_uplinks
                    .iter()
                    .find(|u| u.interface == interface)
                    .and_then(|u| u.password.clone());
            }
            let probe = CellularUplinkConfig {
                interface: interface.clone(),
                kind: "rutos".to_string(),
                scheme: action["scheme"].as_str().unwrap_or("https").to_string(),
                address,
                api: action["api"].as_str().unwrap_or("ubus").to_string(),
                username,
                password,
                verify_tls: action["verify_tls"].as_bool().unwrap_or(false),
                cert_fingerprint: action["cert_fingerprint"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            };
            let sources =
                crate::util::cellular::rutos::build_sources(std::slice::from_ref(&probe));
            let src = sources
                .values()
                .next()
                .ok_or("test_cellular_uplink: could not build probe (check interface/address)")?;
            let result = match src.sample().await {
                Ok(m) => serde_json::json!({
                    "ok": true,
                    "operator": m.operator,
                    "access_tech": m.access_tech,
                    "band": m.band,
                    "signal": m.signal,
                    "state": m.state,
                }),
                Err(reason) => serde_json::json!({ "ok": false, "error": reason }),
            };
            Ok(Some(result))
        }
        // Probe a Starlink dish's reachability without persisting — mirrors
        // `test_cellular_uplink`. Runs one `get_status` gRPC round-trip against
        // the supplied (or stored) address and returns the decoded link state or
        // the failure cause, so the dish endpoint / route are validated at config
        // time instead of save-and-pray.
        "test_starlink_uplink" => {
            use crate::config::models::StarlinkUplinkConfig;
            let interface = action["interface"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("test")
                .to_string();
            let address = action["address"]
                .as_str()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::config::models::DEFAULT_DISH_ADDR)
                .to_string();
            let source_address = action["source_address"]
                .as_str()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let probe = StarlinkUplinkConfig {
                interface,
                address,
                source_address,
                gateway: None,
            };
            let sources = crate::util::starlink::grpc::build_sources(std::slice::from_ref(&probe));
            let src = sources
                .values()
                .next()
                .ok_or("test_starlink_uplink: could not build probe (check interface/address)")?;
            let result = match src.sample().await {
                Ok(m) => serde_json::json!({
                    "ok": true,
                    "state": m.state,
                    "software_version": m.software_version,
                    "hardware_version": m.hardware_version,
                    "device_id": m.device_id,
                    "obstruction_fraction": m.obstruction_fraction,
                    "pop_ping_latency_ms": m.pop_ping_latency_ms,
                    "pop_ping_drop_rate": m.pop_ping_drop_rate,
                    "downlink_bps": m.downlink_bps,
                    "uplink_bps": m.uplink_bps,
                    "bars": m.bars,
                    "alerts": m.alerts,
                }),
                Err(reason) => serde_json::json!({ "ok": false, "error": reason }),
            };
            Ok(Some(result))
        }
        // ── Cellular control: wake / connect a host-owned USB-modem bond leg ──
        // The cellular telemetry path is read-only and the edge can't drive
        // ModemManager directly (polkit Device.Control denies a headless
        // service). Instead the edge drops a request file that the opt-in root
        // keep-alive daemon (bilbycast-cellular-modem.service) executes, then
        // reports back the result. See docs/cellular.md ("request/execute
        // split"). The edge gains no modem privilege — it only touches a
        // bilbycast-owned file. Gated by the `cellular-control` capability.
        "wake_uplink" => {
            let interface = action["interface"]
                .as_str()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or("wake_uplink: missing 'interface'")?;
            crate::config::validation::validate_interface_name(interface, "wake_uplink")
                .map_err(|e| e.to_string())?;
            // Optional APN override — the operator can fix a wrong APN from the
            // UI; the keeper's env-file APN is the fallback when this is unset.
            // Validated (incl. as an injection guard — it reaches the keeper's
            // request file + mmcli --simple-connect arg).
            let apn = action["apn"]
                .as_str()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            if let Some(a) = apn {
                crate::config::validation::validate_apn(a, "wake_uplink")
                    .map_err(|e| e.to_string())?;
            }
            let outcome = crate::util::cellular::request_wake(interface, apn).await?;
            Ok(Some(serde_json::to_value(&outcome).unwrap_or_default()))
        }
        // ── Bond leg pre-flight test (zero-impact usability check) ──
        // Powers the manager UI "Test leg" button. Validates that a bond
        // leg is correctly wired (NIC up, source IP present, egresses the
        // intended interface and doesn't collapse onto the default route,
        // first-hop reachable) WITHOUT putting any media on the wire and
        // WITHOUT touching a live BondSocket/scheduler/route — so it is
        // safe to run even while the bond is carrying live traffic. The
        // active throughput probe (Phase 2) is idle-gated and lives
        // elsewhere. See engine::bond_leg_test + the bonding project's
        // docs/leg-bandwidth-test.md.
        "test_bond_leg" => {
            use crate::config::models::BondPathTransportConfig;
            let transport: BondPathTransportConfig =
                serde_json::from_value(action["transport"].clone())
                    .map_err(|e| format!("test_bond_leg: invalid 'transport': {e}"))?;
            let mode = action["mode"].as_str().unwrap_or("usability");
            match mode {
                // ── Phase 1: usability (zero packets) ──
                "usability" => {
                    let leg_live = action["leg_live"].as_bool().unwrap_or(false);
                    let report = tokio::task::spawn_blocking(move || {
                        crate::engine::bond_leg_test::test_leg(&transport, leg_live)
                    })
                    .await
                    .map_err(|e| format!("test_bond_leg: probe task failed: {e}"))?;
                    Ok(Some(serde_json::to_value(&report).unwrap_or_default()))
                }
                // ── Phase 2: active probe against a peer responder ──
                "reachability" | "capacity" => {
                    use crate::engine::bond_leg_probe::{self, CapacityOpts, ProbeMode};
                    let responder_str = action["responder"].as_str().ok_or(
                        "test_bond_leg: 'responder' (ip:port) is required for reachability/capacity mode",
                    )?;
                    let responder: std::net::SocketAddr = responder_str.parse().map_err(|_| {
                        format!("test_bond_leg: invalid responder address '{responder_str}'")
                    })?;
                    let net = crate::engine::bond_leg_test::normalize(&transport);
                    let pm = if mode == "capacity" {
                        ProbeMode::Capacity
                    } else {
                        ProbeMode::Reachability
                    };
                    // Zero-impact gate: refuse a capacity ramp that would
                    // share a physical link with a running bonded flow.
                    if pm == ProbeMode::Capacity {
                        let busy = bond_leg_probe::busy_keys();
                        if let Some(reason) = bond_leg_probe::capacity_conflict(&net, &busy) {
                            return Err(CommandError::with_code(
                                format!("capacity probe refused (would affect live traffic): {reason}"),
                                "bond_leg_test_unsafe_link_busy",
                            ));
                        }
                    }
                    let dur = action["duration_secs"].as_u64().unwrap_or(8).clamp(1, 60);
                    let max_bps = action["max_bitrate_bps"].as_u64().filter(|v| *v > 0);
                    let opts = CapacityOpts {
                        duration: std::time::Duration::from_secs(dur),
                        max_bps,
                        ..CapacityOpts::default()
                    };
                    let report = bond_leg_probe::run_leg_probe(net, responder, pm, opts).await;
                    Ok(Some(serde_json::to_value(&report).unwrap_or_default()))
                }
                other => Err(CommandError::new(format!(
                    "test_bond_leg: unknown mode '{other}' (use usability | reachability | capacity)"
                ))),
            }
        }
        // ── Bond probe responder (the cooperating far end for a capacity
        //    test). Stateless echo on its own socket/port; auto-expires;
        //    isolated from every live media socket. ──
        "start_bond_probe_responder" => {
            let bind_str = action["bind"].as_str().unwrap_or("0.0.0.0:0");
            let bind: std::net::SocketAddr = bind_str
                .parse()
                .map_err(|_| format!("start_bond_probe_responder: invalid bind '{bind_str}'"))?;
            let dur = action["duration_secs"].as_u64().unwrap_or(30).clamp(1, 120);
            let port = crate::engine::bond_leg_probe::start_responder(
                bind,
                std::time::Duration::from_secs(dur),
            )
            .await?;
            Ok(Some(serde_json::json!({
                "ok": true,
                "port": port,
                "bind": bind_str,
                "expires_in_secs": dur,
            })))
        }
        "stop_bond_probe_responder" => {
            let port = action["port"]
                .as_u64()
                .filter(|p| *p <= u16::MAX as u64)
                .ok_or("stop_bond_probe_responder: valid 'port' required")?
                as u16;
            let stopped = crate::engine::bond_leg_probe::stop_responder(port);
            Ok(Some(serde_json::json!({ "ok": true, "stopped": stopped })))
        }
        // ── Media library commands (file-backed media-player input) ──
        "list_media" => {
            let files = crate::media::MediaLibrary::list()
                .await
                .map_err(|e| format!("list_media failed: {e}"))?;
            Ok(Some(serde_json::json!({ "files": files })))
        }
        "scan_media" => {
            // Probe a media-library file's PAT to enumerate its programs.
            // Powers the media-player input UI's program-picker dropdown
            // so an operator never has to guess program numbers when
            // down-selecting an MPTS to a single program.
            let name = action["name"]
                .as_str()
                .ok_or("scan_media: missing 'name'")?;
            let result = crate::media::MediaLibrary::scan_programs(name)
                .await
                .map_err(|e| format!("scan_media failed: {e}"))?;
            Ok(Some(serde_json::to_value(&result).unwrap_or_default()))
        }
        "inspect_media" => {
            // Return the content-derived asset manifest for one library file
            // (plan Phase 1). Cache-backed: cheap on a fresh sidecar, probes
            // only when the file is new or changed. `manifest: null` means the
            // file is not in the library; an unsupported/unreadable file still
            // returns a manifest whose `probe_state` carries the reason, so
            // the manager can render an actionable badge either way.
            let name = action["name"]
                .as_str()
                .ok_or("inspect_media: missing 'name'")?;
            let m = crate::media::MediaLibrary::manifest(name)
                .await
                .map_err(|e| format!("inspect_media failed: {e}"))?;
            Ok(Some(serde_json::json!({ "manifest": m })))
        }
        "reprobe_media" => {
            // Force a fresh probe, replacing any cached manifest sidecar
            // (operator/admin "Re-probe" affordance, plan §6.3).
            let name = action["name"]
                .as_str()
                .ok_or("reprobe_media: missing 'name'")?;
            let m = crate::media::MediaLibrary::refresh_manifest(name)
                .await
                .map_err(|e| format!("reprobe_media failed: {e}"))?;
            Ok(Some(serde_json::json!({ "manifest": m })))
        }
        "plan_media_playlist" => {
            // Classify every adjacent boundary of a proposed playlist (plan
            // Phase 2) so the manager can show per-boundary compatibility and
            // block save/start on an unsupported splice before playout. The
            // edge remains the authority. Input: an ordered `sources` array
            // (`[{name}, …]`), `loop_playback`, and an optional `policy`.
            use crate::engine::input_media_player::planner;

            let sources = action["sources"]
                .as_array()
                .ok_or("plan_media_playlist: missing 'sources' array")?;
            // Same bound the config validator enforces on a real playlist —
            // without it an oversized array drives that many manifest probes.
            if sources.len() > 256 {
                return Err(CommandError::new(format!(
                    "plan_media_playlist: 'sources' must contain 1-256 entries (got {})",
                    sources.len()
                )));
            }
            let loop_playback = action["loop_playback"].as_bool().unwrap_or(true);
            // Reject a malformed policy rather than silently defaulting. Every
            // other structured parameter in this dispatcher uses `map_err(..)?`;
            // swallowing the error here would degrade to the permissive Native
            // mode and flip the authoritative `valid` / `requires_transcode`
            // answer in the lenient direction — on the one command whose own
            // contract is "the edge remains the authority". A US-spelled
            // "normalized" against this edge's "normalised" is exactly that
            // case: a hard parse failure, not a near miss.
            let policy: planner::PlaybackPolicy = match action.get("policy") {
                None | Some(serde_json::Value::Null) => planner::PlaybackPolicy::default(),
                Some(p) => serde_json::from_value(p.clone()).map_err(|e| {
                    CommandError::new(format!("plan_media_playlist: invalid 'policy': {e}"))
                })?,
            };

            // Resolve each entry's manifest (cache-or-probe). A missing /
            // unreadable file yields `None`, which the planner classifies as
            // a Missing entry + Unsupported boundary rather than erroring the
            // whole command.
            let mut manifests = Vec::with_capacity(sources.len());
            // Each entry's `MediaPlayerSource::Ts { program_number }`. The
            // runtime down-selects an MPTS to this program before publishing,
            // so the planner has to classify against the same one — without
            // it, two entries pointing at the same mux with different program
            // numbers resolve one manifest twice and compare it to itself.
            let mut programs: Vec<Option<u16>> = Vec::with_capacity(sources.len());
            for s in sources {
                let name = s["name"].as_str().unwrap_or("");
                programs.push(
                    s["program_number"]
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|p| *p > 0),
                );
                if name.is_empty() {
                    manifests.push(None);
                    continue;
                }
                let m = crate::media::MediaLibrary::manifest(name).await.unwrap_or(None);
                manifests.push(m);
            }

            let planned = planner::plan_playlist(&manifests, &programs, loop_playback, &policy);
            Ok(Some(serde_json::to_value(&planned).unwrap_or_default()))
        }
        "upload_media_chunk" => {
            let name = action["name"]
                .as_str()
                .ok_or("upload_media_chunk: missing 'name'")?
                .to_string();
            let chunk_index = action["chunk_index"]
                .as_u64()
                .ok_or("upload_media_chunk: missing or invalid 'chunk_index'")?
                as u32;
            let total_chunks = action["total_chunks"]
                .as_u64()
                .ok_or("upload_media_chunk: missing or invalid 'total_chunks'")?
                as u32;
            let total_bytes = action["total_bytes"]
                .as_u64()
                .ok_or("upload_media_chunk: missing or invalid 'total_bytes'")?;
            let data_b64 = action["data_b64"]
                .as_str()
                .ok_or("upload_media_chunk: missing 'data_b64'")?;
            let progress = crate::media::global()
                .apply_chunk(&name, chunk_index, total_chunks, total_bytes, data_b64)
                .await
                .map_err(|e| format!("upload_media_chunk failed: {e}"))?;
            Ok(Some(serde_json::to_value(&progress).unwrap_or_default()))
        }
        "delete_media" => {
            let name = action["name"]
                .as_str()
                .ok_or("delete_media: missing 'name'")?;
            let removed = crate::media::MediaLibrary::delete(name)
                .await
                .map_err(|e| format!("delete_media failed: {e}"))?;
            Ok(Some(serde_json::json!({ "deleted": removed })))
        }
        "get_nmos_state"
        | "get_ptp_state"
        | "get_sdp_document"
        | "set_audio_channel_map" => {
            // Remaining ST 2110 read commands still use their canonical
            // endpoints: `/ptp` is served from the manager's own
            // `ptp_state_cache` (populated from stats ingestion), the
            // others are typically consumed by external NMOS controllers
            // talking to the edge's `/x-nmos/` REST API directly. Return
            // an explicit "use REST endpoint" marker so any WS caller
            // sees a diagnostic rather than silent empty success.
            Ok(Some(serde_json::json!({
                "status": "use_rest_endpoint",
                "hint": "This command is intentionally unpopulated on the WS path. Use the edge's /x-nmos/ REST endpoints or, for PTP, the manager's /api/v1/nodes/{id}/ptp cache."
            })))
        }
        // ── SMPTE ST 2110 flow group mutation commands ──
        //
        // Mutate `cfg.flow_groups`, validate the resulting config, and persist
        // via save_config_split_async. Pattern mirrors the `update_config` arm above.
        "start_flow_group" => {
            // Start every member flow of a flow group atomically. The group
            // must already be persisted in `cfg.flow_groups`. The members are
            // looked up by id from `cfg.flows`. If any member is missing or
            // any FlowRuntime::start fails, every started member is rolled
            // back and an Err is returned to the manager.
            let group_id = action["flow_group_id"]
                .as_str()
                .ok_or("Missing flow_group_id in start_flow_group command")?
                .to_string();
            let cfg = app_config.read().await;
            let group = cfg
                .flow_groups
                .iter()
                .find(|g| g.id == group_id)
                .ok_or_else(|| format!("Flow group '{group_id}' not found"))?;
            let flow_configs: Vec<&FlowConfig> = group
                .flows
                .iter()
                .filter_map(|fid| cfg.flows.iter().find(|f| f.id == *fid))
                .collect();
            if flow_configs.len() != group.flows.len() {
                let missing: Vec<String> = group
                    .flows
                    .iter()
                    .filter(|fid| !cfg.flows.iter().any(|f| f.id == **fid))
                    .cloned()
                    .collect();
                return Err(format!(
                    "Flow group '{group_id}' references missing flow(s): {}",
                    missing.join(", ")
                )
                .into());
            }
            let members: Vec<ResolvedFlow> = flow_configs
                .iter()
                .map(|fc| cfg.resolve_flow(fc))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("Failed to resolve flow group members: {e}"))?;
            drop(cfg);
            flow_manager
                .start_flow_group(&group_id, members)
                .await
                .map_err(|e| format!("start_flow_group failed: {e}"))?;
            Ok(None)
        }
        "stop_flow_group" => {
            let group_id = action["flow_group_id"]
                .as_str()
                .ok_or("Missing flow_group_id in stop_flow_group command")?
                .to_string();
            let cfg = app_config.read().await;
            let member_ids: Vec<String> = cfg
                .flow_groups
                .iter()
                .find(|g| g.id == group_id)
                .map(|g| g.flows.clone())
                .ok_or_else(|| format!("Flow group '{group_id}' not found"))?;
            drop(cfg);
            flow_manager
                .stop_flow_group(&group_id, &member_ids)
                .await
                .map_err(|e| format!("stop_flow_group failed: {e}"))?;
            Ok(None)
        }
        "add_flow_group" => {
            let group: FlowGroupConfig = serde_json::from_value(action["flow_group"].clone())
                .map_err(|e| format!("Invalid flow_group payload: {e}"))?;

            let mut cfg = app_config.write().await;
            if cfg.flow_groups.iter().any(|g| g.id == group.id) {
                return Err(format!("Flow group '{}' already exists", group.id).into());
            }
            cfg.flow_groups.push(group.clone());
            if let Err(e) = validate_config(&cfg) {
                // Roll back the push so an invalid group never lingers in memory.
                cfg.flow_groups.retain(|g| g.id != group.id);
                return Err(format!("Invalid flow group: {e}").into());
            }
            if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                tracing::warn!("Failed to persist config after add_flow_group: {e}");
                tunnel_manager.event_sender().emit(
                    EventSeverity::Warning,
                    category::CONFIG,
                    format!("Failed to persist flow group '{}': {e}", group.id),
                );
            } else {
                tunnel_manager.event_sender().emit(
                    EventSeverity::Info,
                    category::CONFIG,
                    format!("Flow group '{}' added", group.id),
                );
            }
            Ok(None)
        }
        "update_flow_group" => {
            let new_group: FlowGroupConfig =
                serde_json::from_value(action["flow_group"].clone())
                    .map_err(|e| format!("Invalid flow_group payload: {e}"))?;
            let target_id = action["flow_group_id"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| new_group.id.clone());

            let mut cfg = app_config.write().await;
            let idx = cfg
                .flow_groups
                .iter()
                .position(|g| g.id == target_id)
                .ok_or_else(|| format!("Flow group '{target_id}' not found"))?;
            let old = std::mem::replace(&mut cfg.flow_groups[idx], new_group.clone());
            if let Err(e) = validate_config(&cfg) {
                cfg.flow_groups[idx] = old;
                return Err(format!("Invalid flow group update: {e}").into());
            }
            if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                tracing::warn!("Failed to persist config after update_flow_group: {e}");
                tunnel_manager.event_sender().emit(
                    EventSeverity::Warning,
                    category::CONFIG,
                    format!("Failed to persist flow group '{target_id}': {e}"),
                );
            } else {
                tunnel_manager.event_sender().emit(
                    EventSeverity::Info,
                    category::CONFIG,
                    format!("Flow group '{target_id}' updated"),
                );
            }
            Ok(None)
        }
        "remove_flow_group" => {
            let target_id = action["flow_group_id"]
                .as_str()
                .ok_or("Missing flow_group_id in remove_flow_group command")?
                .to_string();

            let mut cfg = app_config.write().await;
            // Reject removal if any flow still references this group, otherwise
            // the persisted config would fail validate_config on next load.
            let referencing: Vec<String> = cfg
                .flows
                .iter()
                .filter(|f| f.flow_group_id.as_deref() == Some(target_id.as_str()))
                .map(|f| f.id.clone())
                .collect();
            if !referencing.is_empty() {
                return Err(format!(
                    "Flow group '{target_id}' is still referenced by flow(s): {}",
                    referencing.join(", ")
                )
                .into());
            }
            let before = cfg.flow_groups.len();
            cfg.flow_groups.retain(|g| g.id != target_id);
            if cfg.flow_groups.len() == before {
                return Err(format!("Flow group '{target_id}' not found").into());
            }
            if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                tracing::warn!("Failed to persist config after remove_flow_group: {e}");
                tunnel_manager.event_sender().emit(
                    EventSeverity::Warning,
                    category::CONFIG,
                    format!("Failed to persist removal of flow group '{target_id}': {e}"),
                );
            } else {
                tunnel_manager.event_sender().emit(
                    EventSeverity::Info,
                    category::CONFIG,
                    format!("Flow group '{target_id}' removed"),
                );
            }
            Ok(None)
        }
        "add_essence_flow" => {
            let group_id = action["flow_group_id"]
                .as_str()
                .ok_or("Missing flow_group_id in add_essence_flow command")?
                .to_string();
            let flow_id = action["flow_id"]
                .as_str()
                .ok_or("Missing flow_id in add_essence_flow command")?
                .to_string();

            let mut cfg = app_config.write().await;
            if !cfg.flows.iter().any(|f| f.id == flow_id) {
                return Err(format!("Flow '{flow_id}' does not exist on this node").into());
            }
            let group = cfg
                .flow_groups
                .iter_mut()
                .find(|g| g.id == group_id)
                .ok_or_else(|| format!("Flow group '{group_id}' not found"))?;
            if !group.flows.iter().any(|f| f == &flow_id) {
                group.flows.push(flow_id.clone());
            }
            if let Err(e) = validate_config(&cfg) {
                // Roll back: remove the flow_id we just added.
                if let Some(g) = cfg.flow_groups.iter_mut().find(|g| g.id == group_id) {
                    g.flows.retain(|f| f != &flow_id);
                }
                return Err(format!("Invalid essence flow add: {e}").into());
            }
            if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                tracing::warn!("Failed to persist config after add_essence_flow: {e}");
                tunnel_manager.event_sender().emit(
                    EventSeverity::Warning,
                    category::CONFIG,
                    format!("Failed to persist add_essence_flow '{flow_id}' → '{group_id}': {e}"),
                );
            } else {
                tunnel_manager.event_sender().emit(
                    EventSeverity::Info,
                    category::CONFIG,
                    format!("Flow '{flow_id}' added to group '{group_id}'"),
                );
            }
            Ok(None)
        }
        "remove_essence_flow" => {
            // Note: removing an essence flow from a group does NOT clear the
            // flow's `flow_group_id` field — that's a separate `update_flow`
            // operation. The bidirectional cross-check in validate_config will
            // reject this command if any flow still has flow_group_id pointing
            // at this group as its membership; the manager must clear the
            // flow's flow_group_id first (or the caller must use remove_flow_group).
            let group_id = action["flow_group_id"]
                .as_str()
                .ok_or("Missing flow_group_id in remove_essence_flow command")?
                .to_string();
            let flow_id = action["flow_id"]
                .as_str()
                .ok_or("Missing flow_id in remove_essence_flow command")?
                .to_string();

            let mut cfg = app_config.write().await;
            let group = cfg
                .flow_groups
                .iter_mut()
                .find(|g| g.id == group_id)
                .ok_or_else(|| format!("Flow group '{group_id}' not found"))?;
            let before = group.flows.len();
            group.flows.retain(|f| f != &flow_id);
            if group.flows.len() == before {
                return Err(format!(
                    "Flow '{flow_id}' is not a member of group '{group_id}'"
                )
                .into());
            }
            if let Err(e) = validate_config(&cfg) {
                // Roll back: re-add the flow_id we just removed.
                if let Some(g) = cfg.flow_groups.iter_mut().find(|g| g.id == group_id) {
                    g.flows.push(flow_id.clone());
                }
                return Err(format!("Invalid essence flow remove: {e}").into());
            }
            if let Err(e) = save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), cfg.clone()).await {
                tracing::warn!("Failed to persist config after remove_essence_flow: {e}");
                tunnel_manager.event_sender().emit(
                    EventSeverity::Warning,
                    category::CONFIG,
                    format!(
                        "Failed to persist remove_essence_flow '{flow_id}' from '{group_id}': {e}"
                    ),
                );
            } else {
                tunnel_manager.event_sender().emit(
                    EventSeverity::Info,
                    category::CONFIG,
                    format!("Flow '{flow_id}' removed from group '{group_id}'"),
                );
            }
            Ok(None)
        }
        "test_input" => {
            let input_id = action["input_id"]
                .as_str()
                .ok_or("Missing input_id")?;
            let cfg = app_config.read().await;
            let input_def = cfg
                .inputs
                .iter()
                .find(|i| i.id == input_id)
                .ok_or_else(|| format!("Input '{input_id}' not found"))?;
            // Reject if assigned to a running flow (port conflict)
            if let Some(flow) = cfg.flows.iter().find(|f| f.input_ids.iter().any(|id| id == input_id))
                && flow_manager.is_running(&flow.id) {
                    return Err(CommandError::new(format!(
                        "Input '{input_id}' is in use by running flow '{}'",
                        flow.id
                    )));
                }
            let input_config = input_def.config.clone();
            drop(cfg);

            tracing::info!("Testing input '{input_id}'");
            let result = crate::engine::test_connection::test_input(&input_config).await;
            Ok(Some(serde_json::to_value(result).unwrap()))
        }
        "test_output" => {
            let output_id = action["output_id"]
                .as_str()
                .ok_or("Missing output_id")?;
            let cfg = app_config.read().await;
            let output = cfg
                .outputs
                .iter()
                .find(|o| o.id() == output_id)
                .ok_or_else(|| format!("Output '{output_id}' not found"))?;
            // Reject if assigned to a running flow (port conflict)
            if let Some(flow) = cfg.flows.iter().find(|f| f.output_ids.iter().any(|oid| oid == output_id))
                && flow_manager.is_running(&flow.id) {
                    return Err(CommandError::new(format!(
                        "Output '{output_id}' is in use by running flow '{}'",
                        flow.id
                    )));
                }
            let output_config = output.clone();
            drop(cfg);

            tracing::info!("Testing output '{output_id}'");
            let result = crate::engine::test_connection::test_output(&output_config).await;
            Ok(Some(serde_json::to_value(result).unwrap()))
        }
        // ── Replay-server commands (recording + playback) ──
        //
        // Set or clear one flow's `RecordingConfig`, without touching the rest
        // of the flow.
        //
        // `update_flow` can already do this, but only by taking a **whole**
        // `FlowConfig` — so a caller that does not own the flow has to
        // reconstruct it, and every field it does not model is silently lost.
        // DVR sessions point at whatever flow an operator nominates, including
        // ones hand-written in this edge's own config, so that is not a safe
        // way to arm a recorder.
        //
        // `recording: null` clears it, which is what a session teardown wants.
        //
        // This persists only. The recorder is bound when the flow spawns — the
        // same as `thumbnail` and `media_analysis` — so a running flow needs a
        // restart before the change takes effect, and the reply says so rather
        // than restarting here: `restart_flow` already does it properly,
        // including the WHIP/WHEP re-registration this arm would have to
        // duplicate and would eventually forget.
        #[cfg(feature = "replay")]
        "configure_recording" => {
            let flow_id = action["flow_id"]
                .as_str()
                .ok_or("configure_recording: missing 'flow_id'")?;
            // The key has to be there. `action["recording"]` reads an absent
            // key as `Null`, and null means "clear the recorder" — so a
            // malformed command that simply forgot the field disarmed a live
            // recorder and restarted the flow to do it.
            let Some(incoming) = action.get("recording").cloned() else {
                return Err(CommandError::new(
                    "configure_recording: missing 'recording' (send null to clear)",
                ));
            };
            let armed = !incoming.is_null();
            let was_running = flow_manager.is_running(flow_id);
            let changed;
            {
                let mut cfg = app_config.write().await;
                let flow = cfg
                    .flows
                    .iter_mut()
                    .find(|f| f.id == flow_id)
                    .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;

                let recording: Option<crate::config::models::RecordingConfig> = if incoming
                    .is_null()
                {
                    None
                } else {
                    let mut rec: crate::config::models::RecordingConfig =
                        serde_json::from_value(incoming.clone())
                            .map_err(|e| format!("Invalid recording config: {e}"))?;
                    // Merge, do not replace.
                    //
                    // The caller models five keys — enabled, storage_id,
                    // segment_seconds, retention_seconds, max_bytes — and the
                    // struct has two more. Deserialising a five-key object
                    // gives `None` for both, so a plain assignment deletes an
                    // operator's `pre_buffer_seconds` and `filmstrip_seconds`
                    // on the flow it arms: the /replay scrubber strip stops
                    // being generated as a side effect of starting a DVR
                    // session. Absent means "not modelled", not "clear it";
                    // an explicit `null` still clears, which is what a caller
                    // that does model the field would send.
                    if let Some(prev) = flow.recording.as_ref() {
                        let obj = incoming.as_object();
                        let omitted = |k: &str| obj.is_none_or(|o| !o.contains_key(k));
                        if omitted("pre_buffer_seconds") {
                            rec.pre_buffer_seconds = prev.pre_buffer_seconds;
                        }
                        if omitted("filmstrip_seconds") {
                            rec.filmstrip_seconds = prev.filmstrip_seconds;
                        }
                    }
                    // Validate before it reaches config.json. Every other
                    // config-mutating arm validates first, and this one has to
                    // for a sharper reason than symmetry: the flow-id charset
                    // is wider than the replay-id charset, so arming a DVR
                    // session on a legally-named flow like `stadium.cam1`
                    // persists a `storage_id` that `validate_config` refuses at
                    // the node's NEXT start — the process exits, and it no
                    // longer has a manager socket to be repaired through.
                    crate::config::validation::validate_recording_config(&rec, flow_id).map_err(
                        |e| CommandError::from_validation("Invalid recording config", e),
                    )?;
                    Some(rec)
                };

                // "Did anything change", not "is the flow up".
                //
                // The manager fires `restart_flow` on this flag, so answering
                // `is_running` restarts a live flow — every output on it,
                // including another session's renditions — for a write that
                // changed nothing. Activating a second DVR session on a flow
                // already recording at an equal-or-wider window produces a
                // byte-identical block, and that is the common case.
                changed = flow.recording != recording;
                flow.recording = recording;
                persist_config(&cfg, config_path, secrets_path).await?;
            }
            let restart_required = was_running && changed;
            tracing::info!(
                "Manager command: configure_recording on flow '{flow_id}' \
                 (armed={armed}, changed={changed}, restart_required={restart_required})"
            );
            Ok(Some(serde_json::json!({
                "flow_id": flow_id,
                "armed": armed,
                "restart_required": restart_required,
            })))
        }
        #[cfg(feature = "replay")]
        "start_recording" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or("start_recording: missing 'flow_id'")?;
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::with_code(
                    format!("Unknown flow '{flow_id}'"),
                    "replay_recording_not_active",
                ))?;
            let handle = runtime.recording_handle.as_ref()
                .ok_or_else(|| CommandError::with_code(
                    format!("Flow '{flow_id}' has no recording configured"),
                    "replay_recording_not_active",
                ))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.command_tx.send(crate::replay::RecordingCommand::Start { reply: tx })
                .await
                .map_err(|_| CommandError::new("recording writer task is gone".to_string()))?;
            let recording_id = rx.await
                .map_err(|_| CommandError::new("recording writer dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_recording_not_active"))?;
            Ok(Some(serde_json::json!({ "recording_id": recording_id })))
        }
        #[cfg(feature = "replay")]
        "stop_recording" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or("stop_recording: missing 'flow_id'")?;
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            let handle = runtime.recording_handle.as_ref()
                .ok_or_else(|| CommandError::with_code(
                    format!("Flow '{flow_id}' has no recording configured"),
                    "replay_recording_not_active",
                ))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.command_tx.send(crate::replay::RecordingCommand::Stop { reply: tx })
                .await
                .map_err(|_| CommandError::new("recording writer task is gone".to_string()))?;
            rx.await
                .map_err(|_| CommandError::new("recording writer dropped reply".to_string()))?
                .map_err(|e| CommandError::new(e.to_string()))?;
            Ok(Some(serde_json::json!({})))
        }
        #[cfg(feature = "replay")]
        "mark_in" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or("mark_in: missing 'flow_id'")?;
            let explicit_pts = action["pts_90khz"].as_u64();
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            let handle = runtime.recording_handle.as_ref()
                .ok_or_else(|| CommandError::with_code(
                    format!("Flow '{flow_id}' has no recording configured"),
                    "replay_recording_not_active",
                ))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.command_tx.send(crate::replay::RecordingCommand::MarkIn { explicit_pts, reply: tx })
                .await
                .map_err(|_| CommandError::new("recording writer task is gone".to_string()))?;
            let ack = rx.await
                .map_err(|_| CommandError::new("recording writer dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_recording_not_active"))?;
            Ok(Some(serde_json::to_value(ack).unwrap_or_default()))
        }
        #[cfg(feature = "replay")]
        "mark_out" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or("mark_out: missing 'flow_id'")?;
            let name = action["name"].as_str().map(|s| s.to_string());
            let description = action["description"].as_str().map(|s| s.to_string());
            crate::replay::clips::validate_clip_strings(name.as_deref(), description.as_deref())
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_invalid_field"))?;
            let explicit_out_pts = action["pts_90khz"].as_u64();
            let created_by = action["created_by"].as_str().map(|s| s.to_string());
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            let handle = runtime.recording_handle.as_ref()
                .ok_or_else(|| CommandError::with_code(
                    format!("Flow '{flow_id}' has no recording configured"),
                    "replay_recording_not_active",
                ))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            handle.command_tx.send(crate::replay::RecordingCommand::MarkOut {
                name, description, explicit_out_pts, created_by, reply: tx,
            }).await
                .map_err(|_| CommandError::new("recording writer task is gone".to_string()))?;
            let clip = rx.await
                .map_err(|_| CommandError::new("recording writer dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_recording_not_active"))?;
            Ok(Some(serde_json::to_value(clip).unwrap_or_default()))
        }
        #[cfg(feature = "replay")]
        "list_clips" => {
            // Two query shapes: by flow_id (resolves to the flow's
            // recording_id via FlowRuntime) or by recording_id directly
            // (lets the manager re-sync against an orphan recording).
            let recording_id = if let Some(rid) = action["recording_id"].as_str() {
                rid.to_string()
            } else if let Some(flow_id) = action["flow_id"].as_str() {
                let runtime = flow_manager.get_runtime(flow_id)
                    .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
                runtime.recording_handle.as_ref()
                    .map(|h| h.recording_id.clone())
                    .ok_or_else(|| CommandError::with_code(
                        format!("Flow '{flow_id}' has no recording configured"),
                        "replay_recording_not_active",
                    ))?
            } else {
                return Err(CommandError::new("list_clips: provide flow_id or recording_id".to_string()));
            };
            let dir = crate::replay::recording_dir(&recording_id);
            let store = crate::replay::clips::ClipStore::open(&recording_id, &dir).await
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_clip_not_found"))?;
            let clips = store.list().await;
            Ok(Some(serde_json::json!({ "clips": clips })))
        }
        #[cfg(feature = "replay")]
        "list_filmstrip" => {
            // Returns a windowed batch of filmstrip frame metadata for
            // the manager UI's scrubber strip. Inline base64 JPEG is
            // intentionally NOT returned here — even at 200 frames ×
            // 5 KB the response would be ~1 MB, more than the manager
            // wants to forward in a single WS round-trip. The UI fetches
            // each JPEG via the companion `get_filmstrip_frame` command
            // (proxied through the manager REST layer with strong cache
            // headers, since `<pts>.jpg` is content-addressed and never
            // changes once written).
            //
            // Resolution: same flow_id-or-recording_id fallback as
            // `list_clips`, plus optional `from_pts_90khz` /
            // `to_pts_90khz` window and a `max_count` evenly-spaced
            // downsample (default 60, max 200) so a 1-hour recording
            // doesn't return 720 entries on every scrub render.
            let recording_id = if let Some(rid) = action["recording_id"].as_str() {
                rid.to_string()
            } else if let Some(flow_id) = action["flow_id"].as_str() {
                let runtime = flow_manager.get_runtime(flow_id)
                    .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
                runtime.recording_handle.as_ref()
                    .map(|h| h.recording_id.clone())
                    .ok_or_else(|| CommandError::with_code(
                        format!("Flow '{flow_id}' has no recording configured"),
                        "replay_recording_not_active",
                    ))?
            } else {
                return Err(CommandError::new("list_filmstrip: provide flow_id or recording_id".to_string()));
            };
            let from_pts = action["from_pts_90khz"].as_u64();
            let to_pts = action["to_pts_90khz"].as_u64();
            let max_count = action["max_count"].as_u64().unwrap_or(60).clamp(1, 200) as usize;
            let dir = crate::replay::recording_dir(&recording_id);
            let frames = crate::replay::filmstrip::list_frames(&dir, from_pts, to_pts).await
                .map_err(|e| CommandError::new(format!("list_filmstrip failed: {e}")))?;
            // Evenly-spaced downsample. We always include the first and
            // last entries when `frames.len() > max_count` so the scrub
            // strip's edges line up with the requested window.
            let downsampled: Vec<&(u64, u64)> = if frames.len() <= max_count {
                frames.iter().collect()
            } else {
                let n = frames.len();
                (0..max_count)
                    .map(|i| &frames[i * (n - 1) / (max_count - 1)])
                    .collect()
            };
            let frames_json: Vec<serde_json::Value> = downsampled
                .iter()
                .map(|(pts, size)| serde_json::json!({
                    "pts_90khz": pts,
                    "size_bytes": size,
                }))
                .collect();
            Ok(Some(serde_json::json!({
                "recording_id": recording_id,
                "frames": frames_json,
                "total_count": frames.len(),
            })))
        }
        #[cfg(feature = "replay")]
        "get_filmstrip_frame" => {
            // Returns one filmstrip JPEG by exact PTS as base64 — the
            // companion to `list_filmstrip`. PTS values are content-
            // addressed (never re-written once flushed), so the manager
            // forwards with `Cache-Control: public, max-age=86400` and
            // strong ETag.
            let recording_id = action["recording_id"].as_str()
                .ok_or("get_filmstrip_frame: missing 'recording_id'")?
                .to_string();
            let pts_90khz = action["pts_90khz"].as_u64()
                .ok_or("get_filmstrip_frame: missing or invalid 'pts_90khz'")?;
            let dir = crate::replay::recording_dir(&recording_id);
            let bytes = crate::replay::filmstrip::read_frame(&dir, pts_90khz).await
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => CommandError::with_code(
                        format!("filmstrip frame {pts_90khz} not found"),
                        "replay_filmstrip_frame_not_found",
                    ),
                    _ => CommandError::new(format!("get_filmstrip_frame failed: {e}")),
                })?;
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(Some(serde_json::json!({
                "recording_id": recording_id,
                "pts_90khz": pts_90khz,
                "data": b64,
                "width": 160,
                "height": 90,
            })))
        }
        #[cfg(feature = "replay")]
        "get_clip" => {
            // Single-clip metadata lookup. Walks `replay_root` to find
            // the recording that owns the clip — same pattern as
            // `rename_clip` / `delete_clip`. Lighter than `list_clips`
            // when the manager already knows the clip id (deep-links,
            // routine fire-time validation, post-rename refresh).
            let clip_id = action["clip_id"].as_str()
                .ok_or("get_clip: missing 'clip_id'")?;
            let root = crate::replay::replay_root();
            let mut found: Option<crate::replay::ClipInfo> = None;
            if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let rid = match entry.file_name().to_str() {
                        Some(s) => s.to_string(),
                        None => continue,
                    };
                    let store = match crate::replay::clips::ClipStore::open(&rid, &entry.path()).await {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if let Some(info) = store.get(clip_id).await {
                        found = Some(info);
                        break;
                    }
                }
            }
            match found {
                Some(info) => Ok(Some(serde_json::to_value(info).unwrap_or_default())),
                None => Err(CommandError::with_code(
                    format!("Clip '{clip_id}' not found"),
                    "replay_clip_not_found",
                )),
            }
        }
        #[cfg(feature = "replay")]
        "rename_clip" => {
            let clip_id = action["clip_id"].as_str()
                .ok_or("rename_clip: missing 'clip_id'")?;
            let new_name = action["name"].as_str().map(|s| s.to_string());
            let new_description = action["description"].as_str().map(|s| s.to_string());
            if new_name.is_none() && new_description.is_none() {
                return Err(CommandError::new("rename_clip: provide name and/or description".to_string()));
            }
            crate::replay::clips::validate_clip_strings(
                new_name.as_deref(),
                new_description.as_deref(),
            ).map_err(|e| CommandError::with_code(e.to_string(), "replay_invalid_field"))?;
            // Find which recording owns this clip, then rename in place.
            let root = crate::replay::replay_root();
            let mut renamed: Option<crate::replay::ClipInfo> = None;
            if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let rid = match entry.file_name().to_str() {
                        Some(s) => s.to_string(),
                        None => continue,
                    };
                    let store = match crate::replay::clips::ClipStore::open(&rid, &entry.path()).await {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if store.get(clip_id).await.is_some() {
                        match store.rename(clip_id, new_name.clone(), new_description.clone()).await {
                            Ok(Some(info)) => { renamed = Some(info); }
                            Ok(None) => {}
                            Err(e) => return Err(CommandError::new(format!("rename_clip failed: {e}"))),
                        }
                        break;
                    }
                }
            }
            match renamed {
                Some(info) => Ok(Some(serde_json::to_value(info).unwrap_or_default())),
                None => Err(CommandError::with_code(
                    format!("Clip '{clip_id}' not found"),
                    "replay_clip_not_found",
                )),
            }
        }
        // Phase 2 — `update_clip` is the general-purpose clip-mutation
        // command: name / description / tags (Sub-PR B quick-tag bar) /
        // in-out PTS (Sub-PR B `[` / `]` trim hotkeys). `rename_clip`
        // stays working unchanged for legacy manager builds; new
        // surfaces should target `update_clip` instead.
        #[cfg(feature = "replay")]
        "update_clip" => {
            let clip_id = action["clip_id"].as_str()
                .ok_or("update_clip: missing 'clip_id'")?;
            let new_name = action["name"].as_str().map(|s| s.to_string());
            let new_description = action["description"].as_str().map(|s| s.to_string());
            let new_tags: Option<Vec<String>> = action["tags"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            });
            let new_in_pts = action["in_pts_90khz"].as_u64();
            let new_out_pts = action["out_pts_90khz"].as_u64();
            if new_name.is_none()
                && new_description.is_none()
                && new_tags.is_none()
                && new_in_pts.is_none()
                && new_out_pts.is_none()
            {
                return Err(CommandError::new(
                    "update_clip: at least one of name / description / tags / in_pts_90khz \
                     / out_pts_90khz must be set"
                        .to_string(),
                ));
            }
            crate::replay::clips::validate_clip_strings(
                new_name.as_deref(),
                new_description.as_deref(),
            )
            .map_err(|e| CommandError::with_code(e.to_string(), "replay_invalid_field"))?;
            if let Some(tags) = new_tags.as_ref() {
                crate::replay::clips::validate_and_normalise_tags(tags)
                    .map_err(|e| CommandError::with_code(e.to_string(), "replay_invalid_tag"))?;
            }
            // Find which recording owns this clip and update in place.
            let root = crate::replay::replay_root();
            let mut updated: Option<crate::replay::ClipInfo> = None;
            let mut found_clip = false;
            if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let rid = match entry.file_name().to_str() {
                        Some(s) => s.to_string(),
                        None => continue,
                    };
                    let store =
                        match crate::replay::clips::ClipStore::open(&rid, &entry.path()).await {
                            Ok(s) => s,
                            Err(_) => continue,
                        };
                    if store.get(clip_id).await.is_some() {
                        found_clip = true;
                        match store
                            .update(
                                clip_id,
                                new_name.clone(),
                                new_description.clone(),
                                new_tags.clone(),
                                new_in_pts,
                                new_out_pts,
                            )
                            .await
                        {
                            Ok(Some(info)) => {
                                updated = Some(info);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let msg = e.to_string();
                                let code = if msg.contains("replay_invalid_range") {
                                    "replay_invalid_range"
                                } else if msg.contains("replay_invalid_tag") {
                                    "replay_invalid_tag"
                                } else if msg.contains("replay_invalid_field") {
                                    "replay_invalid_field"
                                } else {
                                    "replay_clip_update_failed"
                                };
                                return Err(CommandError::with_code(
                                    format!("update_clip failed: {e}"),
                                    code,
                                ));
                            }
                        }
                        break;
                    }
                }
            }
            match updated {
                Some(info) => Ok(Some(serde_json::to_value(info).unwrap_or_default())),
                None if found_clip => Err(CommandError::with_code(
                    format!("Clip '{clip_id}' update produced no result"),
                    "replay_clip_update_failed",
                )),
                None => Err(CommandError::with_code(
                    format!("Clip '{clip_id}' not found"),
                    "replay_clip_not_found",
                )),
            }
        }
        #[cfg(feature = "replay")]
        "recording_status" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or("recording_status: missing 'flow_id'")?;
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            // Filesystem-level free / total bytes for the replay root.
            // Lets the manager UI render a disk meter even when no
            // per-recording `max_bytes` cap is set.
            let (free, total) = crate::replay::replay_disk_usage().unwrap_or((0, 0));
            // Per-recording cap from the flow's `RecordingConfig`. The
            // UI prefers this over the filesystem signal when present.
            let max_bytes = runtime.config.config.recording.as_ref()
                .map(|r| r.max_bytes).unwrap_or(0);
            match runtime.recording_handle.as_ref() {
                Some(h) => {
                    use std::sync::atomic::Ordering;
                    let s = &h.stats;
                    Ok(Some(serde_json::json!({
                        "armed": s.armed.load(Ordering::Relaxed),
                        "mode": crate::replay::writer::mode_to_wire_str(
                            s.mode.load(Ordering::Relaxed),
                        ),
                        "recording_id": h.recording_id,
                        "current_pts_90khz": s.current_pts_90khz.load(Ordering::Relaxed),
                        "segments_written": s.segments_written.load(Ordering::Relaxed),
                        "bytes_written": s.bytes_written.load(Ordering::Relaxed),
                        "segments_pruned": s.segments_pruned.load(Ordering::Relaxed),
                        "packets_dropped": s.packets_dropped.load(Ordering::Relaxed),
                        "index_entries": s.index_entries.load(Ordering::Relaxed),
                        "max_bytes": max_bytes,
                        "replay_root_free_bytes": free,
                        "replay_root_total_bytes": total,
                    })))
                }
                None => Ok(Some(serde_json::json!({
                    "armed": false,
                    "mode": "idle",
                    "recording_id": null,
                    "current_pts_90khz": 0,
                    "segments_written": 0,
                    "bytes_written": 0,
                    "segments_pruned": 0,
                    "packets_dropped": 0,
                    "index_entries": 0,
                    "max_bytes": max_bytes,
                    "replay_root_free_bytes": free,
                    "replay_root_total_bytes": total,
                }))),
            }
        }
        #[cfg(feature = "replay")]
        "list_recordings" => {
            // Library-style enumeration of every on-disk recording under
            // the replay root. Decorates each row with `flow_id` (the
            // owning flow if one is currently armed against it) and
            // `armed` (the writer is rolling). Recordings whose flow
            // either has recording disabled now or whose flow is gone
            // entirely surface as `flow_id: null, armed: false` so the
            // manager UI can render them with an `(orphan)` chip.
            let root = crate::replay::replay_root();
            let summaries = crate::replay::recordings::enumerate(&root).await;
            let armed_map: std::collections::HashMap<String, String> = flow_manager
                .flows_with_recording()
                .into_iter()
                .map(|(flow, rec)| (rec, flow))
                .collect();
            let (free, total) = crate::replay::replay_disk_usage().unwrap_or((0, 0));
            let recordings_json: Vec<serde_json::Value> = summaries
                .into_iter()
                .map(|s| {
                    let owning_flow = armed_map.get(&s.recording_id).cloned();
                    let armed = owning_flow.is_some();
                    serde_json::json!({
                        "recording_id": s.recording_id,
                        "flow_id": owning_flow,
                        "armed": armed,
                        "segment_count": s.segment_count,
                        "total_bytes": s.total_bytes,
                        "first_pts_90khz": s.first_pts_90khz,
                        "last_pts_90khz": s.last_pts_90khz,
                        "created_at_unix": s.created_at_unix,
                        "last_modified_unix": s.last_modified_unix,
                        "clip_count": s.clip_count,
                    })
                })
                .collect();
            Ok(Some(serde_json::json!({
                "recordings": recordings_json,
                "replay_root_free_bytes": free,
                "replay_root_total_bytes": total,
            })))
        }
        #[cfg(feature = "replay")]
        "delete_recording" => {
            // Refuse to nuke a recording that the writer is currently
            // appending to — operator must `stop_recording` first. The
            // disk-side delete is otherwise irreversible, so we lift
            // `replay_recording_active` onto `command_ack.error_code`
            // and let the manager UI surface a precise error toast.
            let recording_id = action["recording_id"].as_str()
                .ok_or("delete_recording: missing 'recording_id'")?
                .to_string();
            let armed_map: std::collections::HashMap<String, String> = flow_manager
                .flows_with_recording()
                .into_iter()
                .map(|(flow, rec)| (rec, flow))
                .collect();
            if let Some(flow_id) = armed_map.get(&recording_id) {
                return Err(CommandError::with_code(
                    format!(
                        "recording '{recording_id}' is currently armed by flow '{flow_id}' — \
                         stop the recording first"
                    ),
                    "replay_recording_active",
                ));
            }
            let root = crate::replay::replay_root();
            let bytes_freed = crate::replay::recordings::delete_recording(&root, &recording_id)
                .await
                .map_err(|e| CommandError::with_code(
                    e.to_string(),
                    "replay_storage_id_invalid",
                ))?;
            flow_manager.event_sender().emit_with_details(
                crate::manager::events::EventSeverity::Info,
                crate::manager::events::category::REPLAY,
                format!(
                    "Recording '{recording_id}' deleted ({} bytes freed)",
                    bytes_freed
                ),
                None,
                serde_json::json!({
                    "replay_event": "recording_deleted",
                    "recording_id": recording_id,
                    "bytes_freed": bytes_freed,
                }),
            );
            Ok(Some(serde_json::json!({
                "recording_id": recording_id,
                "bytes_freed": bytes_freed,
            })))
        }
        #[cfg(feature = "replay")]
        "export_clip" => {
            // Pull-based chunked TS export. The manager calls repeatedly
            // with increasing `byte_offset` until the response carries
            // `eof: true`. `format` is reserved — Phase 1 ships TS only;
            // requests for other formats short-circuit so the manager
            // gets a clean error instead of a silent TS download.
            let clip_id = action["clip_id"].as_str()
                .ok_or("export_clip: missing 'clip_id'")?
                .to_string();
            let format = action["format"].as_str().unwrap_or("ts");
            if format != "ts" && format != "mp4" {
                return Err(CommandError::with_code(
                    format!("export_clip: format '{format}' not supported (ts | mp4)"),
                    "replay_export_format_unsupported",
                ));
            }
            let byte_offset = action["byte_offset"].as_u64().unwrap_or(0);
            let max_bytes = action["chunk_bytes"].as_u64()
                .unwrap_or(crate::replay::export::DEFAULT_CHUNK_BYTES);
            // Locate the recording that owns the clip — same walk as
            // the get_clip / rename_clip / delete_clip arms.
            let root = crate::replay::replay_root();
            let mut owning_recording: Option<String> = None;
            if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let rid = match entry.file_name().to_str() {
                        Some(s) => s.to_string(),
                        None => continue,
                    };
                    let store = match crate::replay::clips::ClipStore::open(&rid, &entry.path()).await {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if store.get(&clip_id).await.is_some() {
                        owning_recording = Some(rid);
                        break;
                    }
                }
            }
            let recording_id = owning_recording.ok_or_else(|| CommandError::with_code(
                format!("Clip '{clip_id}' not found"),
                "replay_clip_not_found",
            ))?;
            let chunk = if format == "mp4" {
                crate::replay::export_mp4::export_clip_mp4_chunk(
                    &recording_id, &clip_id, byte_offset, max_bytes,
                ).await
            } else {
                // Where the previous chunk said this one starts, for a
                // manager that follows it — see `replay::export`.
                async {
                    let cursor = crate::replay::export::ChunkCursor::from_request(action)?;
                    crate::replay::export::export_clip_chunk(
                        &recording_id, &clip_id, byte_offset, max_bytes, cursor,
                    ).await
                }.await
            }.map_err(|e| {
                let code = match e.to_string().as_str() {
                    s if s.contains("replay_invalid_range") => "replay_invalid_range",
                    s if s.contains("replay_invalid_field") => "replay_invalid_field",
                    s if s.contains("replay_clip_not_found") => "replay_clip_not_found",
                    s if s.contains("replay_no_index") => "replay_no_index",
                    s if s.contains("replay_export_format_unsupported") => "replay_export_format_unsupported",
                    s if s.contains("replay_export_too_large") => "replay_export_too_large",
                    // Settled, not transient: retrying cannot move the restart.
                    // Left to fall through to `replay_export_failed`, which the
                    // manager documents as "retry from the same offset", the
                    // operator retried an answer that was final.
                    s if s.contains("replay_export_spans_restart") => "replay_export_spans_restart",
                    _ => "replay_export_failed",
                };
                CommandError::with_code(e.to_string(), code)
            })?;
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&chunk.data);
            let mut ack = serde_json::json!({
                "clip_id": clip_id,
                "recording_id": recording_id,
                "format": format,
                "byte_offset": chunk.byte_offset,
                "total_bytes": chunk.total_bytes,
                "chunk_bytes": chunk.data.len(),
                "data": b64,
                "eof": chunk.eof,
            });
            chunk.ack_resume(&mut ack);
            Ok(Some(ack))
        }
        #[cfg(feature = "replay")]
        "export_recording" => {
            // Whole-recording export, optionally bounded by [from_pts, to_pts].
            // Same pull-based chunked shape as export_clip. The
            // edge-side cap (replay::export::MAX_EXPORT_TOTAL_BYTES)
            // lifts `replay_export_too_large` for >4 GiB exports —
            // operator marks a clip first.
            let recording_id = action["recording_id"].as_str()
                .ok_or("export_recording: missing 'recording_id'")?
                .to_string();
            let format = action["format"].as_str().unwrap_or("ts");
            if format != "ts" && format != "mp4" {
                return Err(CommandError::with_code(
                    format!("export_recording: format '{format}' not supported (ts | mp4)"),
                    "replay_export_format_unsupported",
                ));
            }
            let from_pts = action["from_pts_90khz"].as_u64();
            let to_pts = action["to_pts_90khz"].as_u64();
            let byte_offset = action["byte_offset"].as_u64().unwrap_or(0);
            let max_bytes = action["chunk_bytes"].as_u64()
                .unwrap_or(crate::replay::export::DEFAULT_CHUNK_BYTES);
            let chunk = if format == "mp4" {
                crate::replay::export_mp4::export_recording_mp4_chunk(
                    &recording_id, from_pts, to_pts, byte_offset, max_bytes,
                ).await
            } else {
                async {
                    let cursor = crate::replay::export::ChunkCursor::from_request(action)?;
                    crate::replay::export::export_recording_chunk(
                        &recording_id, from_pts, to_pts, byte_offset, max_bytes, cursor,
                    ).await
                }.await
            }.map_err(|e| {
                let code = match e.to_string().as_str() {
                    s if s.contains("replay_invalid_range") => "replay_invalid_range",
                    s if s.contains("replay_invalid_field") => "replay_invalid_field",
                    s if s.contains("replay_clip_not_found") => "replay_clip_not_found",
                    s if s.contains("replay_no_index") => "replay_no_index",
                    s if s.contains("replay_no_segments") => "replay_no_segments",
                    s if s.contains("replay_export_too_large") => "replay_export_too_large",
                    // Settled, not transient: retrying cannot move the restart.
                    // Left to fall through to `replay_export_failed`, which the
                    // manager documents as "retry from the same offset", the
                    // operator retried an answer that was final.
                    s if s.contains("replay_export_spans_restart") => "replay_export_spans_restart",
                    s if s.contains("replay_export_format_unsupported") => "replay_export_format_unsupported",
                    _ => "replay_export_failed",
                };
                CommandError::with_code(e.to_string(), code)
            })?;
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&chunk.data);
            let mut ack = serde_json::json!({
                "recording_id": recording_id,
                "format": format,
                "byte_offset": chunk.byte_offset,
                "total_bytes": chunk.total_bytes,
                "chunk_bytes": chunk.data.len(),
                "data": b64,
                "eof": chunk.eof,
                "from_pts_90khz": from_pts,
                "to_pts_90khz": to_pts,
            });
            chunk.ack_resume(&mut ack);
            Ok(Some(ack))
        }
        #[cfg(feature = "replay")]
        "delete_clip" => {
            let clip_id = action["clip_id"].as_str()
                .ok_or("delete_clip: missing 'clip_id'")?;
            // Search across recording dirs for the clip — clips.json
            // lookup is cheap (a few hundred bytes per recording).
            let root = crate::replay::replay_root();
            let mut deleted = false;
            let mut owning_recording: Option<String> = None;
            if let Ok(mut dir) = tokio::fs::read_dir(&root).await {
                while let Ok(Some(entry)) = dir.next_entry().await {
                    if !entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                        continue;
                    }
                    let rid = match entry.file_name().to_str() {
                        Some(s) => s.to_string(),
                        None => continue,
                    };
                    let store = match crate::replay::clips::ClipStore::open(&rid, &entry.path()).await {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if store.get(clip_id).await.is_some()
                        && store.delete(clip_id).await.unwrap_or(false) {
                            deleted = true;
                            owning_recording = Some(rid);
                            break;
                        }
                }
            }
            if deleted {
                if let Some(rid) = owning_recording.as_ref() {
                    flow_manager.event_sender().emit_with_details(
                        crate::manager::events::EventSeverity::Info,
                        crate::manager::events::category::REPLAY,
                        format!("Clip '{clip_id}' deleted"),
                        None,
                        serde_json::json!({
                            "replay_event": "clip_deleted",
                            "clip_id": clip_id,
                            "recording_id": rid,
                        }),
                    );
                }
                Ok(Some(serde_json::json!({ "deleted": true })))
            } else {
                Err(CommandError::with_code(
                    format!("Clip '{clip_id}' not found"),
                    "replay_clip_not_found",
                ))
            }
        }
        #[cfg(feature = "replay")]
        "cue_clip" | "play_clip" | "stop_playback" | "scrub_playback" | "set_speed"
        | "step_frame" => {
            let flow_id = action["flow_id"].as_str()
                .ok_or_else(|| CommandError::new(format!(
                    "{action_type}: missing 'flow_id'"
                )))?;
            let runtime = flow_manager.get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            let active_input_id = runtime.active_input_tx.borrow().clone();
            let cmd_tx = runtime.replay_command_txs.get(&active_input_id)
                .map(|r| r.clone())
                .ok_or_else(|| CommandError::with_code(
                    format!("Flow '{flow_id}' has no active replay input"),
                    "replay_no_playback_input",
                ))?;
            dispatch_replay_input_command(action_type, action, cmd_tx).await
        }
        "media_player_next" => {
            // Operator "Next" for a media-player input running the Phase 3b
            // controller. Routes through the per-input command channel; the
            // controller's state machine validates the generation (idempotent
            // double-click safety) and answers with the outcome, which we
            // forward verbatim to the manager.
            use crate::engine::input_media_player::controller::MediaPlayerCommand;
            let flow_id = action["flow_id"].as_str().ok_or_else(|| {
                CommandError::new("media_player_next: missing 'flow_id'")
            })?;
            let input_id = action["input_id"].as_str().ok_or_else(|| {
                CommandError::new("media_player_next: missing 'input_id'")
            })?;
            let runtime = flow_manager
                .get_runtime(flow_id)
                .ok_or_else(|| CommandError::new(format!("Unknown flow '{flow_id}'")))?;
            let cmd_tx = runtime
                .media_player_command_txs
                .get(input_id)
                .map(|r| r.clone())
                .ok_or_else(|| {
                    CommandError::with_code(
                        format!(
                            "Media-player input '{input_id}' is not running the controller (Next unavailable)"
                        ),
                        "media_player_control_unavailable",
                    )
                })?;
            // `0` is a real generation — the first source to play is
            // generation 0 — so it cannot double as "caller didn't say".
            // Defaulting a missing field to 0 would let a manager that omits
            // the token skip an item on a player that has never transitioned,
            // while being rejected as stale on every player that has. Require
            // it, and let the manager use the `generation` field the stats
            // already carry.
            let expected_generation = action["expected_generation"].as_u64().ok_or_else(|| {
                CommandError::new(
                    "media_player_next: missing 'expected_generation' (send the \
                     `generation` value from media_player_stats)",
                )
            })?;
            let request_id = action["request_id"].as_str().unwrap_or_default().to_string();
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            cmd_tx
                .send(MediaPlayerCommand::Next {
                    expected_generation,
                    request_id,
                    reply: reply_tx,
                })
                .await
                .map_err(|_| {
                    CommandError::new("media-player input command channel closed")
                })?;
            let outcome = reply_rx.await.map_err(|_| {
                CommandError::new("media-player input dropped the Next reply")
            })?;
            Ok(Some(serde_json::to_value(&outcome).unwrap_or_default()))
        }
        "upgrade_binary" => {
            let coord = crate::upgrade::global_coordinator().ok_or_else(|| {
                CommandError::with_code(
                    "upgrades not configured on this node — set upgrades.enabled = true in config.json",
                    crate::upgrade::error_codes::UPGRADE_DISABLED,
                )
            })?;
            let version = action["version"].as_str().ok_or_else(|| {
                CommandError::with_code(
                    "upgrade_binary: missing 'version'",
                    crate::upgrade::error_codes::UPGRADE_VERSION_INVALID,
                )
            })?;
            let channel = action["channel"].as_str().ok_or_else(|| {
                CommandError::with_code(
                    "upgrade_binary: missing 'channel'",
                    crate::upgrade::error_codes::UPGRADE_CHANNEL_NOT_ALLOWED,
                )
            })?;
            let target_arch = action["target_arch"].as_str();
            let variant = action["variant"].as_str();

            let staged = coord
                .stage(version, channel, target_arch, variant)
                .await
                .map_err(|e| CommandError::with_code(e.message.clone(), e.code))?;

            // Stage succeeded — drain flows and exit so systemd respawns
            // into the new binary. The ack we return below races the
            // exit, but tokio is fast enough that the manager sees the
            // ack first ~99% of the time. The manager already treats a
            // missed ack the same way (the new edge re-authenticates
            // with `software_version = <new>` on its first beat).
            let from_v_log = staged.from_version.clone();
            let to_v_log = staged.to_version.clone();
            let flow_manager_clone = flow_manager.clone();
            tokio::spawn(async move {
                tracing::info!(
                    "upgrade staged ({from_v_log} → {to_v_log}); draining flows for respawn"
                );
                // 5 s drain so any in-flight TS packet completes its
                // hop and outputs flush their socket buffers. systemd
                // sees a clean exit(0) and respawns into `current/`.
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let _ = flow_manager_clone;
                std::process::exit(0);
            });
            Ok(Some(serde_json::json!({
                "status": "staged",
                "from_version": staged.from_version,
                "to_version": staged.to_version,
                "channel": staged.channel,
                "variant": staged.variant,
                "arch": staged.arch,
            })))
        }
        "get_ptp_mode" => {
            // Reads /var/lib/bilbycast/ptp.conf and returns the current
            // operator-facing settings + a list of NICs the helper would
            // pick from. Manager UI uses this to populate the Time page.
            let settings = crate::util::ptp_config::load();
            let ifaces: Vec<String> = crate::util::network_interfaces::enumerate()
                .into_iter()
                .filter(|n| !n.is_loopback && n.mac.is_some() && n.is_up.unwrap_or(true))
                .map(|n| n.name)
                .collect();
            Ok(Some(serde_json::json!({
                "mode": settings.mode.as_str(),
                "iface": settings.iface,
                "domain": settings.domain,
                "priority1": settings.priority1,
                "scan_timeout": settings.scan_timeout,
                "offset_warn_ns": settings.offset_warn_ns,
                "path_delay_warn_ns": settings.path_delay_warn_ns,
                "config_path": crate::util::ptp_config::config_path().display().to_string(),
                "available_ifaces": ifaces,
            })))
        }
        "set_ptp_mode" => {
            // Writes /var/lib/bilbycast/ptp.conf with the operator's
            // selection; `bilbycast-ptp-helper` picks it up via its
            // 1 Hz mtime watch and restarts ptp4l + phc2sys with the
            // new role. No sudo path needed at runtime — the helper's
            // systemd unit owns the ambient caps. Same dispatch is
            // mirrored at PUT /api/v1/ptp for direct REST clients.
            use crate::util::ptp_config::{PtpMode, PtpSettings};
            let mode_str = action["mode"].as_str().ok_or_else(|| {
                CommandError::with_code("set_ptp_mode: missing 'mode'", "missing_field")
            })?;
            let mode = match mode_str.to_ascii_lowercase().as_str() {
                "auto" => PtpMode::Auto,
                "grandmaster" | "gm" | "master" => PtpMode::Grandmaster,
                "slave-only" | "slave" => PtpMode::SlaveOnly,
                "off" | "disabled" | "none" => PtpMode::Off,
                _ => {
                    return Err(CommandError::with_code(
                        format!(
                            "set_ptp_mode: unknown mode '{mode_str}' \
                             (expected auto, grandmaster, slave-only, off)"
                        ),
                        "invalid_value",
                    ));
                }
            };
            let iface = action["iface"].as_str().unwrap_or("").to_string();
            let domain = action["domain"].as_u64().and_then(|d| u8::try_from(d).ok());
            let priority1 = action["priority1"].as_u64().and_then(|p| u8::try_from(p).ok());
            let scan_timeout = action["scan_timeout"]
                .as_u64()
                .and_then(|s| u8::try_from(s).ok());
            let offset_warn_ns = action["offset_warn_ns"].as_i64();
            let path_delay_warn_ns = action["path_delay_warn_ns"].as_i64();
            let settings = PtpSettings {
                mode,
                iface,
                domain,
                priority1,
                scan_timeout,
                offset_warn_ns,
                path_delay_warn_ns,
            }
            .normalised();
            // Defense-in-depth — iface goes via a file the privileged
            // helper reads; reject newline/length/shell-metachar attacks
            // before the bytes ever hit disk.
            if let Err(e) = settings.validate() {
                return Err(CommandError::with_code(
                    format!("set_ptp_mode: invalid settings: {e}"),
                    "invalid_value",
                ));
            }
            let conf_path = crate::util::ptp_config::config_path();
            if let Err(e) = crate::util::ptp_config::save(&settings) {
                return Err(CommandError::with_code(
                    format!(
                        "Cannot write PTP config to {}: {e}. \
                         Set BILBYCAST_PTP_CONF_PATH to override, \
                         or create the directory with write access.",
                        conf_path.display()
                    ),
                    "ptp_config_write_failed",
                ));
            }
            // bilbycast-ptp-helper picks it up via 1 Hz mtime poll;
            // we don't have to do anything else here. Return the
            // applied settings echo so the operator UI confirms the
            // value the edge actually wrote (after normalisation).
            Ok(Some(serde_json::json!({
                "mode": settings.mode.as_str(),
                "iface": settings.iface,
                "domain": settings.domain,
                "priority1": settings.priority1,
                "scan_timeout": settings.scan_timeout,
                "offset_warn_ns": settings.offset_warn_ns,
                "path_delay_warn_ns": settings.path_delay_warn_ns,
                "config_path": crate::util::ptp_config::config_path().display().to_string(),
            })))
        }
        "set_master_clock_lipsync" => {
            let flow_id = action["flow_id"].as_str().ok_or_else(|| {
                CommandError::with_code(
                    "set_master_clock_lipsync: missing 'flow_id'",
                    "missing_field",
                )
            })?;
            let lipsync_offset_90k = action["lipsync_offset_90k"]
                .as_i64()
                .ok_or_else(|| {
                    CommandError::with_code(
                        "set_master_clock_lipsync: missing 'lipsync_offset_90k'",
                        "missing_field",
                    )
                })?;
            let runtime = flow_manager.get_runtime(flow_id).ok_or_else(|| {
                CommandError::with_code(format!("Unknown flow '{flow_id}'"), "unknown_flow")
            })?;
            // Bounded ±200 ms. The handle clamps internally; we mirror
            // the clamp here so the operator's wire value reflects the
            // accepted value when echoed back via FlowStats.
            let clamped = lipsync_offset_90k.clamp(-18_000, 18_000);
            runtime.master_clock().set_lipsync_offset_90k(clamped);
            // Mirror onto FlowStats so the next snapshot shows the new
            // trim without waiting for the 1 Hz telemetry tick.
            runtime.stats.set_master_clock_lipsync(clamped);
            Ok(Some(serde_json::json!({
                "lipsync_offset_90k": clamped,
            })))
        }
        // Publish (or refresh) the group anchor for an epoch-locked output.
        //
        // A dedicated command rather than an `update_output` config edit,
        // because the config route replaces the running output
        // (`remove_output` + `add_output`) and that drops the accumulated
        // egress dwell — a visible glitch every time the manager refreshes
        // a scalar to correct for source-oscillator drift. This writes into
        // the live seqlock cell instead, so the running emitter picks it up
        // on its next PCR-bearing datagram.
        "set_epoch_anchor" => {
            let output_id = action["output_id"].as_str().ok_or_else(|| {
                CommandError::with_code("set_epoch_anchor: missing 'output_id'", "missing_field")
            })?;

            // Withdrawal form: `{"clear": true}` carries no anchor fields.
            // The manager sends it when a group is deleted, when a member
            // leaves the roster, and as the first half of a re-mint — the
            // emitter drops back to the closed form and resumes publishing
            // mint observations so a fresh anchor can be derived. Checked
            // before the field extraction below, which would otherwise
            // reject a well-formed disarm for "missing 'pcr_27mhz'".
            if action["clear"].as_bool().unwrap_or(false) {
                let acc = flow_manager.output_stats(output_id).ok_or_else(|| {
                    CommandError::with_code(
                        format!("set_epoch_anchor: unknown or not-running output '{output_id}'"),
                        "unknown_output",
                    )
                })?;
                acc.epoch_anchor_cell.store_disarm();
                tracing::info!(output_id, "epoch-lock group anchor withdrawn");
                return Ok(Some(serde_json::json!({
                    "output_id": output_id,
                    "cleared": true,
                })));
            }

            let pcr_27mhz = action["pcr_27mhz"].as_u64().ok_or_else(|| {
                CommandError::with_code("set_epoch_anchor: missing 'pcr_27mhz'", "missing_field")
            })?;
            let unix_ns = action["unix_ns"].as_i64().ok_or_else(|| {
                CommandError::with_code("set_epoch_anchor: missing 'unix_ns'", "missing_field")
            })?;
            let generation = action["generation"].as_u64().ok_or_else(|| {
                CommandError::with_code("set_epoch_anchor: missing 'generation'", "missing_field")
            })? as u32;
            let effective_from_pcr = action["effective_from_pcr"].as_u64();

            if pcr_27mhz >= crate::engine::epoch_lock::PCR_MODULUS_27MHZ {
                return Err(CommandError::with_code(
                    format!(
                        "set_epoch_anchor: pcr_27mhz {pcr_27mhz} exceeds the PCR modulus {}",
                        crate::engine::epoch_lock::PCR_MODULUS_27MHZ
                    ),
                    "invalid_field",
                ));
            }
            if unix_ns <= 0 {
                return Err(CommandError::with_code(
                    "set_epoch_anchor: unix_ns must be a positive UNIX-epoch nanosecond instant",
                    "invalid_field",
                ));
            }
            // Generation 0 is the disarm sentinel, so it can never name a
            // real anchor. Refusing it here keeps a manager bug (or a
            // hand-rolled command) from publishing an "anchor" the emitter
            // would read as a withdrawal and then report as generation 0 —
            // which the manager would see as a member permanently a
            // generation behind, and re-push forever.
            if generation == crate::engine::epoch_lock::DISARM_GENERATION {
                return Err(CommandError::with_code(
                    "set_epoch_anchor: generation 0 is reserved for the withdrawal form \
                     (send {\"clear\": true}); real anchors are minted from 1",
                    "invalid_field",
                ));
            }

            // Reach the running output's accumulator, which owns the live
            // anchor cell. Absent means the output is not running, and a
            // silent success there would leave the manager believing the
            // group is armed when one member never got the anchor.
            let acc = flow_manager
                .output_stats(output_id)
                .ok_or_else(|| {
                    CommandError::with_code(
                        format!("set_epoch_anchor: unknown or not-running output '{output_id}'"),
                        "unknown_output",
                    )
                })?;
            acc.epoch_anchor_cell
                .store(crate::engine::epoch_lock::SourceAnchor {
                    pcr_27mhz,
                    unix_ns: unix_ns as i128,
                    generation,
                    effective_from_pcr,
                });
            tracing::info!(
                output_id,
                generation,
                pcr_27mhz,
                unix_ns,
                ?effective_from_pcr,
                "epoch-lock group anchor published"
            );
            Ok(Some(serde_json::json!({
                "output_id": output_id,
                "generation": generation,
            })))
        }
        "reset_counters" => {
            let flow_id = action["flow_id"].as_str().ok_or_else(|| {
                CommandError::with_code("reset_counters: missing 'flow_id'", "missing_field")
            })?;
            let scope = action["scope"].as_str().unwrap_or("all");
            let runtime = flow_manager.get_runtime(flow_id).ok_or_else(|| {
                CommandError::with_code(
                    format!("reset_counters: unknown flow '{flow_id}'"),
                    "unknown_flow",
                )
            })?;
            runtime.stats.reset_counters(scope);
            tracing::info!(flow_id, scope, "operator reset counters");
            Ok(Some(serde_json::json!({
                "flow_id": flow_id,
                "scope": scope,
            })))
        }
        _ => Err(CommandError::with_code(format!("Unknown command: {action_type}"), "unknown_action")),
    }
}

#[cfg(feature = "replay")]
async fn dispatch_replay_input_command(
    action_type: &str,
    action: &serde_json::Value,
    cmd_tx: tokio::sync::mpsc::Sender<crate::replay::ReplayCommand>,
) -> Result<Option<serde_json::Value>, CommandError> {
    use crate::replay::ReplayCommand;
    match action_type {
        "cue_clip" => {
            let clip_id = action["clip_id"].as_str()
                .ok_or("cue_clip: missing 'clip_id'")?
                .to_string();
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::Cue { clip_id, reply: tx }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_clip_not_found"))?;
            Ok(Some(serde_json::json!({})))
        }
        "play_clip" => {
            let clip_id = action["clip_id"].as_str().map(|s| s.to_string());
            let from_pts_90khz = action["from_pts_90khz"].as_u64();
            let to_pts_90khz = action["to_pts_90khz"].as_u64();
            let speed = action["speed"].as_f64().map(|v| v as f32);
            let start_at_unix_ms = action["start_at_unix_ms"].as_u64();
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::Play {
                clip_id, from_pts_90khz, to_pts_90khz,
                speed, start_at_unix_ms,
                reply: tx,
            }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_clip_not_found"))?;
            Ok(Some(serde_json::json!({})))
        }
        "stop_playback" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::Stop { reply: tx }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::new(e.to_string()))?;
            Ok(Some(serde_json::json!({})))
        }
        "set_speed" => {
            let speed = action["speed"].as_f64()
                .ok_or("set_speed: missing 'speed'")?
                as f32;
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::SetSpeed { speed, reply: tx }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_invalid_speed"))?;
            Ok(Some(serde_json::json!({})))
        }
        "step_frame" => {
            let dir_str = action["direction"].as_str().unwrap_or("forward");
            let direction = match dir_str {
                "backward" | "back" | "rev" | "reverse" =>
                    crate::replay::StepDirection::Backward,
                _ => crate::replay::StepDirection::Forward,
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::StepFrame { direction, reply: tx }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            let ack = rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::new(e.to_string()))?;
            Ok(Some(serde_json::json!({
                "pts_90khz": ack.pts_90khz,
                "segment_id": ack.segment_id,
                "byte_offset": ack.byte_offset,
            })))
        }
        "scrub_playback" => {
            let pts_90khz = action["pts_90khz"].as_u64()
                .ok_or("scrub_playback: missing 'pts_90khz'")?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            cmd_tx.send(ReplayCommand::Scrub { pts_90khz, reply: tx }).await
                .map_err(|_| CommandError::new("replay input is gone".to_string()))?;
            let ack = rx.await
                .map_err(|_| CommandError::new("replay input dropped reply".to_string()))?
                .map_err(|e| CommandError::with_code(e.to_string(), "replay_clip_not_found"))?;
            Ok(Some(serde_json::to_value(ack).unwrap_or_default()))
        }
        _ => Err(CommandError::with_code(
            format!("Unknown replay input command: {action_type}"),
            "unknown_action",
        )),
    }
}

/// What a failed `FlowManager::remove_output` actually means, so the config
/// edit behind it can be allowed or refused on evidence instead of on hope.
///
/// `remove_output` returns exactly two errors and they do not mean the same
/// thing: "Output '<id>' not found in flow" is authoritative about the output,
/// while "Flow '<id>' is not running" says nothing about it at all. Reading
/// the second as the first is what lets an output keep emitting after the
/// config has dropped it — see the long note at the `remove_output` command
/// arm for how a restart resurrects it.
#[derive(Debug, PartialEq, Eq)]
enum FailedOutputRemoval {
    /// The flow is running and holds no task for this output — a passive
    /// output (only `OutputConfig::active()` ones are spawned), or one that
    /// is already gone. Nothing of it is on the wire.
    NotAttached,
    /// The flow is running and still holds the output, so the removal failed
    /// for some other reason. Unreachable today, kept because acking success
    /// here is the one outcome that must never happen.
    StillAttached,
    /// Absent from the registry while something is bringing it back —
    /// `destroy_flow` mid-teardown, or `create_flow` not yet finished
    /// inserting. Its rebuild resolves from a snapshot taken before the
    /// config edit, so the edit has to wait.
    BetweenLives { why: &'static str },
    /// Absent from the registry and not coming back on its own: a disabled
    /// flow, or one no longer in the config. The config is the only plane
    /// that still describes this output.
    FlowAbsent,
}

/// Classify a failed runtime removal. `enabled_in_config` must be read under
/// the same guard the config edit will run under, or it can move between the
/// decision and the act.
async fn classify_failed_output_removal(
    flow_manager: &FlowManager,
    flow_id: &str,
    output_id: &str,
    enabled_in_config: bool,
) -> FailedOutputRemoval {
    match flow_manager.running_output_ids(flow_id).await {
        Some(ids) if ids.iter().any(|id| id == output_id) => {
            FailedOutputRemoval::StillAttached
        }
        Some(_) => FailedOutputRemoval::NotAttached,
        // `is_stopping` catches the teardown half of a restart. It does NOT
        // catch the bring-up half: `create_flow` inserts into the registry
        // only after every task has spawned, so for the length of a flow's
        // bring-up it is in neither map while its outputs come up. `enabled`
        // is what covers that, on the same reasoning `activate_input` uses to
        // refuse a Take against a flow it cannot see.
        None if flow_manager.is_stopping(flow_id) => FailedOutputRemoval::BetweenLives {
            why: "is being torn down",
        },
        None if enabled_in_config => FailedOutputRemoval::BetweenLives {
            why: "is enabled but not in the registry, so it is most likely restarting",
        },
        None => FailedOutputRemoval::FlowAbsent,
    }
}

/// A failed runtime removal that must NOT be followed by a config edit, plus
/// the sentence to hand back to whichever control surface asked.
///
/// Both surfaces refuse on both variants; they differ only in how a refusal is
/// spelled on the wire — `command_ack.error_code` on the manager WS path, an
/// HTTP status on the REST one — so the message is built here and the envelope
/// is chosen by the caller.
pub(crate) enum OutputDetachRefusal {
    /// The flow is running and still holds the output. Acking success here is
    /// the one outcome that must never happen.
    StillAttached(String),
    /// The flow is between lives. Retryable, and the message says so.
    BetweenLives(String),
}

/// Reconcile a failed `FlowManager::remove_output` against the runtime, and say
/// whether the config edit behind it may proceed.
///
/// `Ok(())` means nothing of the output can be running, the two planes have
/// been reconciled by hand, and a Warning `output_detached_without_runtime_removal`
/// event has been emitted recording that. `Err(_)` means the caller must leave
/// the config alone and report the refusal.
///
/// **`enabled_in_config` must be read under the same guard the config edit will
/// run under**, or it can move between the decision and the act. This function
/// deliberately does not read it itself: the runtime removal cannot be done
/// under that guard (`FlowRuntime::remove_output` awaits the output task's join
/// with a 5 s timeout), so the sequence is removal → take guard → read
/// `enabled` → call this, and only the caller holds the guard.
///
/// Shared by the `remove_output` manager command and
/// `DELETE /api/v1/flows/{flow_id}/outputs/{output_id}`. It is shared rather
/// than duplicated because the duplicate is what went wrong: the REST mirror
/// gated its runtime removal on `is_running` and swallowed the result, so a
/// flow that was mid-teardown or mid-bring-up skipped the runtime plane
/// entirely and had its config edited anyway — the divergence the WS side had
/// just closed.
pub(crate) async fn resolve_failed_output_removal(
    flow_manager: &FlowManager,
    flow_id: &str,
    output_id: &str,
    enabled_in_config: bool,
    runtime_error: &anyhow::Error,
) -> Result<(), OutputDetachRefusal> {
    // Only the two "nothing of it can be running" verdicts allow the config
    // edit; the other two are refused so no surface reports a removal that did
    // not happen.
    let detached_because =
        match classify_failed_output_removal(flow_manager, flow_id, output_id, enabled_in_config)
            .await
        {
            FailedOutputRemoval::NotAttached => {
                "the flow is running and had no task for it (a passive output, or one \
                 already gone)"
            }
            FailedOutputRemoval::FlowAbsent => "the flow is not running",
            FailedOutputRemoval::StillAttached => {
                return Err(OutputDetachRefusal::StillAttached(format!(
                    "Output '{output_id}' is still attached to running flow '{flow_id}' \
                     after a failed removal: {runtime_error}"
                )));
            }
            FailedOutputRemoval::BetweenLives { why } => {
                return Err(OutputDetachRefusal::BetweenLives(format!(
                    "Flow '{flow_id}' {why} — refusing to detach output '{output_id}' from \
                     the config, because a rebuild resolves from a snapshot that still lists \
                     it and would leave it running with nothing in the config to remove it \
                     by. Retry shortly, or disable the flow first if it is not coming back."
                )));
            }
        };
    tracing::warn!(
        output_id, flow_id, error = %runtime_error, reason = detached_because,
        "remove_output: nothing to stop in the runtime; detaching from the config"
    );
    // The success path already emits from `FlowManager::remove_output`; this
    // degraded one emitted nothing at all, so the only record that the two
    // planes had been reconciled by hand was a log line on the node.
    flow_manager.event_sender().emit_flow_with_details(
        EventSeverity::Warning,
        category::FLOW,
        format!(
            "Output '{output_id}' detached from flow '{flow_id}' in the config only — \
             {detached_because}"
        ),
        flow_id,
        serde_json::json!({
            "error_code": "output_detached_without_runtime_removal",
            "flow_id": flow_id,
            "output_id": output_id,
            "reason": detached_because,
            "runtime_error": runtime_error.to_string(),
        }),
    );
    Ok(())
}

/// Diff outputs between old and new config, applying surgical hot-add/remove.
///
/// Reconcile a running flow's outputs against the new config.
///
/// The "currently attached" set is read from **runtime state** (the keys of
/// `FlowRuntime.output_handles`), not from the old config. This is the whole
/// point — diffing config-vs-config misses orphans, i.e. outputs that stayed
/// running after a previous update where teardown didn't complete (e.g. an
/// output task that didn't respond to cancel in time and got detached). Once
/// the config's `output_ids` drifts away from what's actually running, a pure
/// config-vs-config diff sees "no change" and can never recover. Diffing
/// runtime-vs-new-config always tears down every orphan on the next update.
///
/// For `update_flow`, `old_config` and `new_config` are the same reference
/// (outputs live at the top level and the command only mutates the flow).
/// For `update_config` they are the old and new configs respectively — the
/// old config is only consulted to detect when an output definition changed
/// under an ID that is present in both (so we can replace it).
async fn diff_outputs(
    flow_manager: &FlowManager,
    flow_id: &str,
    new_output_ids: &[String],
    new_config: &AppConfig,
) -> OutputDiffOutcome {
    diff_outputs_inner(flow_manager, flow_id, new_output_ids, new_config, new_config).await
}

/// Surgically reconcile a running flow's input set against `new_input_ids`,
/// dispatching `add_input` / `remove_input` per delta. The output side is
/// not touched — call [`diff_outputs`] afterwards if outputs also changed.
///
/// `input_defs` provides the canonical [`InputDefinition`] lookup for the
/// added side. For `update_flow` this is the manager's current `cfg.inputs`;
/// for `update_config` it's `new_config.inputs`.
///
/// **Hitless legs**: the caller routes an edit whose saved roster gains or
/// loses an id in `FlowManager::flow_hitless_inputs(flow_id)` to a full
/// restart (`input_delta_touches_hitless`). An id the saved roster already
/// lists that is not running is added here even when the running plan reads
/// it as a Hitless leg: the engine starts it and the slot takes it in place.
///
/// Bind failures on hot-added listener inputs (SRT-listener / RIST / RTSP /
/// WHIP server) are detected via [`wait_for_first_bind_failure`]; on
/// failure the just-added input is rolled back via
/// `FlowManager::roll_back_added_input`, which takes out a Hitless leg's
/// input too (edge#247: `remove_input` refused it, leaving a member with no
/// task that every retry met as `input_already_member`). The
/// helper continues processing the remaining deltas rather than aborting
/// the whole reconcile — a `port_conflict` on one input shouldn't block
/// applying changes to another.
/// Whether two `input_ids` lists differ as **sets** (order-insensitive).
///
/// The manager's flow modal rebuilds `input_ids` from the checkbox DOM, which
/// is rendered in the node's *global inputs* order — not the flow's stored
/// `input_ids` order. So a metadata-only edit (e.g. changing the thumbnail
/// cadence) can re-serialise `input_ids` in a different order with no real
/// membership change. An ordered `!=` comparison would treat that as an input
/// change and route the edit through the hitless-check + surgical reconcile
/// (or even a full restart) path, momentarily disturbing the active input —
/// the flow "freezes" until the operator re-activates a source in the
/// switcher. Input order carries no runtime meaning (`diff_inputs`, the
/// active-input selection, and hitless legs are all keyed by id, not
/// position), so a pure reorder must be a no-op.
fn input_set_changed(old: &[String], new: &[String]) -> bool {
    if old.len() != new.len() {
        return true;
    }
    let mut a: Vec<&str> = old.iter().map(|s| s.as_str()).collect();
    let mut b: Vec<&str> = new.iter().map(|s| s.as_str()).collect();
    a.sort_unstable();
    b.sort_unstable();
    a != b
}

/// Hold every flow's on-air input where it is across a whole-config push.
///
/// Activation belongs to the `activate_input` command — the same rule the
/// `update_input` handler states and follows with its one-line
/// `input.active = old.active`. This is that rule for the other route.
///
/// It matters because the manager pushes a **cached copy** of the node's own
/// config, not a freshly-composed one: `push_device_name_to_edge` patches a
/// single key on the blob it already had and sends the rest back verbatim. If
/// that cache is stale — an operator hit Take after it was taken — honouring
/// the `active` flags in it would cut the flow back to the previously-live
/// input as a side effect of renaming the node. Nothing about that push says
/// "change what is on air", so nothing about it should.
///
/// Holding it also keeps `config.json` tracking the runtime instead of
/// drifting from it, which matters beyond this push: `resolve_flow` reads
/// `active` at flow start, so a restart now comes back up on whatever was
/// genuinely on air rather than on whatever the last config push happened to
/// say.
///
/// A flow's **incumbent** is the first member of its new roster that the
/// same flow (by id) listed before the push and that was flagged active
/// then: what that flow had on air. An input flagged active in another flow,
/// or in none (`active` defaults to true), is not one, so a push moving an
/// input on air elsewhere into a flow ahead of the input that flow has on air
/// leaves the flow's own on air and the moved one passive. Up to 0.119.0 the
/// first member flagged active anywhere was taken, so such a push saved the
/// moved input active and the flow's own passive while the runtime kept the
/// flow's own on air, and the flow's next restart put the moved input on air.
///
/// Two deliberate exemptions:
///
/// - **A flow with no incumbent** (brand new, nothing activated yet, or its
///   input on air taken away by the push) takes the pushed activation as-is.
///   There is nothing on air to protect, and refusing would leave the flow
///   unable to start on a chosen input.
/// - **Assembled (PID-bus) flows** are left alone entirely. Every member runs
///   concurrently there and the `active` flag is unused on that path, so
///   rewriting it would be churn with no meaning — the same carve-out
///   `validate_config` makes when it counts active inputs.
fn hold_active_inputs(old: &AppConfig, new: &mut AppConfig) {
    // Collected first: the members and the incumbent are read off
    // `new.flows` while the flags are written to `new.inputs`.
    let held: Vec<(String, Vec<String>, String)> = new
        .flows
        .iter()
        .filter(|flow| !is_assembled(flow))
        .filter_map(|flow| {
            let listed_before = &old.flows.iter().find(|f| f.id == flow.id)?.input_ids;
            let incumbent = flow.input_ids.iter().find(|id| {
                listed_before.contains(*id) && old.inputs.iter().any(|i| i.id == **id && i.active)
            })?;
            Some((flow.id.clone(), flow.input_ids.clone(), incumbent.clone()))
        })
        .collect();

    for (flow_id, members, incumbent) in held {
        for id in members {
            let Some(def) = new.inputs.iter_mut().find(|i| i.id == id) else {
                continue;
            };
            let on_air = def.id == incumbent;
            if def.active != on_air {
                tracing::info!(
                    "Config diff: holding input '{}' at active={on_air} on flow '{flow_id}' \
                     (push said {}) — activation is owned by the activate_input command, \
                     not a config push",
                    def.id,
                    def.active,
                );
            }
            def.active = on_air;
        }
    }
}

/// Whether `flow` is assembled (PID-bus, `kind` `spts` or `mpts`): every
/// member runs at once, and the input on air is no more than the active
/// pointer, which nothing on the path reads. [`hold_active_inputs`] leaves
/// such a flow's flags alone for it, and a whole-config push never rebuilds
/// one to put a member on air ([`reconcile_inputs`], [`settle_held_back`]).
fn is_assembled(flow: &FlowConfig) -> bool {
    flow.assembly
        .as_ref()
        .is_some_and(|a| !matches!(a.kind, crate::config::models::AssemblyKind::Passthrough))
}

/// Hold every output's `active` flag across a whole-config push.
///
/// [`hold_active_inputs`] for outputs, with none of its exemptions, because
/// there is no at-most-one rule here: `active` says whether a task may exist,
/// and only `activate_output` and `POST /api/v1/outputs/{id}/active` change it
/// on an existing output. The manager pushes a cached copy of the node's
/// config, so a stale flag could otherwise switch an on-air output off, or
/// switch back on one an operator switched off, as a side effect of renaming
/// the node. An id absent from `old` is a creation and takes its given value.
fn hold_active_outputs(old: &AppConfig, new: &mut AppConfig) {
    for output in &mut new.outputs {
        let Some(stored) = old.outputs.iter().find(|o| o.id() == output.id()) else {
            continue;
        };
        if output.active() != stored.active() {
            tracing::info!(
                "Config diff: holding output '{}' at active={} (push said {}) — activation is \
                 owned by the activate_output command, not a config push",
                output.id(),
                stored.active(),
                output.active(),
            );
            output.set_active(stored.active());
        }
    }
}

/// The running flow that lists `output_id`, the flow an edit to that output acts
/// on. `AppConfig::flow_using_output` cannot answer this: uniqueness is enforced
/// only among enabled flows, so its first match can be a disabled flow listing
/// the same id.
pub(crate) fn running_flow_listing_output(
    flow_manager: &FlowManager,
    cfg: &AppConfig,
    output_id: &str,
) -> Option<String> {
    cfg.flows
        .iter()
        .find(|f| f.output_ids.iter().any(|id| id == output_id) && flow_manager.is_running(&f.id))
        .map(|f| f.id.clone())
}

/// What [`apply_output_activation`] did, once it found the output. The config
/// holds the flag that stands either way, so the caller persists either way.
pub(crate) enum OutputActivation {
    /// The runtime follows the flag, or no running flow lists the output and
    /// the flag is all there is to change: flow start honours it.
    Applied,
    /// The running flow could not follow the press. The caller persists, then
    /// reports this sentence. A refused start leaves the flag as it was. A stop
    /// fails only when another route has already stopped the task, so the flag
    /// stays passive.
    Failed(String),
}

/// `output_id` as flow start would run it on `flow_id`: out of
/// [`AppConfig::resolve_flow`], so the `epoch_lock` gate there applies.
fn resolved_output(
    cfg: &AppConfig,
    flow_id: &str,
    output_id: &str,
) -> anyhow::Result<OutputConfig> {
    let flow = cfg
        .flows
        .iter()
        .find(|f| f.id == flow_id)
        .ok_or_else(|| anyhow::anyhow!("Flow '{flow_id}' not found in config"))?;
    cfg.resolve_flow(flow)?
        .outputs
        .into_iter()
        .find(|o| o.id() == output_id)
        .ok_or_else(|| anyhow::anyhow!("Flow '{flow_id}' does not list output '{output_id}'"))
}

/// Set an output's `active` flag and apply it on the running flow that lists
/// the output.
///
/// Shared by the `activate_output` manager command and
/// `POST /api/v1/outputs/{output_id}/active`, each under the config write guard
/// it holds across this call and the persist that follows; the message is built
/// here and the envelope is chosen by the caller, as with
/// [`OutputDetachRefusal`].
///
/// A start runs the definition as it stands in the config now, resolved as at
/// flow start. A running flow's start-time snapshot is no use here: it holds the
/// old definition of an output edited while passive, and nothing of one assigned
/// after the flow started. A stop reads only the id and the flag, so it needs no
/// resolving and works whatever else is wrong with the flow.
///
/// A start the engine refuses puts the flag back. The same refusal recurs at
/// every flow start, where it takes the whole flow off air, so a refused press
/// must not leave the flag set. A socket failure is not seen here: an output
/// opens its socket on its own task, after this returns, so that reads as
/// `Applied`.
///
/// `Err` is the not-found message, with nothing changed.
pub(crate) async fn apply_output_activation(
    flow_manager: &FlowManager,
    cfg: &mut AppConfig,
    output_id: &str,
    active: bool,
) -> Result<OutputActivation, String> {
    let idx = cfg
        .outputs
        .iter()
        .position(|o| o.id() == output_id)
        .ok_or_else(|| format!("Output '{output_id}' not found"))?;
    let previous = cfg.outputs[idx].active();
    cfg.outputs[idx].set_active(active);
    let Some(flow_id) = running_flow_listing_output(flow_manager, cfg, output_id) else {
        return Ok(OutputActivation::Applied);
    };
    let definition = if active {
        resolved_output(cfg, &flow_id, output_id)
    } else {
        Ok(cfg.outputs[idx].clone())
    };
    let applied = match definition {
        Ok(definition) => flow_manager.set_output_active(&flow_id, definition).await,
        Err(e) => Err(e),
    };
    let Err(e) = applied else {
        return Ok(OutputActivation::Applied);
    };
    tracing::warn!("set_output_active failed for '{flow_id}': {e}");
    if active {
        cfg.outputs[idx].set_active(previous);
        return Ok(OutputActivation::Failed(format!(
            "Output '{output_id}' was not switched on: flow '{flow_id}' could not start it, and \
             its active flag stays {previous}: {e}"
        )));
    }
    Ok(OutputActivation::Failed(format!(
        "Output '{output_id}' saved with active=false, but flow '{flow_id}' could not stop it: {e}"
    )))
}

/// Hold a flow's recorder across a whole-config push that does not model it.
///
/// `flow.recording` has a second owner: `configure_recording`, which the
/// manager's DVR provisioning uses to arm a recorder on whatever flow an
/// operator nominated — including one hand-written in this node's own config,
/// which the manager has no row for. Nothing writes that value back into the
/// manager's cached copy of the config, so the cached copy predates the arming.
///
/// Pushing that cached copy back would then deserialise `recording` as `None`,
/// and `recording` is in [`flow_fields_requiring_restart`] — so a config-history
/// restore, a visual deploy, or a reconcile retry would both disarm the live
/// DVR session's recorder *and* take the flow off air to do it, leaving the
/// session reading healthy while every later clip silently degrades to
/// whole-segment precision.
///
/// The test is key presence in the pushed JSON, not `None` after
/// deserialisation: **absent** means "this caller does not model the field",
/// while an explicit `"recording": null` is a caller that does model it and
/// means to clear it. That distinction is what keeps the manager's flow modal —
/// which does round-trip `recording` — able to turn recording off.
fn hold_recording(old: &AppConfig, new: &mut AppConfig, pushed: &serde_json::Value) {
    let pushed_flows = pushed.get("flows").and_then(|f| f.as_array());
    for flow in &mut new.flows {
        let modelled = pushed_flows.is_some_and(|flows| {
            flows.iter().any(|f| {
                f.get("id").and_then(|v| v.as_str()) == Some(flow.id.as_str())
                    && f.get("recording").is_some()
            })
        });
        if modelled {
            continue;
        }
        let Some(prev) = old.flows.iter().find(|f| f.id == flow.id).and_then(|f| f.recording.clone())
        else {
            continue;
        };
        if flow.recording.as_ref() != Some(&prev) {
            tracing::info!(
                "Config diff: holding flow '{}' recorder as configured — the push does not \
                 model `recording`, which the configure_recording command owns",
                flow.id,
            );
        }
        flow.recording = Some(prev);
    }
}

/// The flow-level fields whose change forces a full restart of a running
/// flow, named. Empty means nothing restart-worthy changed.
///
/// **Shared by both routes on purpose.** `update_flow` (per-flow edit) and
/// `update_config` (whole-config push) each have to make this decision, and
/// for a long time only the first made it properly: the config diff compared
/// `bandwidth_limit` alone, so a `recording` or `content_analysis` change
/// arriving on a whole-config push was validated, persisted, echoed back by
/// `/config` — and never applied. A field is easy to add to one list and
/// forget in the other, so there is one list.
///
/// Why each field is here:
///
/// - `bandwidth_limit` sizes the flow's broadcast channel at construction.
/// - `content_analysis` tier toggles are baked in at `FlowRuntime::start`,
///   where the analyser tasks are spawned. Without a restart the operator
///   flips the switch in the manager UI and nothing visible happens.
/// - `recording` is owned by `spawn_writer`, which also runs at start and
///   holds the recording handle for the flow's lifetime. A mid-flight diff
///   never tears that handle down, so unchecking `recording.enabled` would
///   silently leave the writer rolling pre-roll TS to disk.
/// - `master_clock` selects the clock the whole flow is paced against.
/// - `assembly` keys passthrough vs assembled in `FlowRuntime::start`, and
///   the live SPTS/MPTS assembler task is owned for the flow's lifetime —
///   the surgical output-only diff never tears it down, so an assembly-less
///   config would persist while the assembler kept emitting. (Same-boundary
///   assembly edits still hot-swap via `update_flow_assembly`; this catches
///   plan changes routed through the two generic handlers — notably the
///   manager's "Convert to passthrough" button.)
///
/// Deliberately absent: `name`, `media_analysis`, `thumbnail` and
/// `thumbnail_interval_secs`. Their runtime binding is baked in at spawn too,
/// but they are not worth a disruptive restart — they persist and take effect
/// at the next start. `input_ids` / `output_ids` are the roster diffs'
/// business, and an edit to a member's definition is
/// [`changed_input_definitions`].
fn flow_fields_requiring_restart(old: &FlowConfig, new: &FlowConfig) -> Vec<&'static str> {
    let mut changed = Vec::new();
    if old.bandwidth_limit != new.bandwidth_limit {
        changed.push("bandwidth_limit");
    }
    if old.content_analysis != new.content_analysis {
        changed.push("content_analysis");
    }
    if old.recording != new.recording {
        changed.push("recording");
    }
    if old.master_clock != new.master_clock {
        changed.push("master_clock");
    }
    if old.assembly != new.assembly {
        changed.push("assembly");
    }
    changed
}

/// Whether any edited member is the flow's currently-active input.
///
/// The active input cannot be swapped in place — `FlowRuntime::remove_input`
/// refuses it (`active_input_in_use`) to keep the data path's "always have an
/// active source" invariant — so its edit needs the full restart. Asking up
/// front rather than discovering it mid-swap matters: a flow whose only input
/// is the active one is the common case, and a flow with several edited
/// members should not churn the standby ones only for the restart to tear
/// them down a moment later.
///
/// Activation is read from the config because `activate_input` writes it back
/// there (`def.active = def.id == input_id`), so the config's view and the
/// runtime's `active_input_tx` agree. `edited` names only members the flow
/// listed before the push too ([`changed_input_definitions`]), so an input the
/// push moves in from a flow that had it on air is not read here.
fn edited_includes_active_input(edited: &[String], inputs: &[InputDefinition]) -> bool {
    edited.iter().any(|id| {
        inputs
            .iter()
            .any(|def| def.id == *id && def.active)
    })
}

/// Which of a flow's inputs have had their **definition** edited.
///
/// `input_set_changed` answers "did the roster change"; this answers "did any
/// of the members change". They are different questions and only the first was
/// being asked, so an edit to an input that was already a member of a running
/// flow was persisted and never applied — the capture session kept the
/// definition it was created with while every UI, the unit's own `/config` and
/// the config-history snapshot showed the new one.
///
/// Measured on 2026-08-05: an SDI input created with `video_encode.bitrate_kbps
/// = 2000` produced 2 062 kbps; changing it to 16 000 on the running flow left
/// it at 2 084 kbps; deleting the input and re-creating it at 16 000 produced
/// 16 287 kbps. The value reached the unit each time.
///
/// **`active` is excluded deliberately.** Activation is owned by the
/// `activate_input` command — the same rule the `update_input` handler states
/// and follows — and treating an activation as an edit would tear down and
/// rebuild the input the operator just switched to, which is the one thing a
/// switcher must never do.
///
/// Only members both the flow's old roster `old_ids` and its new roster
/// `new_ids` list are compared, which is why it takes both: an input the flow
/// gains or gives up is the roster's business. One it gains, from another
/// flow or from none, is an addition, which [`reconcile_inputs`] makes with
/// its new definition (held back while another running flow still runs it),
/// so its definition changing too is no edit of a member. Up to 0.119.0 the
/// new roster alone was read, so a flow taking on an input whose definition
/// the push also changed took it for an edited member and was restarted for
/// it: it had been on air in the flow giving it up
/// ([`edited_includes_active_input`]), or the flow could not take out of its
/// runtime, to swap, an input it did not run.
fn changed_input_definitions(
    old_ids: &[String],
    new_ids: &[String],
    old: &[InputDefinition],
    new: &[InputDefinition],
) -> Vec<String> {
    fn find<'a>(list: &'a [InputDefinition], id: &str) -> Option<&'a InputDefinition> {
        list.iter().find(|item| item.id == id)
    }
    let mut changed = Vec::new();
    for id in new_ids.iter().filter(|id| old_ids.contains(*id)) {
        let (Some(before), Some(after)) = (find(old, id), find(new, id)) else {
            continue;
        };
        // Same comparison the `update_input` command makes, for the same
        // reason: these are the fields bound into the running task graph.
        if before.config != after.config
            || before.name != after.name
            || before.group != after.group
        {
            changed.push(id.clone());
        }
    }
    changed
}

#[cfg(test)]
mod input_diff_tests {
    use super::input_set_changed;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reorder_is_not_a_change() {
        // The freeze regression: the flow modal re-serialises input_ids in a
        // different order on a metadata-only edit. A pure reorder must NOT
        // register as an input-set change.
        assert!(!input_set_changed(&v(&["a", "b"]), &v(&["b", "a"])));
        assert!(!input_set_changed(&v(&["a", "b", "c"]), &v(&["c", "a", "b"])));
        assert!(!input_set_changed(&v(&["a"]), &v(&["a"])));
        assert!(!input_set_changed(&v(&[]), &v(&[])));
    }

    #[test]
    fn add_or_remove_is_a_change() {
        assert!(input_set_changed(&v(&["a"]), &v(&["a", "b"]))); // added
        assert!(input_set_changed(&v(&["a", "b"]), &v(&["a"]))); // removed
        assert!(input_set_changed(&v(&["a"]), &v(&["b"]))); // swapped
        assert!(input_set_changed(&v(&[]), &v(&["a"]))); // empty → one
        assert!(input_set_changed(&v(&["a"]), &v(&[]))); // one → empty (drops all)
    }
}

#[cfg(test)]
mod hold_active_inputs_tests {
    use super::hold_active_inputs;
    use crate::config::models::AppConfig;

    /// `id`, and which member (if any) is on air.
    fn config(inputs: &[(&str, bool)], flow: serde_json::Value) -> AppConfig {
        let inputs: Vec<serde_json::Value> = inputs
            .iter()
            .map(|(id, active)| {
                serde_json::json!({
                    "id": id, "name": id, "active": active,
                    "type": "udp", "bind_addr": "0.0.0.0:5000"
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": {"listen_addr": "127.0.0.1", "listen_port": 8080},
            "inputs": inputs, "outputs": [], "flows": [flow]
        }))
        .expect("fixture")
    }

    fn passthrough(members: &[&str]) -> serde_json::Value {
        serde_json::json!({"id": "f", "name": "F", "input_ids": members})
    }

    fn active_of(cfg: &AppConfig) -> Vec<&str> {
        cfg.inputs
            .iter()
            .filter(|i| i.active)
            .map(|i| i.id.as_str())
            .collect()
    }

    /// The failure this exists for: the manager pushes a cached copy of the
    /// node's config, so a rename replaying a blob taken before the last Take
    /// would otherwise cut the flow back to the previously-live input.
    #[test]
    fn a_stale_push_cannot_move_what_is_on_air() {
        let on_node = config(&[("a", false), ("b", true)], passthrough(&["a", "b"]));
        let mut stale = config(&[("a", true), ("b", false)], passthrough(&["a", "b"]));
        hold_active_inputs(&on_node, &mut stale);
        assert_eq!(active_of(&stale), vec!["b"], "the live input must stay live");
    }

    /// Adding a member must not put it on air, whatever the push says.
    #[test]
    fn a_newly_pushed_member_does_not_take_over() {
        let on_node = config(&[("a", true)], passthrough(&["a"]));
        let mut adds_b = config(&[("a", false), ("b", true)], passthrough(&["a", "b"]));
        hold_active_inputs(&on_node, &mut adds_b);
        assert_eq!(active_of(&adds_b), vec!["a"]);
    }

    /// Nothing on air yet — the push decides, or the flow could never start
    /// on a chosen input.
    #[test]
    fn a_flow_with_no_incumbent_takes_the_pushed_activation() {
        let on_node = config(&[("a", false), ("b", false)], passthrough(&["a", "b"]));
        let mut pushed = config(&[("a", false), ("b", true)], passthrough(&["a", "b"]));
        hold_active_inputs(&on_node, &mut pushed);
        assert_eq!(active_of(&pushed), vec!["b"]);
    }

    /// A push that agrees with the runtime is left exactly as it arrived.
    #[test]
    fn an_agreeing_push_is_untouched() {
        let on_node = config(&[("a", true), ("b", false)], passthrough(&["a", "b"]));
        let mut same = config(&[("a", true), ("b", false)], passthrough(&["a", "b"]));
        hold_active_inputs(&on_node, &mut same);
        assert_eq!(active_of(&same), vec!["a"]);
    }

    /// Assembled flows run every member concurrently and never read `active`,
    /// so rewriting the flags there would be meaningless churn — the same
    /// carve-out `validate_config` makes.
    #[test]
    fn an_assembled_flow_is_left_alone() {
        let assembled = serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a", "b"],
            "assembly": {"kind": "spts"}
        });
        let on_node = config(&[("a", true), ("b", false)], assembled.clone());
        let mut pushed = config(&[("a", true), ("b", true)], assembled);
        hold_active_inputs(&on_node, &mut pushed);
        assert_eq!(active_of(&pushed), vec!["a", "b"]);
    }

    /// An input belonging to no flow has no on-air semantics to protect.
    #[test]
    fn an_unassigned_input_is_not_touched() {
        let on_node = config(&[("a", true), ("spare", false)], passthrough(&["a"]));
        let mut pushed = config(&[("a", true), ("spare", true)], passthrough(&["a"]));
        hold_active_inputs(&on_node, &mut pushed);
        assert_eq!(active_of(&pushed), vec!["a", "spare"]);
    }

    /// `inputs` as `(id, active)`, `None` leaving `active` out of the JSON
    /// (it defaults to true), and every flow in `flows`, as `(id, members)`.
    fn node(inputs: &[(&str, Option<bool>)], flows: &[(&str, &[&str])]) -> AppConfig {
        let inputs: Vec<serde_json::Value> = inputs
            .iter()
            .map(|(id, active)| {
                let mut input = serde_json::json!({
                    "id": id, "name": id, "type": "udp", "bind_addr": "0.0.0.0:5000"
                });
                if let Some(active) = active {
                    input["active"] = serde_json::json!(active);
                }
                input
            })
            .collect();
        let flows: Vec<serde_json::Value> = flows
            .iter()
            .map(|(id, members)| serde_json::json!({"id": id, "name": id, "input_ids": members}))
            .collect();
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": {"listen_addr": "127.0.0.1", "listen_port": 8080},
            "inputs": inputs, "outputs": [], "flows": flows
        }))
        .expect("fixture")
    }

    /// An input on air in flow `a` moved to flow `b`, which lists it ahead
    /// of `y`, its own input on air: `b` has `y` on air, not `x`, so `y`
    /// stays active and `x` joins passive. Up to 0.119.0 the first member
    /// flagged active anywhere was taken for `b`'s, so `x` was held active
    /// and `y` passive while `b` ran on `y`, and `b`'s next restart put `x`
    /// on air.
    #[test]
    fn an_input_on_air_in_another_flow_does_not_take_over() {
        let on_node = node(
            &[("x", Some(true)), ("w", Some(false)), ("y", Some(true))],
            &[("a", &["x", "w"]), ("b", &["y"])],
        );
        let mut pushed = node(
            &[("x", Some(true)), ("w", Some(true)), ("y", Some(true))],
            &[("a", &["w"]), ("b", &["x", "y"])],
        );
        hold_active_inputs(&on_node, &mut pushed);
        assert_eq!(active_of(&pushed), vec!["w", "y"]);
    }

    /// Nor does an input of no flow, flagged active or with `active` left
    /// out, which is true: nothing had it on air.
    #[test]
    fn an_input_of_no_flow_does_not_take_over() {
        for spare in [None, Some(true)] {
            let on_node = node(&[("spare", spare), ("y", Some(true))], &[("b", &["y"])]);
            let mut pushed = node(
                &[("spare", spare), ("y", Some(true))],
                &[("b", &["spare", "y"])],
            );
            hold_active_inputs(&on_node, &mut pushed);
            assert_eq!(active_of(&pushed), vec!["y"], "spare active: {spare:?}");
        }
    }

    /// A flow whose input on air the push takes away has no incumbent, so
    /// it takes the push's flags, even where it gains an input on air in
    /// another flow: `a` gives `x` up and takes on `z` from `c`, and the
    /// push flags `w`. Up to 0.119.0 `z`, on air in `c`, was held active in
    /// `a` too.
    #[test]
    fn a_flow_losing_its_input_on_air_takes_the_pushed_flags() {
        let on_node = node(
            &[
                ("x", Some(true)),
                ("w", Some(false)),
                ("z", Some(true)),
                ("c0", Some(false)),
            ],
            &[("a", &["x", "w"]), ("c", &["z", "c0"])],
        );
        let mut pushed = node(
            &[
                ("x", Some(false)),
                ("w", Some(true)),
                ("z", Some(false)),
                ("c0", Some(true)),
            ],
            &[("a", &["z", "w"]), ("c", &["c0"])],
        );
        hold_active_inputs(&on_node, &mut pushed);
        assert_eq!(active_of(&pushed), vec!["w", "c0"]);
    }
}

#[cfg(test)]
mod hold_active_outputs_tests {
    use super::hold_active_outputs;
    use crate::config::models::AppConfig;

    fn config(outputs: &[(&str, bool)]) -> AppConfig {
        let outputs: Vec<serde_json::Value> = outputs
            .iter()
            .map(|(id, active)| {
                serde_json::json!({
                    "id": id, "name": id, "active": active,
                    "type": "udp", "dest_addr": "127.0.0.1:5000"
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": {"listen_addr": "127.0.0.1", "listen_port": 8080},
            "outputs": outputs
        }))
        .expect("fixture")
    }

    fn active_of(cfg: &AppConfig, id: &str) -> bool {
        cfg.outputs.iter().find(|o| o.id() == id).expect("output").active()
    }

    /// A cached copy taken before the operator switched the output off must
    /// not switch it back on.
    #[test]
    fn a_stale_push_cannot_switch_a_passive_output_on() {
        let on_node = config(&[("o", false)]);
        let mut pushed = config(&[("o", true)]);
        hold_active_outputs(&on_node, &mut pushed);
        assert!(!active_of(&pushed, "o"));
    }

    /// Nor take an on-air output off air.
    #[test]
    fn a_stale_push_cannot_switch_an_active_output_off() {
        let on_node = config(&[("o", true)]);
        let mut pushed = config(&[("o", false)]);
        hold_active_outputs(&on_node, &mut pushed);
        assert!(active_of(&pushed, "o"));
    }

    /// Creation owns the first value, in both directions.
    #[test]
    fn an_id_the_node_does_not_have_keeps_its_given_value() {
        let on_node = config(&[("o", true)]);
        let mut pushed = config(&[("o", true), ("new-off", false), ("new-on", true)]);
        hold_active_outputs(&on_node, &mut pushed);
        assert!(!active_of(&pushed, "new-off"));
        assert!(active_of(&pushed, "new-on"));
    }
}

#[cfg(test)]
mod hold_recording_tests {
    use super::hold_recording;
    use crate::config::models::AppConfig;

    fn config(flow: serde_json::Value) -> (AppConfig, serde_json::Value) {
        let blob = serde_json::json!({
            "version": 2,
            "server": {"listen_addr": "127.0.0.1", "listen_port": 8080},
            "inputs": [], "outputs": [], "flows": [flow]
        });
        (serde_json::from_value(blob.clone()).expect("fixture"), blob)
    }

    fn armed() -> serde_json::Value {
        serde_json::json!({"enabled": true, "storage_id": "f", "segment_seconds": 10})
    }

    /// The failure this exists for: `configure_recording` armed the recorder,
    /// the manager's cached config predates that, and replaying it would both
    /// disarm the live DVR session and restart the flow to do it — because
    /// `recording` is a restart-forcing field.
    #[test]
    fn a_push_that_does_not_model_recording_cannot_disarm_it() {
        let (on_node, _) = config(serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a"], "recording": armed()
        }));
        let (mut stale, blob) =
            config(serde_json::json!({"id": "f", "name": "F", "input_ids": ["a"]}));
        hold_recording(&on_node, &mut stale, &blob);
        assert_eq!(
            stale.flows[0].recording,
            on_node.flows[0].recording,
            "the armed recorder must survive a push that says nothing about it"
        );
    }

    /// A caller that *does* model the field keeps its authority: an explicit
    /// null is the flow modal turning recording off, and must not be undone.
    #[test]
    fn an_explicit_null_still_clears_it() {
        let (on_node, _) = config(serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a"], "recording": armed()
        }));
        let (mut pushed, blob) = config(serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a"], "recording": null
        }));
        hold_recording(&on_node, &mut pushed, &blob);
        assert!(
            pushed.flows[0].recording.is_none(),
            "a push that models `recording` owns the answer"
        );
    }

    /// And a modelled change is applied, not held.
    #[test]
    fn a_modelled_edit_is_applied() {
        let (on_node, _) = config(serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a"], "recording": armed()
        }));
        let (mut pushed, blob) = config(serde_json::json!({
            "id": "f", "name": "F", "input_ids": ["a"],
            "recording": {"enabled": false, "storage_id": "f", "segment_seconds": 10}
        }));
        hold_recording(&on_node, &mut pushed, &blob);
        assert_eq!(
            pushed.flows[0].recording.as_ref().map(|r| r.enabled),
            Some(false)
        );
    }

    /// A flow that never had a recorder gains nothing.
    #[test]
    fn a_flow_with_no_recorder_is_left_alone() {
        let (on_node, _) = config(serde_json::json!({"id": "f", "name": "F", "input_ids": ["a"]}));
        let (mut pushed, blob) =
            config(serde_json::json!({"id": "f", "name": "F", "input_ids": ["a"]}));
        hold_recording(&on_node, &mut pushed, &blob);
        assert!(pushed.flows[0].recording.is_none());
    }
}

#[cfg(test)]
mod flow_restart_field_tests {
    use super::flow_fields_requiring_restart;
    use crate::config::models::FlowConfig;

    fn flow(extra: serde_json::Value) -> FlowConfig {
        let mut obj = serde_json::json!({"id": "f", "name": "Flow"});
        for (k, v) in extra.as_object().expect("object") {
            obj[k] = v.clone();
        }
        serde_json::from_value(obj).expect("fixture")
    }

    #[test]
    fn an_unchanged_flow_needs_no_restart() {
        let a = flow(serde_json::json!({}));
        let b = flow(serde_json::json!({}));
        assert!(flow_fields_requiring_restart(&a, &b).is_empty());
    }

    /// Each of these is baked into the task graph at `FlowRuntime::start`, so
    /// a change that does not restart is a change that never happens. Four of
    /// the five were missing from the `update_config` route entirely.
    #[test]
    fn every_start_time_field_forces_a_restart() {
        let base = flow(serde_json::json!({}));
        let cases = [
            (
                "bandwidth_limit",
                serde_json::json!({"bandwidth_limit": {"max_bitrate_mbps": 50.0, "action": "alarm"}}),
            ),
            ("content_analysis", serde_json::json!({"content_analysis": {}})),
            ("recording", serde_json::json!({"recording": {}})),
            ("master_clock", serde_json::json!({"master_clock": {"kind": "ptp"}})),
            ("assembly", serde_json::json!({"assembly": {"kind": "spts"}})),
        ];
        for (field, extra) in cases {
            let changed = flow(extra);
            assert_eq!(
                flow_fields_requiring_restart(&base, &changed),
                vec![field],
                "{field} must force a restart",
            );
            // Symmetric: clearing it back is equally a change.
            assert_eq!(flow_fields_requiring_restart(&changed, &base), vec![field]);
        }
    }

    /// The counterweight — these persist and apply at the next start rather
    /// than interrupting a live flow, so they must stay out of the list.
    #[test]
    fn cosmetic_and_subscriber_toggles_do_not_restart() {
        let base = flow(serde_json::json!({}));
        for extra in [
            serde_json::json!({"name": "Renamed"}),
            serde_json::json!({"media_analysis": false}),
            serde_json::json!({"thumbnail": false}),
            serde_json::json!({"thumbnail_interval_secs": 30}),
        ] {
            assert!(
                flow_fields_requiring_restart(&base, &flow(extra.clone())).is_empty(),
                "{extra} must not restart a running flow",
            );
        }
    }

    #[test]
    fn every_changed_field_is_named() {
        let a = flow(serde_json::json!({}));
        let b = flow(serde_json::json!({
            "recording": {}, "master_clock": {"kind": "ptp"}
        }));
        assert_eq!(
            flow_fields_requiring_restart(&a, &b),
            vec!["recording", "master_clock"]
        );
    }
}

#[cfg(test)]
mod input_definition_diff_tests {
    use super::{changed_input_definitions, edited_includes_active_input};
    use crate::config::models::InputDefinition;

    /// Built from JSON rather than by hand, which is both shorter and the
    /// shape these actually arrive in.
    fn input(id: &str, bind: &str) -> InputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": true,
            "type": "udp", "bind_addr": bind
        }))
        .expect("fixture")
    }
    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_unchanged_input_is_not_a_change() {
        let before = vec![input("a", "0.0.0.0:5000")];
        let after = vec![input("a", "0.0.0.0:5000")];
        assert!(changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &after).is_empty());
    }

    /// The bug this exists for: the definition changed, the roster did not.
    #[test]
    fn an_edited_input_is_a_change() {
        let before = vec![input("a", "0.0.0.0:5000")];
        let after = vec![input("a", "0.0.0.0:6000")];
        assert_eq!(
            changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &after),
            vec!["a"]
        );
    }

    /// **Activation must never look like an edit.** Tearing down and
    /// rebuilding the input somebody just switched to is the one thing a
    /// switcher must not do, which is why the `update_input` command
    /// deliberately preserves `active` and this comparison ignores it.
    #[test]
    fn activation_is_not_an_edit() {
        let before = vec![input("a", "0.0.0.0:5000")];
        let mut after = vec![input("a", "0.0.0.0:5000")];
        after[0].active = false;
        assert!(changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &after).is_empty());
    }

    /// A rename reaches the flow's own descriptors, so it counts — same rule
    /// the `update_input` command applies.
    #[test]
    fn a_rename_or_regroup_is_a_change() {
        let before = vec![input("a", "0.0.0.0:5000")];
        let mut renamed = vec![input("a", "0.0.0.0:5000")];
        renamed[0].name = "Camera 2".into();
        assert_eq!(
            changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &renamed),
            vec!["a"]
        );

        let mut regrouped = vec![input("a", "0.0.0.0:5000")];
        regrouped[0].group = Some("studio".into());
        assert_eq!(
            changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &regrouped),
            vec!["a"]
        );
    }

    /// Only what the flow actually uses. An edit to an input this flow does
    /// not carry must not restart it.
    #[test]
    fn an_input_this_flow_does_not_use_is_ignored() {
        let before = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:5001")];
        let after = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:9999")];
        assert!(changed_input_definitions(&ids(&["a"]), &ids(&["a"]), &before, &after).is_empty());
        let both = ids(&["a", "b"]);
        assert_eq!(changed_input_definitions(&both, &both, &before, &after), vec!["b"]);
    }

    /// Added and removed members belong to the roster diff, which reconciles
    /// them surgically. Reporting them here would force a restart for
    /// something `diff_inputs` handles without one.
    #[test]
    fn added_and_removed_members_are_left_to_the_roster_diff() {
        let before = vec![input("a", "0.0.0.0:5000")];
        let after = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:5001")];
        let (one, two) = (ids(&["a"]), ids(&["a", "b"]));
        assert!(changed_input_definitions(&one, &two, &before, &after).is_empty());
        assert!(changed_input_definitions(&two, &one, &after, &before).is_empty());
    }

    /// Nor does an input the flow gains or gives up count when the push
    /// changes its definition too, as it may when it moves the input from
    /// one flow to another: the flow gaining it adds it with its new
    /// definition. Up to 0.119.0 the new roster alone was read, so the flow
    /// gaining it took it for an edited member and was restarted for it.
    #[test]
    fn a_member_gained_or_given_up_with_a_new_definition_is_left_to_the_roster_diff() {
        let before = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:5001")];
        let after = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:6001")];
        let (one, two) = (ids(&["a"]), ids(&["a", "b"]));
        assert!(
            changed_input_definitions(&one, &two, &before, &after).is_empty(),
            "b, gained, is an addition"
        );
        assert!(
            changed_input_definitions(&two, &one, &before, &after).is_empty(),
            "b, given up, is a removal"
        );
        assert_eq!(
            changed_input_definitions(&ids(&["b", "a"]), &two, &before, &after),
            vec!["b"],
            "b, kept in another place in the roster, is an edited member"
        );
    }

    /// Every edited member is named, so the log says which.
    #[test]
    fn every_edited_member_is_reported() {
        let before = vec![input("a", "0.0.0.0:5000"), input("b", "0.0.0.0:5001")];
        let after = vec![input("a", "0.0.0.0:6000"), input("b", "0.0.0.0:6001")];
        let both = ids(&["a", "b"]);
        assert_eq!(
            changed_input_definitions(&both, &both, &before, &after),
            vec!["a", "b"]
        );
    }

    /// **Editing a standby input must not take the on-air one off air.** The
    /// active member is the one the engine refuses to swap in flight, so it
    /// alone escalates to a full flow restart; every other member is applied
    /// in place while the active input keeps feeding the outputs.
    #[test]
    fn only_an_edit_to_the_active_input_escalates_to_a_restart() {
        let mut on_air = input("a", "0.0.0.0:5000");
        on_air.active = true;
        let mut standby = input("b", "0.0.0.0:5001");
        standby.active = false;
        let inputs = vec![on_air, standby];

        assert!(
            !edited_includes_active_input(&ids(&["b"]), &inputs),
            "a standby edit must be swapped in place",
        );
        assert!(
            edited_includes_active_input(&ids(&["a"]), &inputs),
            "an edit to the on-air input needs the restart",
        );
        assert!(
            edited_includes_active_input(&ids(&["a", "b"]), &inputs),
            "one unswappable member is enough to restart",
        );
        assert!(!edited_includes_active_input(&[], &inputs));
        assert!(!edited_includes_active_input(&ids(&["missing"]), &inputs));
    }

    /// Issue #81's own shape: a single-input flow, so the edited input is
    /// also the active one and the restart is unavoidable.
    #[test]
    fn a_single_input_flow_always_restarts_for_its_own_edit() {
        let only = vec![input("a", "0.0.0.0:5000")]; // fixture is active: true
        assert!(edited_includes_active_input(&ids(&["a"]), &only));
    }

    /// **A manager echo must not restart anything.** This is the load-bearing
    /// precondition of the whole comparison, and it is invisible: the manager
    /// does not rebuild an input from its own model, it caches the JSON
    /// `GetConfig` handed it and pushes that blob back with one key patched
    /// (`push_device_name_to_edge` does exactly this for a rename). So the
    /// `old` side of the diff is an edge-native struct and the `new` side is
    /// that same struct after a serialize → deserialize trip. Any asymmetry —
    /// a lossy custom deserializer, a `default` that disagrees with what was
    /// serialized — turns a node rename into a restart of every flow on it.
    ///
    /// Verified across all 97 input definitions in `testbed/configs/` (16
    /// types) at the time of writing; pinned here on the variants that carry
    /// the asymmetry risk, since the testbed is a sibling repo and not
    /// checked out in CI.
    #[test]
    fn a_manager_round_trip_is_not_an_edit() {
        // `equalization: true` is the legacy boolean form, normalised by
        // `de_bond_equalization_mode` and re-emitted as `"auto"`; the explicit
        // `interface_addr: null` is dropped entirely by
        // `skip_serializing_if`. Both differ as JSON across the trip and must
        // still compare equal as structs.
        let fixtures = [
            serde_json::json!({
                "id": "srt-in", "name": "SRT ingest", "type": "srt",
                "mode": "listener", "local_addr": "0.0.0.0:9300", "latency_ms": 500,
                "audio_encode": {"codec": "mp2", "bitrate_kbps": 192},
                "video_encode": {"codec": "x264", "bitrate_kbps": 2000,
                                 "preset": "veryfast", "profile": "high"}
            }),
            serde_json::json!({
                "id": "udp-in", "name": "UDP", "type": "udp",
                "bind_addr": "0.0.0.0:5020", "interface_addr": null, "active": true
            }),
            serde_json::json!({
                "id": "bond-in", "name": "Bond RX", "type": "bonded",
                "bond_flow_id": 303, "hold_ms": 800, "equalization": true,
                "paths": [{"id": 0, "name": "lte-0",
                           "transport": {"type": "udp", "bind": "0.0.0.0:7300"}}]
            }),
            serde_json::json!({
                "id": "mp-in", "name": "Player", "type": "media_player",
                "active": false, "loop_playback": true,
                "sources": [{"kind": "ts", "name": "clip.ts"}]
            }),
            serde_json::json!({
                "id": "aud-in", "name": "2110-30 RX", "type": "st2110_30",
                "bind_addr": "239.83.10.31:20002", "interface_addr": "10.1.1.100",
                "sample_rate": 48000, "bit_depth": 24, "channels": 2,
                "packet_time_us": 1000, "payload_type": 97
            }),
        ];

        for fixture in fixtures {
            let on_edge: InputDefinition =
                serde_json::from_value(fixture.clone()).expect("fixture parses");
            // What GetConfig ships, cached verbatim by the manager.
            let shipped = serde_json::to_value(&on_edge).expect("serialize");
            // What update_config hands back.
            let echoed: InputDefinition =
                serde_json::from_value(shipped.clone()).expect("echo parses");

            let id = on_edge.id.clone();
            let reshipped = serde_json::to_value(&echoed).expect("serialize twice");
            let member = ids(&[&id]);
            assert!(
                changed_input_definitions(&member, &member, &[on_edge], &[echoed]).is_empty(),
                "'{id}' would restart its flow on an unmodified manager echo",
            );
            assert_eq!(shipped, reshipped, "'{id}' does not serialize idempotently");
        }
    }
}

#[cfg(test)]
mod config_diff_live_flow_tests {
    //! #89: drive `diff_inputs` against a **running** `FlowManager`.
    //!
    //! Three shipped bugs lived in exactly this gap — #85's on-air replacement,
    //! #87's missing write-back, #90's same-address swap — because every test
    //! covering the reconcile was a pure-function test of one helper, and the
    //! bugs were all in how the helpers compose against a real runtime.
    //!
    //! UDP inputs on loopback are used deliberately: they bind a real socket
    //! (so an address collision is a real EADDRINUSE, which is the whole point
    //! of the #90 case) but need no peer, so the tests are hermetic.
    use super::*;
    use crate::config::models::{AppConfig, FlowConfig, InputDefinition};
    use crate::stats::collector::StatsCollector;

    fn fm() -> Arc<FlowManager> {
        let stats = Arc::new(StatsCollector::new());
        let (event_sender, rx) = crate::manager::events::event_channel();
        // Keep the receiver alive: the emitters are best-effort, but dropping it
        // would make every event a send error and muddy the logs under -- --nocapture.
        Box::leak(Box::new(rx));
        let resource_state = Arc::new(crate::engine::resource_monitor::SystemResourceState::new());
        Arc::new(FlowManager::new(
            stats,
            false,
            event_sender,
            resource_state,
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ))
    }

    fn udp_input(id: &str, port: u16, active: bool) -> InputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": active,
            "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
        }))
        .expect("input fixture")
    }

    fn flow_with(ids: &[&str]) -> FlowConfig {
        serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1",
            "input_ids": ids, "output_ids": [],
        }))
        .expect("flow fixture")
    }

    fn config(inputs: Vec<InputDefinition>, ids: &[&str]) -> AppConfig {
        AppConfig {
            inputs,
            flows: vec![flow_with(ids)],
            ..Default::default()
        }
    }

    async fn start(fm: &Arc<FlowManager>, cfg: &AppConfig) {
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        fm.create_flow(resolved).await.expect("create_flow");
    }

    /// #87 + #85: dropping the on-air input moves air to a survivor AND reports
    /// it, so the caller can keep `config.json` tracking the runtime.
    #[tokio::test]
    async fn dropping_the_on_air_input_reports_the_forced_take() {
        let fm = fm();
        let cfg = config(
            vec![udp_input("a", 41801, true), udp_input("b", 41802, false)],
            &["a", "b"],
        );
        start(&fm, &cfg).await;

        let outcome = diff_inputs(&fm, "f1", &["b".to_string()], &cfg.inputs, &None).await;

        assert!(
            outcome.unreconciled.is_empty(),
            "removal of the on-air input should succeed after the reassignment, got {:?}",
            outcome.unreconciled
        );
        assert_eq!(
            outcome.forced_active.as_deref(),
            Some("b"),
            "the Take the reconciler performed must be reported, or config.json drifts (#87)"
        );
        let running = fm.running_input_ids("f1").await.unwrap_or_default();
        assert_eq!(running, vec!["b".to_string()], "runtime should hold only 'b'");
        let _ = fm.destroy_flow("f1").await;
    }

    /// #90: replacing an input with a different entity on the SAME address.
    /// Adds run before removals, so the incoming socket meets a port the
    /// outgoing input still holds; the deferred retry is what saves it.
    #[tokio::test]
    async fn same_address_swap_succeeds_via_the_deferred_retry() {
        let fm = fm();
        let mut cfg = config(
            vec![udp_input("keep", 41811, true), udp_input("old", 41812, false)],
            &["keep", "old"],
        );
        start(&fm, &cfg).await;

        // 'new' wants exactly the port 'old' is holding.
        cfg.inputs.push(udp_input("new", 41812, false));

        let outcome = diff_inputs(
            &fm,
            "f1",
            &["keep".to_string(), "new".to_string()],
            &cfg.inputs,
            &None,
        )
        .await;

        assert!(
            outcome.unreconciled.is_empty(),
            "a same-address swap must not condemn the flow to a restart, got {:?}",
            outcome.unreconciled
        );
        let mut running = fm.running_input_ids("f1").await.unwrap_or_default();
        running.sort();
        assert_eq!(
            running,
            vec!["keep".to_string(), "new".to_string()],
            "the incoming input must be running — before the retry it was silently dropped \
             and only the config claimed it (#90)"
        );
        let _ = fm.destroy_flow("f1").await;
    }

    /// #88: a flow that is not in the registry at all must not be diffed as if
    /// it were running with zero inputs — that adopted nothing and acked success.
    #[tokio::test]
    async fn absent_flow_is_reported_unreconciled_not_silently_empty() {
        let fm = fm();
        let cfg = config(vec![udp_input("a", 41821, true)], &["a"]);
        // Deliberately never started.
        let outcome = diff_inputs(&fm, "f1", &["a".to_string()], &cfg.inputs, &None).await;
        assert!(
            !outcome.unreconciled.is_empty(),
            "diffing a flow that is not running must escalate, not report success"
        );
    }

    /// The ordinary case still works: adding a second input to a live flow
    /// leaves both running and takes nothing off air.
    #[tokio::test]
    async fn adding_an_input_keeps_the_incumbent_on_air() {
        let fm = fm();
        let mut cfg = config(vec![udp_input("a", 41831, true)], &["a"]);
        start(&fm, &cfg).await;
        cfg.inputs.push(udp_input("b", 41832, false));

        let outcome = diff_inputs(
            &fm,
            "f1",
            &["a".to_string(), "b".to_string()],
            &cfg.inputs,
            &None,
        )
        .await;

        assert!(outcome.unreconciled.is_empty());
        assert!(
            outcome.forced_active.is_none(),
            "nothing was removed, so no Take should have been forced"
        );
        let mut running = fm.running_input_ids("f1").await.unwrap_or_default();
        running.sort();
        assert_eq!(running, vec!["a".to_string(), "b".to_string()]);
        let _ = fm.destroy_flow("f1").await;
    }
}

#[cfg(test)]
mod refused_add_tests {
    //! An edit that adds an input to a running flow the engine refuses to
    //! take on as a restart would (`InputMembershipError`,
    //! `RefusedAdd::CODES`) fails with the engine's code, and the input is
    //! left out of the flow it saves, as it is out of the flow that runs; the
    //! rest of the edit is applied and saved, as an input it removes is.
    //! Driven through `execute_command` against a live `FlowManager`.
    use super::*;
    use crate::stats::collector::StatsCollector;

    /// Flow `f1` over UDP inputs a (on air), b and c from `port`, its members
    /// a and b, its assembly a Switch slot with legs on a and c beside a PID
    /// slot fixed to a: c on its own clock cannot join, as a Take to it would
    /// put it in the program beside a.
    fn config(port: u16) -> AppConfig {
        let udp = |i: u16, id: &str| {
            serde_json::json!({
                "id": id, "name": id, "active": id == "a", "type": "udp",
                "bind_addr": format!("127.0.0.1:{}", port + i)
            })
        };
        let leg = |input: &str, pid: u16| serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid });
        AppConfig {
            inputs: serde_json::from_value(serde_json::json!([udp(0, "a"), udp(1, "b"), udp(2, "c")]))
                .expect("inputs fixture"),
            flows: vec![serde_json::from_value(serde_json::json!({
                "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "a", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                        { "source": { "type": "switch", "initial_input_id": "a",
                                      "legs": [leg("a", 256), leg("c", 256)] },
                          "out_pid": 512, "stream_type": 27 },
                        { "source": leg("a", 257), "out_pid": 513, "stream_type": 27 }
                    ]}]
                }
            }))
            .expect("flow fixture")],
            ..Default::default()
        }
    }

    fn fm() -> Arc<FlowManager> {
        let (event_sender, _events) = crate::manager::events::event_channel();
        Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender,
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ))
    }

    /// Run `checks` against `f1` started from `config`, and stop it whatever
    /// they find: a running input's thread would hold the test runtime's
    /// shutdown for ever.
    async fn with_flow<F>(config: AppConfig, checks: impl FnOnce(Arc<FlowManager>, Arc<RwLock<AppConfig>>) -> F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        crate::config::validation::validate_config(&config).expect("a valid config to start");
        let fm = fm();
        fm.create_flow(config.resolve_flow(&config.flows[0]).expect("resolve")).await.expect("starts");
        let cfg = Arc::new(RwLock::new(config));
        let outcome = tokio::spawn(checks(fm.clone(), cfg)).await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    async fn run(
        fm: &Arc<FlowManager>,
        cfg: &Arc<RwLock<AppConfig>>,
        dir: &std::path::Path,
        action_type: &str,
        action: serde_json::Value,
    ) -> Result<Option<serde_json::Value>, CommandError> {
        let tm = Arc::new(TunnelManager::new(fm.event_sender().clone()));
        execute_command(
            action_type,
            &action,
            fm,
            &tm,
            cfg,
            &dir.join("config.json"),
            &dir.join("secrets.json"),
            &WebrtcRegistry::default(),
        )
        .await
    }

    async fn members(fm: &FlowManager) -> Vec<String> {
        let mut members = fm.running_input_ids("f1").await.expect("running");
        members.sort();
        members
    }

    fn refused(result: Result<Option<serde_json::Value>, CommandError>) {
        let err = result.expect_err("refused");
        assert_eq!(err.code.as_deref(), Some("pid_bus_master_clock_mismatch"), "{}", err.message);
        assert!(err.message.starts_with("flow 'f1': input 'c' cannot join it — program 1"), "{}", err.message);
        assert!(
            err.message.ends_with("The rest of the change was applied and saved, leaving out input 'c' from flow 'f1'"),
            "{}",
            err.message
        );
    }

    /// `update_flow` swapping b for c: b goes, as the edit asks, and c, which
    /// the engine refuses, is left out of the flow saved, the command failing
    /// with the engine's code. It was saved as a member and the command
    /// acked: the flow ran without c, and its next start was refused whole.
    #[tokio::test]
    async fn update_flow_leaves_out_an_input_the_engine_refuses_and_fails_with_its_code() {
        with_flow(config(29951), |fm, cfg| async move {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut edited = cfg.read().await.flows[0].clone();
            edited.input_ids = vec!["a".into(), "c".into()];
            edited.name = "renamed".into();
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            refused(run(&fm, &cfg, dir.path(), "update_flow", body).await);
            assert_eq!(members(&fm).await, ["a"], "b removed, c not added");
            let saved = cfg.read().await.clone();
            assert_eq!(saved.flows[0].input_ids, ["a"], "saved as it runs");
            assert_eq!(saved.flows[0].name, "renamed", "the rest of the edit saved");
            crate::config::validation::validate_config(&saved).expect("the saved config loads");
            assert!(dir.path().join("config.json").exists(), "and written");

            // An input the engine takes is added and saved, and the command
            // acked, as before.
            edited.input_ids = vec!["a".into(), "b".into()];
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            run(&fm, &cfg, dir.path(), "update_flow", body).await.expect("b joins");
            assert_eq!(members(&fm).await, ["a", "b"]);
            assert_eq!(cfg.read().await.flows[0].input_ids, ["a", "b"]);
        })
        .await;
    }

    /// `update_config` the same: the push is applied and saved, c left out
    /// of f1, and fails with the engine's code.
    #[tokio::test]
    async fn update_config_leaves_out_an_input_the_engine_refuses_and_fails_with_its_code() {
        with_flow(config(29954), |fm, cfg| async move {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut pushed = cfg.read().await.clone();
            pushed.device_name = Some("renamed".into());
            pushed.flows[0].input_ids = vec!["a".into(), "c".into()];
            let body = serde_json::json!({ "config": pushed });
            refused(run(&fm, &cfg, dir.path(), "update_config", body).await);
            assert_eq!(members(&fm).await, ["a"], "b removed, c not added");
            let saved = cfg.read().await.clone();
            assert_eq!(saved.flows[0].input_ids, ["a"], "saved as it runs");
            assert_eq!(saved.device_name.as_deref(), Some("renamed"), "the rest of the push saved");
            assert_eq!(saved.inputs.len(), 3, "c is still defined");
            crate::config::validation::validate_config(&saved).expect("the saved config loads");
        })
        .await;
    }

    /// [`config`] as an MPTS with b read by a program of its own, so the
    /// engine will not remove b from the running flow while its plan reads
    /// it (`pid_bus_input_in_use`): an edit that drops b escalates to a
    /// restart.
    fn config_reading_b(port: u16) -> AppConfig {
        let mut config = config(port);
        let mut assembly = serde_json::to_value(config.flows[0].assembly.take()).expect("assembly");
        assembly["kind"] = serde_json::json!("mpts");
        assembly["programs"].as_array_mut().expect("programs").push(serde_json::json!({
            "program_number": 2, "pmt_pid": 4097,
            "pcr_source": { "input_id": "b", "pid": 256 },
            "streams": [{ "source": { "type": "pid", "input_id": "b", "source_pid": 256 },
                          "out_pid": 768, "stream_type": 27 }]
        }));
        config.flows[0].assembly = Some(serde_json::from_value(assembly).expect("assembly fixture"));
        config
    }

    /// The edit that swaps b for c, the engine keeping b (its plan reads it)
    /// and refusing c, restarts the flow to drop b: without c, or the
    /// restart's own clock check refuses the whole flow, which was already
    /// stopped, and it stays off air. The flow runs a alone after it, as it
    /// is saved, and the command fails with c's code.
    async fn swap_b_for_c_restarts_without_c(action_type: &str, port: u16) {
        with_flow(config_reading_b(port), {
            let action_type = action_type.to_string();
            |fm, cfg| async move {
                let dir = tempfile::tempdir().expect("tempdir");
                let mut pushed = cfg.read().await.clone();
                pushed.flows[0].input_ids = vec!["a".into(), "c".into()];
                let body = match action_type.as_str() {
                    "update_flow" => serde_json::json!({ "flow_id": "f1", "flow": pushed.flows[0] }),
                    _ => serde_json::json!({ "config": pushed }),
                };
                refused(run(&fm, &cfg, dir.path(), &action_type, body).await);
                assert_eq!(members(&fm).await, ["a"], "restarted without b, and without c");
                assert_eq!(cfg.read().await.flows[0].input_ids, ["a"], "saved as it runs");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn update_flow_restarts_a_flow_without_the_input_the_engine_refused() {
        swap_b_for_c_restarts_without_c("update_flow", 29957).await;
    }

    #[tokio::test]
    async fn update_config_restarts_a_flow_without_the_input_the_engine_refused() {
        swap_b_for_c_restarts_without_c("update_config", 29960).await;
    }

    /// `config(port)` with f1's assembly a Hitless slot on PID 256 of a, its
    /// primary, and c, its backup, beside a PID slot fixed to a.
    fn hitless_config(port: u16) -> AppConfig {
        let mut config = config(port);
        let leg = |input: &str| serde_json::json!({ "type": "pid", "input_id": input, "source_pid": 256 });
        config.flows[0].assembly = Some(
            serde_json::from_value(serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "a", "pid": 257 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                    { "source": { "type": "hitless", "primary": leg("a"), "backup": leg("c") },
                      "out_pid": 512, "stream_type": 27 },
                    { "source": { "type": "pid", "input_id": "a", "source_pid": 257 },
                      "out_pid": 513, "stream_type": 27 }
                ]}]
            }))
            .expect("assembly fixture"),
        );
        config
    }

    /// An input the running plan reads as a Hitless leg, a member of the
    /// saved flow that is not running (the rollback of a failed bind leaves
    /// one), comes back on the next edit of the flow's roster and the slot
    /// takes it, with no restart (edge#247). Here c, the backup of f1's
    /// Hitless slot, comes back on an edit that drops b: the command is acked,
    /// c runs in the flow it ran in, saved and written, and the slot's merger
    /// forwards c's datagrams while its primary, a, sends nothing. Up to
    /// 0.119.0 the engine refused c (`hitless_leg_change_requires_restart`),
    /// the edit was acked with a Warning, and the slot had no backup until
    /// the flow restarted.
    #[tokio::test]
    async fn a_saved_hitless_leg_not_running_joins_its_slot_on_an_edit() {
        let c_port = 29943 + 2;
        with_flow(hitless_config(29943), move |fm, cfg| async move {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime = fm.get_runtime("f1").expect("f1 runs");
            let (merged, merged_pid) = runtime.hitless_bus_key(512);
            let mut merged_rx = fm.node_es_bus().subscribe(&merged, merged_pid);
            cfg.write().await.flows[0].input_ids = vec!["a".into(), "b".into(), "c".into()];
            let mut edited = cfg.read().await.flows[0].clone();
            edited.input_ids = vec!["a".into(), "c".into()];
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            run(&fm, &cfg, dir.path(), "update_flow", body).await.expect("acked");
            assert_eq!(members(&fm).await, ["a", "c"], "b removed, c added in place");
            assert!(Arc::ptr_eq(&runtime, &fm.get_runtime("f1").expect("f1 runs")), "not restarted");
            assert_eq!(cfg.read().await.flows[0].input_ids, ["a", "c"], "saved");
            let written: serde_json::Value = serde_json::from_slice(
                &std::fs::read(dir.path().join("config.json")).expect("config.json written"),
            )
            .expect("config.json");
            assert_eq!(written["flows"][0]["input_ids"], serde_json::json!(["a", "c"]), "and written");

            // The slot has its backup: c's datagrams reach the merger's output
            // while a, its primary, sends nothing.
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
            let mut packet = [0xFFu8; 188];
            packet[..5].copy_from_slice(&[0x47, 0x41, 0x00, 0x10, 0xC5]);
            let mut forwarded = false;
            for _ in 0..60 {
                let _ = sock.send_to(&packet, ("127.0.0.1", c_port));
                let wait = std::time::Duration::from_millis(50);
                if let Ok(Ok(es)) = tokio::time::timeout(wait, merged_rx.recv()).await {
                    assert_eq!((es.source_pid, es.payload[4]), (256, 0xC5), "c's packet");
                    forwarded = true;
                    break;
                }
            }
            assert!(forwarded, "the slot forwards its backup, c");
        })
        .await;
    }

    /// An `add_input` of a Hitless leg's input that cannot bind, its port
    /// held by another socket, is taken back out (edge#247): the command
    /// fails with the bind's code and c is neither running nor saved. Once
    /// the port is free the same add starts c, and an edit that then drops b
    /// is applied in place. Rolled back through `remove_input`, which
    /// refuses an input the plan reads, c stayed a member with no task: the
    /// second add was refused `input_already_member`, and the edit could not
    /// remove c and restarted the flow.
    #[tokio::test]
    async fn a_hitless_leg_that_cannot_bind_on_add_input_is_rolled_back() {
        let port = 29980;
        with_flow(hitless_config(port), move |fm, cfg| async move {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime = fm.get_runtime("f1").expect("f1 runs");
            let c = cfg.read().await.inputs.iter().find(|i| i.id == "c").cloned().expect("c");
            let body = serde_json::json!({ "flow_id": "f1", "input": c });
            let held = std::net::UdpSocket::bind(("127.0.0.1", port + 2)).expect("hold c's port");
            let err = run(&fm, &cfg, dir.path(), "add_input", body.clone()).await.expect_err("c cannot bind");
            assert!(matches!(err.code.as_deref(), Some("bind_failed" | "port_conflict")), "{err:?}");
            assert_eq!(members(&fm).await, ["a", "b"], "c rolled back");
            assert_eq!(cfg.read().await.flows[0].input_ids, ["a", "b"], "and not saved");

            drop(held);
            run(&fm, &cfg, dir.path(), "add_input", body).await.expect("c joins once its port is free");
            assert_eq!(members(&fm).await, ["a", "b", "c"]);
            assert_eq!(cfg.read().await.flows[0].input_ids, ["a", "b", "c"]);

            let mut edited = cfg.read().await.flows[0].clone();
            edited.input_ids = vec!["a".into(), "c".into()];
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            run(&fm, &cfg, dir.path(), "update_flow", body).await.expect("acked");
            assert_eq!(members(&fm).await, ["a", "c"], "b removed in place");
            assert!(Arc::ptr_eq(&runtime, &fm.get_runtime("f1").expect("f1 runs")), "not restarted");
        })
        .await;
    }

    /// The same on an edit (edge#247): c, a saved member of f1 that is not
    /// running, comes back on an edit that drops b while another socket
    /// holds its port. The edit is acked and c, tried and rolled back each
    /// time, is left out of the running flow, as any input that cannot bind
    /// is; the next edit of the roster, the port free, starts it in place.
    /// Rolled back through `remove_input`, c stayed a member with no task,
    /// was reported dropped though the flow listed it as running, and was
    /// never tried again.
    #[tokio::test]
    async fn a_saved_hitless_leg_that_cannot_bind_on_an_edit_is_tried_on_the_next() {
        let port = 29984;
        with_flow(hitless_config(port), move |fm, cfg| async move {
            let dir = tempfile::tempdir().expect("tempdir");
            let runtime = fm.get_runtime("f1").expect("f1 runs");
            cfg.write().await.flows[0].input_ids = vec!["a".into(), "b".into(), "c".into()];
            let held = std::net::UdpSocket::bind(("127.0.0.1", port + 2)).expect("hold c's port");
            let mut edited = cfg.read().await.flows[0].clone();
            edited.input_ids = vec!["a".into(), "c".into()];
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            run(&fm, &cfg, dir.path(), "update_flow", body).await.expect("acked");
            assert_eq!(members(&fm).await, ["a"], "b removed, c rolled back");
            assert_eq!(cfg.read().await.flows[0].input_ids, ["a", "c"], "c kept in the saved flow");

            drop(held);
            let mut edited = cfg.read().await.flows[0].clone();
            edited.input_ids = vec!["a".into(), "c".into(), "b".into()];
            let body = serde_json::json!({ "flow_id": "f1", "flow": edited });
            run(&fm, &cfg, dir.path(), "update_flow", body).await.expect("acked");
            assert_eq!(members(&fm).await, ["a", "b", "c"], "c and b added in place");
            assert!(Arc::ptr_eq(&runtime, &fm.get_runtime("f1").expect("f1 runs")), "not restarted");
        })
        .await;
    }

    /// A retry of a deferred add that the engine refuses takes nothing out.
    /// Here c, the backup of f1's Hitless slot, is running already when an
    /// edit's retry of it is under way, as a concurrent `add_input` of c
    /// leaves it (WS commands run at once): the retry is refused
    /// `input_already_member` and c runs on. The retry used to roll back
    /// after every failed attempt, the engine's refusals included, and
    /// `roll_back_added_input` takes a leg's input out (edge#247), so it
    /// took out the input the other command had added and saved.
    #[tokio::test]
    async fn a_refused_retry_of_a_deferred_add_takes_nothing_out() {
        with_flow(hitless_config(29946), |fm, cfg| async move {
            let c = cfg.read().await.inputs.iter().find(|i| i.id == "c").cloned().expect("c");
            fm.add_input("f1", c.clone()).await.expect("c joins");
            let refused = retry_deferred_add(&fm, "f1", &c, &WebrtcRegistry::default()).await.expect_err("the retry is refused");
            assert!(
                matches!(refused, RetryFailure::Refused { code: Some("input_already_member"), .. }),
                "{refused:?}"
            );
            assert_eq!(members(&fm).await, ["a", "b", "c"], "c runs on");
        })
        .await;
    }
}

#[cfg(test)]
mod update_input_restart_tests {
    //! `update_input` on an input whose flow is running rebuilds that flow.
    //! Driven end to end through `execute_command` against a live
    //! `FlowManager`, so what is asserted is the ack the manager receives
    //! and what is actually running afterwards. The two used to disagree: a
    //! rebuild that failed was logged and acked as success, the edit
    //! persisted, and the flow stayed down.
    //!
    //! UDP on loopback, as in `config_diff_live_flow_tests`: a held port is a
    //! real EADDRINUSE at the input's own bind, which is the asynchronous
    //! failure a flow start does not return. The fixed ports sit below the
    //! kernel's ephemeral range (32768–60999 on Linux), so a parallel test's
    //! outbound socket can never be handed one and fake a bind failure.
    use super::*;
    use crate::config::models::ResourceLimitAction;
    use crate::stats::collector::StatsCollector;
    use std::sync::atomic::Ordering;

    struct Rig {
        fm: Arc<FlowManager>,
        tm: Arc<TunnelManager>,
        cfg: Arc<RwLock<AppConfig>>,
        resources: Arc<SystemResourceState>,
        events: tokio::sync::Mutex<mpsc::Receiver<Event>>,
        dir: tempfile::TempDir,
    }

    type Wanted = Box<dyn Fn(&Event) -> bool>;

    fn udp_input(id: &str, port: u16) -> InputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "type": "udp",
            "bind_addr": format!("127.0.0.1:{port}")
        }))
        .expect("input fixture")
    }

    fn bind_of(def: &InputDefinition) -> String {
        serde_json::to_value(def).expect("serialise input")["bind_addr"]
            .as_str()
            .expect("udp input has a bind_addr")
            .to_string()
    }

    /// The event a UDP input raises once it has bound `port`.
    fn listening(port: u16) -> Wanted {
        let wanted = format!("UDP input listening on 127.0.0.1:{port}");
        Box::new(move |event| event.message == wanted)
    }

    /// The `port_conflict` input `input_id` of `f1` raises when `port` is
    /// held — attributed to that input, not merely to the flow.
    fn port_conflict_of(input_id: &'static str, port: u16) -> Wanted {
        let addr = format!("127.0.0.1:{port}");
        Box::new(move |event| {
            event.flow_id.as_deref() == Some("f1")
                && event.input_id.as_deref() == Some(input_id)
                && event.details.as_ref().is_some_and(|d| {
                    d["error_code"] == "port_conflict" && d["addr"] == addr.as_str()
                })
        })
    }

    /// Flow `f1` running on input `a` bound to `port`.
    async fn running_flow(port: u16) -> Rig {
        running_flow_with(port, Vec::new()).await
    }

    /// Flow `f1` running on input `a` bound to `port`, plus `standbys`. Flow
    /// starts are gated on critical resources (`gate_flows`), so raising
    /// `resources_critical` makes every later `create_flow` fail.
    async fn running_flow_with(port: u16, standbys: Vec<InputDefinition>) -> Rig {
        let mut inputs = vec![udp_input("a", port)];
        inputs.extend(standbys);
        let (event_sender, events) = crate::manager::events::event_channel();
        let resources = Arc::new(SystemResourceState::new());
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            resources.clone(),
            Some(ResourceLimitAction::GateFlows),
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1",
            "input_ids": inputs.iter().map(|i| i.id.clone()).collect::<Vec<_>>(),
            "output_ids": [],
        }))
        .expect("flow fixture");
        let cfg = AppConfig {
            inputs,
            flows: vec![flow],
            ..Default::default()
        };
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        fm.create_flow(resolved).await.expect("create_flow");
        let rig = Rig {
            fm,
            tm: Arc::new(TunnelManager::new(event_sender)),
            cfg: Arc::new(RwLock::new(cfg)),
            resources,
            events: tokio::sync::Mutex::new(events),
            dir: tempfile::tempdir().expect("tempdir"),
        };
        // Consumed here, so a later one can only come from the command.
        assert!(rig.listening_on(port).await, "the flow's input never bound");
        rig
    }

    impl Rig {
        /// Whether every one of `wanted` turns up among the events within
        /// 2 s, in any order. Inputs bind on their own tasks, after the flow
        /// start has returned.
        async fn saw_all(&self, wanted: Vec<Wanted>) -> bool {
            let mut seen = vec![false; wanted.len()];
            let mut events = self.events.lock().await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(event) = events.recv().await {
                    for (seen, wanted) in seen.iter_mut().zip(&wanted) {
                        *seen |= wanted(&event);
                    }
                    if seen.iter().all(|seen| *seen) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        }

        /// Whether input `a` reports itself bound to `port` within 2 s.
        async fn listening_on(&self, port: u16) -> bool {
            self.saw_all(vec![listening(port)]).await
        }

        async fn update_input(&self, port: u16) -> Result<Option<serde_json::Value>, CommandError> {
            let action = serde_json::json!({ "input_id": "a", "input": udp_input("a", port) });
            execute_command(
                "update_input",
                &action,
                &self.fm,
                &self.tm,
                &self.cfg,
                &self.dir.path().join("config.json"),
                &self.dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        }

        async fn configured_bind(&self) -> String {
            bind_of(&self.cfg.read().await.inputs[0])
        }

        fn running_bind(&self) -> Option<String> {
            self.fm
                .get_runtime("f1")
                .map(|rt| bind_of(&rt.config.inputs[0]))
        }

        fn persisted(&self) -> Option<String> {
            std::fs::read_to_string(self.dir.path().join("config.json")).ok()
        }
    }

    /// The edit asks for a port something else holds. The flow cannot come up
    /// on it, so the previous definition goes back on air, stays the config,
    /// and the ack says so — never success.
    #[tokio::test]
    async fn an_edit_the_flow_cannot_start_on_is_rolled_back_and_refused() {
        let rig = running_flow(29861).await;
        let _held = std::net::UdpSocket::bind("127.0.0.1:29862").expect("hold the port");

        let err = rig
            .update_input(29862)
            .await
            .expect_err("a flow that failed to restart on the edit must not ack success");

        assert_eq!(
            err.code.as_deref(),
            Some("input_update_flow_restart_failed")
        );
        assert!(
            err.message.contains("127.0.0.1:29862"),
            "the refusal must carry the edited input's own failure: {}",
            err.message
        );
        assert_eq!(
            rig.configured_bind().await,
            "127.0.0.1:29861",
            "the refused edit must not stay in config"
        );
        assert_eq!(
            rig.running_bind().as_deref(),
            Some("127.0.0.1:29861"),
            "the flow must be running again on the previous definition"
        );
        assert!(
            rig.listening_on(29861).await,
            "the restored input must bind its port again, not merely be registered"
        );
        assert!(
            std::net::UdpSocket::bind("127.0.0.1:29861").is_err(),
            "the restored input must hold its port"
        );
        assert!(
            !rig.persisted().is_some_and(|c| c.contains("29862")),
            "config.json must not record an edit that was refused"
        );
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A fault another member already had recurs on every start: here
    /// standby `b`, whose port something else holds. It says nothing about
    /// the edited input, so the edit applies and the flow runs on it with `b`
    /// failing as it did before. Refusing would blame the edit for `b`'s
    /// fault and restart the on-air input twice to do it — and with `a`'s
    /// port held as well, neither input could be fixed by an edit at all.
    #[tokio::test]
    async fn another_members_bind_failure_does_not_refuse_the_edit() {
        let _held = std::net::UdpSocket::bind("127.0.0.1:29868").expect("hold the port");
        let rig = running_flow_with(29867, vec![udp_input("b", 29868)]).await;

        rig.update_input(29869)
            .await
            .expect("the edited input came up; b's failure is not the edit's");

        assert_eq!(rig.configured_bind().await, "127.0.0.1:29869");
        assert_eq!(rig.running_bind().as_deref(), Some("127.0.0.1:29869"));
        assert!(
            rig.persisted().is_some_and(|c| c.contains("29869")),
            "an applied edit is persisted"
        );
        assert!(
            rig.listening_on(29869).await,
            "input 'a' must be on air on its new port"
        );
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// Flow starts are gated (resources critical under `gate_flows`), so the
    /// flow could be started on neither definition. The edit is refused
    /// before anything is stopped: the flow keeps running, untouched. It used
    /// to be stopped first and left down, with the gate refusing the
    /// rollback too.
    #[tokio::test]
    async fn an_edit_is_refused_without_touching_the_flow_while_starts_are_gated() {
        let rig = running_flow(41870).await;
        let before = rig.fm.get_runtime("f1").expect("the flow is running");
        rig.resources.resources_critical.store(true, Ordering::Relaxed);

        let err = rig
            .update_input(41871)
            .await
            .expect_err("an edit that cannot be applied must not ack success");

        assert_eq!(err.code.as_deref(), Some("input_resource_critical"));
        let after = rig.fm.get_runtime("f1").expect("the flow must still be running");
        assert!(
            Arc::ptr_eq(&before, &after),
            "the flow must not have been stopped and restarted"
        );
        assert_eq!(rig.configured_bind().await, "127.0.0.1:41870");
        assert!(
            std::net::UdpSocket::bind("127.0.0.1:41870").is_err(),
            "input 'a' must still hold its port"
        );
        assert!(
            !rig.persisted().is_some_and(|c| c.contains("41871")),
            "config.json must not record an edit that was refused"
        );
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// Neither definition starts: the edit fails on its own bind, and system
    /// resources go critical while it does — after the gate check that keeps
    /// a gated edit from stopping the flow, before the rollback, which the
    /// gate then refuses. The flow is down and the ack must say that, with
    /// its own code, so it is not read as a harmless refusal.
    #[tokio::test]
    async fn a_flow_that_starts_on_neither_definition_is_reported_down() {
        let rig = running_flow(29863).await;
        let _held = std::net::UdpSocket::bind("127.0.0.1:29864").expect("hold the port");
        let gate_shuts_mid_edit = async {
            assert!(
                rig.saw_all(vec![port_conflict_of("a", 29864)]).await,
                "the edited input never reported its own bind failure"
            );
            rig.resources.resources_critical.store(true, Ordering::Relaxed);
        };

        let (result, ()) = tokio::join!(rig.update_input(29864), gate_shuts_mid_edit);
        let err = result.expect_err("a flow left down by an edit must not ack success");

        assert_eq!(err.code.as_deref(), Some("input_update_rollback_failed"));
        assert!(
            !rig.fm.is_running("f1"),
            "nothing could start, so nothing may claim to be running"
        );
        assert_eq!(
            rig.configured_bind().await,
            "127.0.0.1:29863",
            "the refused edit must not replace the definition the flow last ran on"
        );
    }

    /// The ordinary case: the flow restarts on the new definition, which is
    /// persisted, and the ack is a success.
    #[tokio::test]
    async fn an_edit_the_flow_starts_on_is_applied() {
        let rig = running_flow(29865).await;

        rig.update_input(29866).await.expect("the edit applies");

        assert_eq!(rig.configured_bind().await, "127.0.0.1:29866");
        assert_eq!(rig.running_bind().as_deref(), Some("127.0.0.1:29866"));
        assert!(
            rig.persisted().is_some_and(|c| c.contains("29866")),
            "an applied edit is persisted"
        );
        let _ = rig.fm.destroy_flow("f1").await;
    }
}

#[cfg(test)]
mod add_input_hitless_tests {
    //! `add_input` against a running flow, end to end through
    //! `execute_command`: an input that would leave a seq-aware Hitless leg
    //! without its sequence number is refused before the runtime sees it.
    //! Ports below the kernel's ephemeral range, as in
    //! `update_input_restart_tests`.
    use super::*;
    use crate::config::models::{
        AssembledProgram, AssembledStream, AssemblyKind, HitlessMode, ResourceLimitAction, SlotSource,
    };
    use crate::stats::collector::StatsCollector;

    fn input(value: serde_json::Value) -> InputDefinition {
        serde_json::from_value(value).expect("input fixture")
    }

    /// Flow "f"'s seq-aware slot reads `in-a` and `in-b`, which no flow owns
    /// yet; passthrough flow "p" is running on a UDP input. `add_input` of
    /// `in-b` to "p" puts it under "p"'s clock regeneration, which strips
    /// the sequence number: refused, nothing spawned, nothing persisted. It
    /// was spawned and persisted as sent. Passing its clock through, it is
    /// added.
    #[tokio::test]
    async fn add_input_refuses_a_leg_its_flow_would_unsequence() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            Some(ResourceLimitAction::GateFlows),
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let leg = |input_id: &str| {
            Box::new(SlotSource::Pid { input_id: input_id.into(), source_pid: 0x100 })
        };
        let mut f: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f", "name": "f", "input_ids": [], "output_ids": [], "enabled": false
        }))
        .expect("flow fixture");
        f.assembly = Some(FlowAssembly {
            kind: AssemblyKind::Spts,
            pcr_source: None,
            programs: vec![AssembledProgram {
                program_number: 1,
                service_name: None,
                pmt_pid: 0x1000,
                pcr_source: None,
                streams: vec![AssembledStream {
                    source: SlotSource::Hitless {
                        primary: leg("in-a"),
                        backup: leg("in-b"),
                        mode: HitlessMode::SeqAware,
                        stall_ms: None,
                        reorder_window: None,
                        path_differential_ms: None,
                    },
                    out_pid: 0x100,
                    stream_type: 0x1B,
                    label: None,
                }],
            }],
        });
        let p: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "p", "name": "p", "input_ids": ["a"], "output_ids": []
        }))
        .expect("flow fixture");
        let cfg = AppConfig {
            inputs: vec![
                input(serde_json::json!({
                    "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29881"
                })),
                input(serde_json::json!({
                    "id": "in-a", "name": "in-a", "type": "rtp", "bind_addr": "127.0.0.1:29883"
                })),
            ],
            flows: vec![p.clone(), f],
            ..Default::default()
        };
        fm.create_flow(cfg.resolve_flow(&p).expect("resolve")).await.expect("create_flow");
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(cfg));
        let dir = tempfile::tempdir().expect("tempdir");
        let add = async |extra: serde_json::Value| {
            let mut in_b = serde_json::json!({
                "id": "in-b", "name": "in-b", "type": "rtp", "bind_addr": "127.0.0.1:29882"
            });
            in_b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            execute_command(
                "add_input",
                &serde_json::json!({ "flow_id": "p", "input": in_b }),
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let p_inputs = async || {
            let cfg = cfg.read().await;
            cfg.flows.iter().find(|f| f.id == "p").expect("flow p").input_ids.clone()
        };

        let err = add(serde_json::json!({})).await.expect_err("an input that unsequences a leg");
        assert_eq!(err.code.as_deref(), Some("hitless_seq_aware_leg_unsequenced"), "{}", err.message);
        assert!(err.message.contains("`passthrough_clock: true`"), "{}", err.message);
        assert_eq!(fm.running_input_ids("p").await.unwrap(), ["a"], "nothing spawned");
        assert_eq!(p_inputs().await, ["a"], "nothing persisted");
        assert!(!cfg.read().await.inputs.iter().any(|i| i.id == "in-b"));

        add(serde_json::json!({ "passthrough_clock": true })).await.expect("a leg that keeps its clock");
        let mut running = fm.running_input_ids("p").await.unwrap();
        running.sort();
        assert_eq!(running, ["a", "in-b"]);
        assert_eq!(p_inputs().await, ["a", "in-b"]);
        let _ = fm.destroy_flow("p").await;
    }
}

#[cfg(test)]
mod bind_failure_wait_tests {
    //! A command's wait for the bind failure of what it spawned.
    use super::*;

    /// An output's port conflict, then the Critical an RTSP input with an
    /// `rtsps://` URL raises as it starts — in the same spawn window, both
    /// flow-scoped: the wait surfaces the port conflict. The RTSP Critical
    /// replaced it in the one slot the wait read, and the wait, finding no
    /// bind failure there, let the command ack success.
    #[tokio::test]
    async fn a_port_conflict_is_surfaced_past_an_rtsp_inputs_critical() {
        let (events, _rx) = crate::manager::events::event_channel();
        let started = std::time::Instant::now();
        events.send(crate::manager::events::Event {
            severity: crate::manager::events::EventSeverity::Critical,
            category: crate::manager::events::category::PORT_CONFLICT.to_string(),
            message: "Port conflict: UDP output 127.0.0.1:5004 is already in use".into(),
            details: Some(serde_json::json!({ "error_code": "port_conflict" })),
            flow_id: Some("f".into()),
            input_id: None,
            output_id: Some("o".into()),
        });
        let cfg: crate::config::models::RtspInputConfig =
            serde_json::from_value(serde_json::json!({ "rtsp_url": "rtsps://camera.local/s" })).expect("RTSP config");
        let (tx, _media) = tokio::sync::broadcast::channel(16);
        let stats = Arc::new(crate::stats::collector::FlowStatsAccumulator::new("f".into(), "flow".into(), "rtsp".into()));
        let input = crate::engine::input_rtsp::spawn_rtsp_input(
            cfg, tx, stats, tokio_util::sync::CancellationToken::new(), events.clone(), "f".into(), "cam".into(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)), None,
        );
        tokio::time::timeout(Duration::from_secs(2), input).await.expect("the input fails once and ends").unwrap();

        let err = wait_for_first_bind_failure(&events, "f", started).await.expect("the port conflict is surfaced");
        assert_eq!(err.code.as_deref(), Some("port_conflict"));
        assert!(err.message.contains("127.0.0.1:5004"), "{}", err.message);
        assert!(
            wait_for_input_bind_failure(&events, "f", "cam", started).await.is_none(),
            "the RTSP Critical is no bind failure of the input's"
        );
    }
}

#[cfg(test)]
mod reserved_input_id_tests {
    //! The WS commands that create an input refuse an id taking the Hitless
    //! mergers' bus-key prefix, as `POST /api/v1/inputs` does: `create_input`,
    //! and `add_input` of an input the node does not have.
    use super::*;
    use crate::stats::collector::StatsCollector;

    #[tokio::test]
    async fn create_input_and_add_input_refuse_a_reserved_id() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(AppConfig::default()));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action: &str, body: serde_json::Value| {
            execute_command(
                action,
                &body,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let input = serde_json::json!({
            "id": "hitless:cam1", "name": "cam1", "type": "udp", "bind_addr": "127.0.0.1:29890"
        });

        let err = run("create_input", serde_json::json!({ "input": input }))
            .await
            .expect_err("a reserved id");
        assert_eq!(err.code.as_deref(), Some("input_id_reserved"), "{}", err.message);
        let err = run("add_input", serde_json::json!({ "flow_id": "f", "input": input }))
            .await
            .expect_err("a reserved id");
        assert_eq!(err.code.as_deref(), Some("input_id_reserved"), "{}", err.message);
        assert!(cfg.read().await.inputs.is_empty(), "nothing persisted");

        // An input the node already has keeps its id: `add_input` goes on, to
        // fail here only for want of the flow.
        cfg.write().await.inputs.push(serde_json::from_value(input.clone()).expect("input"));
        let err = run("add_input", serde_json::json!({ "flow_id": "f", "input": input }))
            .await
            .expect_err("no flow f");
        assert_ne!(err.code.as_deref(), Some("input_id_reserved"), "{}", err.message);
    }

    /// The WS commands that name an input — `create_input`, `update_input`,
    /// `add_input` — refuse an RTSP input's `rtsps://`, an `rtsp_url`
    /// url::Url cannot read, and a `timeout_secs` outside 1-300, with
    /// `validation_error` and nothing saved; `update_config`, which takes a
    /// whole config — a manager may be replaying what it cached before the
    /// upgrade — keeps the URLs, sets the timeout to 300, saves and warns.
    /// It refused the push for any of them. A URL url::Url reads is
    /// created and edited whatever it reads of a userinfo.
    #[tokio::test]
    async fn input_edits_refuse_what_a_whole_config_keeps_of_an_rtsp_input() {
        let (event_sender, mut events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(AppConfig::default()));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action: &str, body: serde_json::Value| {
            execute_command(
                action,
                &body,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let rtsp = |id: &str, url: &str, timeout_secs: u64| {
            serde_json::json!({
                "id": id, "name": id, "type": "rtsp", "rtsp_url": url, "timeout_secs": timeout_secs
            })
        };
        let refused = [
            rtsp("cam", "rtsps://camera.local/s", 10),
            rtsp("cam", "rtsp://admin:pa#ss@camera.local/s", 10),
            rtsp("cam", "rtsp://camera.local/s", 0),
        ];
        for input in &refused {
            for (action, body) in [
                ("create_input", serde_json::json!({ "input": input })),
                ("update_input", serde_json::json!({ "input_id": "cam", "input": input })),
                ("add_input", serde_json::json!({ "flow_id": "f", "input": input })),
            ] {
                let err = run(action, body).await.expect_err(action);
                assert_eq!(err.code.as_deref(), Some("validation_error"), "{action}: {}", err.message);
                assert!(!err.message.contains("pa#ss"), "{}", err.message);
            }
        }
        assert!(cfg.read().await.inputs.is_empty(), "nothing saved");

        for url in ["rtsp://user:pw@camera.local/stream@1", "rtsp://admin:1234#5@camera.local/s"] {
            run("create_input", serde_json::json!({ "input": rtsp("amb", url, 10) })).await.expect(url);
            let renamed = serde_json::json!({ "id": "amb", "name": "renamed", "type": "rtsp", "rtsp_url": url });
            run("update_input", serde_json::json!({ "input_id": "amb", "input": renamed })).await.expect(url);
            assert_eq!(cfg.read().await.inputs.iter().find(|i| i.id == "amb").map(|i| i.name.as_str()), Some("renamed"));
            cfg.write().await.inputs.clear();
        }

        let mut push = serde_json::to_value(AppConfig::default()).expect("serialise");
        push["inputs"] = serde_json::json!([
            rtsp("tls", "rtsps://camera.local/s", 10),
            rtsp("bad", "rtsp://admin:pa#ss@camera.local/s", 10),
            rtsp("zero", "rtsp://camera.local/s", 0),
        ]);
        run("update_config", serde_json::json!({ "config": push })).await.expect("a whole config is kept");
        let kept = cfg.read().await.inputs.clone();
        let rtsp_of = |i: &InputDefinition| match &i.config {
            crate::config::models::InputConfig::Rtsp(r) => (r.rtsp_url.clone(), r.timeout_secs),
            _ => unreachable!(),
        };
        assert_eq!(
            kept.iter().map(rtsp_of).collect::<Vec<_>>(),
            [
                ("rtsps://camera.local/s".to_string(), 10),
                ("rtsp://admin:pa#ss@camera.local/s".to_string(), 10),
                ("rtsp://camera.local/s".to_string(), 300),
            ]
        );
        let codes: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| Some((e.input_id?, e.details?["error_code"].as_str()?.to_string())))
            .collect();
        for want in [("tls", "rtsps_unsupported"), ("bad", "rtsp_url_unparseable"), ("zero", "rtsp_timeout_repaired")] {
            assert!(codes.iter().any(|(i, c)| (i.as_str(), c.as_str()) == want), "{want:?} in {codes:?}");
        }
    }

    /// `add_input` refuses an input another enabled flow holds, before
    /// anything is spawned or saved, as a whole config refuses one input in
    /// two flows. It spawned it and saved it in both flows' `input_ids`, a
    /// config the next load refused. An input a disabled flow holds may be
    /// taken, as a whole config allows.
    #[tokio::test]
    async fn add_input_refuses_an_input_another_flow_holds() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let udp = |id: &str, port: u16| {
            serde_json::json!({
                "id": id, "name": id, "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            })
        };
        let config = AppConfig {
            inputs: serde_json::from_value(serde_json::json!([
                udp("a", 29895), udp("b", 29896), udp("c", 29897)
            ]))
            .expect("inputs fixture"),
            flows: serde_json::from_value(serde_json::json!([
                { "id": "f", "name": "f", "input_ids": ["a"], "output_ids": [] },
                { "id": "g", "name": "g", "input_ids": ["b"], "output_ids": [] },
                { "id": "h", "name": "h", "enabled": false, "input_ids": ["c"], "output_ids": [] }
            ]))
            .expect("flows fixture"),
            ..Default::default()
        };
        crate::config::validation::validate_config(&config).expect("a valid config to start");
        fm.create_flow(config.resolve_flow(&config.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action: &str, body: serde_json::Value| {
            execute_command(
                action,
                &body,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let checks = async {
            let err = run("add_input", serde_json::json!({ "flow_id": "f", "input": udp("b", 29896) }))
                .await
                .expect_err("g holds b");
            assert_eq!(err.code.as_deref(), Some("validation_error"), "{}", err.message);
            assert!(err.message.contains("already assigned to another flow ('g')"), "{}", err.message);
            let running = fm.get_runtime("f").expect("f runs");
            assert!(!running.live_inputs.read().await.iter().any(|i| i.id == "b"), "nothing spawned");
            assert_eq!(cfg.read().await.flows[0].input_ids, vec!["a".to_string()], "nothing saved");

            run("add_input", serde_json::json!({ "flow_id": "f", "input": udp("c", 29897) }))
                .await
                .unwrap_or_else(|e| panic!("h is disabled: {}", e.message));
            crate::config::validation::validate_config(&*cfg.read().await)
                .expect("the saved config loads");
        };
        checks.await;
        let _ = fm.destroy_flow("f").await;
    }

    /// `create_flow`, `update_flow` and `start_flow` refuse a flow that will
    /// run an input another flow runs, before anything starts or is saved, as
    /// `add_input` and a whole config do. They validated the flow alone and
    /// could save one input in two enabled flows, a config the next load
    /// refused. `create_flow` starts every flow it creates, so a disabled one
    /// is judged as running, and a flow it started holds its inputs though
    /// it is saved disabled: the rule used to exempt disabled flows on both
    /// sides, and a disabled `create_flow` started a second runtime of an
    /// input an enabled flow ran.
    #[tokio::test]
    async fn targeted_flow_routes_refuse_an_input_another_flow_holds() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let udp = |id: &str, port: u16| {
            serde_json::json!({
                "id": id, "name": id, "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            })
        };
        let flow = |id: &str, enabled: bool, inputs: &[&str]| {
            serde_json::json!({
                "id": id, "name": id, "enabled": enabled, "input_ids": inputs, "output_ids": []
            })
        };
        let config = AppConfig {
            inputs: serde_json::from_value(serde_json::json!([
                udp("a", 29898), udp("b", 29899)
            ]))
            .expect("inputs fixture"),
            flows: serde_json::from_value(serde_json::json!([
                flow("g", true, &["a"]),
                flow("h", false, &["b"]),
                flow("parked", false, &["a"])
            ]))
            .expect("flows fixture"),
            ..Default::default()
        };
        crate::config::validation::validate_config(&config).expect("a valid config to start");
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action: &str, body: serde_json::Value| {
            execute_command(
                action,
                &body,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let refused = |err: CommandError| {
            assert_eq!(err.code.as_deref(), Some("validation_error"), "{}", err.message);
            assert!(err.message.contains("already assigned to another flow ('g')"), "{}", err.message);
        };
        let saved = async || cfg.read().await.clone();
        let before = serde_json::to_value(saved().await.flows).expect("flows");

        let err = run("create_flow", serde_json::json!({ "flow": flow("f", true, &["a"]) }))
            .await
            .expect_err("g holds a");
        refused(err);
        assert!(fm.get_runtime("f").is_none(), "nothing started");
        let err = run(
            "update_flow",
            serde_json::json!({ "flow_id": "h", "flow": flow("h", true, &["a", "b"]) }),
        )
        .await
        .expect_err("g holds a");
        refused(err);
        let err = run("start_flow", serde_json::json!({ "flow_id": "parked" }))
            .await
            .expect_err("g holds a");
        refused(err);
        assert!(fm.get_runtime("parked").is_none(), "nothing started");
        assert_eq!(serde_json::to_value(saved().await.flows).expect("flows"), before, "nothing saved");

        // Disabled, it is started all the same: refused too.
        let err = run("create_flow", serde_json::json!({ "flow": flow("f", false, &["a"]) }))
            .await
            .expect_err("g holds a, and f would run");
        refused(err);
        assert!(fm.get_runtime("f").is_none(), "no second runtime of a");

        // A disabled flow naming an input only parked flows name is created,
        // and runs, and holds it from then on.
        run("create_flow", serde_json::json!({ "flow": flow("f", false, &["b"]) }))
            .await
            .unwrap_or_else(|e| panic!("a disabled flow: {}", e.message));
        assert!(fm.is_running("f"));
        let err = run("start_flow", serde_json::json!({ "flow_id": "h" }))
            .await
            .expect_err("f runs b");
        assert!(err.message.contains("already assigned to another flow ('f')"), "{}", err.message);
        assert!(fm.get_runtime("h").is_none(), "nothing started");
        crate::config::validation::validate_config(&*cfg.read().await).expect("the saved config loads");
        for id in ["f", "g", "h", "parked"] {
            let _ = fm.destroy_flow(id).await;
        }
    }

    /// `create_input` refuses an input a seq-aware Hitless slot already names
    /// as a leg when it would reach the bus without the sequence the slot
    /// merges on — a targeted `create_flow` accepts a leg not yet defined —
    /// and `add_input` of an input the node already has saves the definition
    /// it hot-adds, not the one it had, so the config names what runs.
    #[tokio::test]
    async fn create_input_judges_hitless_legs_and_add_input_saves_what_runs() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let udp = |id: &str, port: u16| {
            serde_json::json!({
                "id": id, "name": id, "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
            })
        };
        let pid = |input_id: &str| {
            serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": 256 })
        };
        let config = AppConfig {
            inputs: serde_json::from_value(serde_json::json!([udp("a", 29891), udp("b", 29892)]))
                .expect("inputs fixture"),
            flows: serde_json::from_value(serde_json::json!([
                { "id": "f", "name": "f", "input_ids": ["a"], "output_ids": [] },
                {
                    "id": "slots", "name": "slots", "input_ids": [], "output_ids": [],
                    "assembly": {
                        "kind": "spts",
                        "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                            "source": {
                                "type": "hitless", "mode": "seq_aware",
                                "primary": pid("leg-p"), "backup": pid("leg-b")
                            },
                            "out_pid": 256, "stream_type": 27
                        }] }]
                    }
                }
            ]))
            .expect("flows fixture"),
            ..Default::default()
        };
        fm.create_flow(config.resolve_flow(&config.flows[0]).expect("resolve"))
            .await
            .expect("create_flow");
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action: &str, body: serde_json::Value| {
            execute_command(
                action,
                &body,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let checks = async {
            let srt = serde_json::json!({
                "id": "leg-b", "name": "leg-b", "type": "srt", "mode": "listener",
                "local_addr": "127.0.0.1:29893"
            });
            let err = run("create_input", serde_json::json!({ "input": srt }))
                .await
                .expect_err("an SRT leg carries no sequence");
            assert_eq!(err.code.as_deref(), Some("hitless_seq_aware_leg_unsequenced"), "{}", err.message);
            assert!(!cfg.read().await.inputs.iter().any(|i| i.id == "leg-b"));

            run("add_input", serde_json::json!({ "flow_id": "f", "input": udp("b", 29894) }))
                .await
                .unwrap_or_else(|e| panic!("hot-add: {}", e.message));
            let running = fm.get_runtime("f").expect("f runs");
            let def = |inputs: &[InputDefinition]| {
                let b = inputs.iter().find(|i| i.id == "b").expect("b").clone();
                serde_json::to_value(b).expect("serialise")["bind_addr"].clone()
            };
            assert_eq!(def(&running.live_inputs.read().await), "127.0.0.1:29894", "what runs");
            assert_eq!(def(&cfg.read().await.inputs), "127.0.0.1:29894", "what is saved");
        };
        checks.await;
        let _ = fm.destroy_flow("f").await;
    }
}

#[cfg(test)]
mod update_config_hitless_repair_tests {
    //! A whole-config push carrying a Hitless slot an earlier release
    //! accepted is repaired, as at load, not refused whole.
    use super::*;
    use crate::stats::collector::StatsCollector;

    /// The manager replays the config it cached before the upgrade — here
    /// with a new device name — whose seq-aware slot has an SRT backup. The
    /// push is applied with the slot on primary preference, persisted so,
    /// and reported with a Warning `config` event. It was refused whole,
    /// rename and all.
    #[tokio::test]
    async fn update_config_repairs_an_unsequenced_seq_aware_slot() {
        let (event_sender, mut events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(AppConfig::default()));
        let dir = tempfile::tempdir().expect("tempdir");
        let pid = |input_id: &str| serde_json::json!({ "type": "pid", "input_id": input_id, "source_pid": 256 });
        let mut push = serde_json::to_value(AppConfig::default()).expect("serialise");
        let fields = serde_json::json!({
            "device_name": "renamed",
            "inputs": [
                { "id": "in-a", "name": "in-a", "type": "rtp", "bind_addr": "127.0.0.1:29891" },
                { "id": "in-b", "name": "in-b", "type": "srt", "mode": "listener",
                  "local_addr": "127.0.0.1:29892" }
            ],
            "flows": [{
                "id": "f", "name": "f", "enabled": false,
                "input_ids": ["in-a", "in-b"], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "in-a", "pid": 256 },
                    "programs": [{
                        "program_number": 1, "pmt_pid": 4096,
                        // The PCR from a slot of its own: a Hitless slot
                        // carries its merger's output, not its legs.
                        "streams": [{
                            "out_pid": 256, "stream_type": 27,
                            "source": { "type": "hitless", "mode": "seq_aware",
                                        "primary": pid("in-a"), "backup": pid("in-b"),
                                        "path_differential_ms": 50 }
                        }, {
                            "out_pid": 257, "stream_type": 15,
                            "source": { "type": "pid", "input_id": "in-a", "source_pid": 257 }
                        }]
                    }]
                }
            }]
        });
        push.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());

        execute_command(
            "update_config",
            &serde_json::json!({ "config": push }),
            &fm,
            &tm,
            &cfg,
            &dir.path().join("config.json"),
            &dir.path().join("secrets.json"),
            &WebrtcRegistry::default(),
        )
        .await
        .expect("a whole config is repaired, not refused");

        let applied = cfg.read().await.clone();
        assert_eq!(applied.device_name.as_deref(), Some("renamed"));
        match &applied.flows[0].assembly.as_ref().unwrap().programs[0].streams[0].source {
            crate::config::models::SlotSource::Hitless { mode, path_differential_ms, .. } => {
                assert_eq!(*mode, crate::config::models::HitlessMode::PrimaryPreference);
                assert_eq!(*path_differential_ms, None);
            }
            other => panic!("{other:?}"),
        }
        let saved = std::fs::read_to_string(dir.path().join("config.json")).expect("persisted");
        assert!(saved.contains("\"hitless\"") && !saved.contains("seq_aware"), "{saved}");
        let reported = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            e.category == "config"
                && e.details.as_ref().is_some_and(|d| {
                    d["error_code"] == "hitless_seq_aware_leg_unsequenced"
                        && d["repaired_to"] == "primary_preference"
                })
        });
        assert!(reported, "the repair is reported");
    }
}

#[cfg(test)]
mod update_config_start_order_tests {
    //! A whole-config push starts its flows in the order a boot does.
    use super::*;
    use crate::stats::collector::StatsCollector;

    /// A push adding flows `reader-0` to `reader-7`, each assembled from
    /// input `h` with its PCR there, listed ahead of flow `host`, which owns
    /// `h`, starts `host` first, as a boot does: an Essence slot on the input
    /// resolves against its catalogue at its flow's start, and a PCR source
    /// there is sampled from the input only if it runs then. The push started
    /// them in the order of a map's keys, `host` first one time in nine.
    #[tokio::test]
    async fn update_config_starts_a_flow_owning_an_input_another_reads_first() {
        let (event_sender, mut events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(AppConfig::default()));
        let dir = tempfile::tempdir().expect("tempdir");
        let mut push = serde_json::to_value(AppConfig::default()).expect("serialise");
        push["inputs"] = serde_json::json!([
            { "id": "h", "name": "h", "type": "udp", "bind_addr": "127.0.0.1:29972" }
        ]);
        let reader = |i: usize| {
            serde_json::json!({
                "id": format!("reader-{i}"), "name": "reader", "enabled": true,
                "input_ids": [], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "h", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                        "out_pid": 256, "stream_type": 27,
                        "source": { "type": "pid", "input_id": "h", "source_pid": 256 }
                    }]}]
                }
            })
        };
        let host = serde_json::json!({
            "id": "host", "name": "host", "enabled": true, "input_ids": ["h"], "output_ids": []
        });
        push["flows"] = (0..8).map(reader).chain([host]).collect();
        let checks = {
            let fm = fm.clone();
            async move {
                execute_command(
                    "update_config",
                    &serde_json::json!({ "config": push }),
                    &fm,
                    &tm,
                    &cfg,
                    &dir.path().join("config.json"),
                    &dir.path().join("secrets.json"),
                    &WebrtcRegistry::default(),
                )
                .await
                .expect("the push");
                let started: Vec<String> = std::iter::from_fn(|| events.try_recv().ok())
                    .filter_map(|e| {
                        Some(e.message.strip_prefix("Flow '")?.strip_suffix("' started")?.to_string())
                    })
                    .collect();
                let readers: Vec<String> = (0..8).map(|i| format!("reader-{i}")).collect();
                assert_eq!(started[0], "host", "{started:?}");
                assert_eq!(started[1..], readers, "the rest in their order");
            }
        };
        // Stopped whether they pass or not: a running input's thread would
        // hold the test runtime's shutdown for ever.
        let outcome = tokio::spawn(checks).await;
        fm.stop_all().await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    /// A push that turns flow `a` off and flow `b` on, both wired to UDP
    /// input `x` (validation holds an input to one *enabled* flow, so the
    /// two may share it), stops `a` before it starts `b`: `b`'s input binds
    /// the port `a` let go and stays registered as the node's publisher of
    /// `x`. Started first, `b` met `a` still bound there (`port_conflict`,
    /// and its input ended for good), and `a`'s stop then took `b`'s
    /// publisher of `x` out of the registry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_config_stops_a_flow_it_disables_before_it_starts_one_on_its_input() {
        let (event_sender, mut events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let cfg = Arc::new(RwLock::new(AppConfig::default()));
        let dir = tempfile::tempdir().expect("tempdir");
        let push_with = |a_on: bool| {
            let mut push = serde_json::to_value(AppConfig::default()).expect("serialise");
            push["inputs"] = serde_json::json!([
                { "id": "x", "name": "x", "type": "udp", "bind_addr": "127.0.0.1:29974" }
            ]);
            push["flows"] = serde_json::json!([
                { "id": "a", "name": "a", "enabled": a_on, "input_ids": ["x"], "output_ids": [] },
                { "id": "b", "name": "b", "enabled": !a_on, "input_ids": ["x"], "output_ids": [] }
            ]);
            serde_json::json!({ "config": push })
        };
        let checks = {
            let fm = fm.clone();
            async move {
                for a_on in [true, false] {
                    execute_command(
                        "update_config",
                        &push_with(a_on),
                        &fm,
                        &tm,
                        &cfg,
                        &dir.path().join("config.json"),
                        &dir.path().join("secrets.json"),
                        &WebrtcRegistry::default(),
                    )
                    .await
                    .expect("the push");
                    assert_eq!(fm.is_running("a"), a_on);
                    assert_eq!(fm.is_running("b"), !a_on);
                }
                assert!(
                    fm.psi_catalog_for_input("x").is_some(),
                    "b's input is still the node's publisher of x"
                );
                // `b`'s input reports its bind, or its port conflict.
                let mut bind_of_b = || {
                    let mut seen = Vec::new();
                    while let Ok(e) = events.try_recv() {
                        if e.flow_id.as_deref() == Some("b")
                            && (e.category == crate::manager::events::category::PORT_CONFLICT
                                || e.message.starts_with("UDP input listening"))
                        {
                            seen.push(e.category);
                        }
                    }
                    seen
                };
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut seen = Vec::new();
                while seen.is_empty() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    seen = bind_of_b();
                }
                assert_eq!(seen, [crate::manager::events::category::UDP], "b's input binds x");
            }
        };
        // Stopped whether they pass or not: a running input's thread would
        // hold the test runtime's shutdown for ever.
        let outcome = tokio::spawn(checks).await;
        fm.stop_all().await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }
}

#[cfg(test)]
mod update_config_input_move_tests {
    //! A whole-config push that moves an input from one running flow to
    //! another, both enabled before and after (edge#244), leaves the input
    //! running on the flow that gains it and registered as the node's
    //! publisher of it, whichever of the two the push lists first: the flow
    //! gaining it holds the addition (or its start) back until the flow
    //! holding it has let it go. The flow listed first used to take the
    //! input on while the other still ran it: a port-binding input then met
    //! its own port and ended, and the other flow's removal of it took the
    //! new owner's publisher out of the registry.
    use super::*;
    use crate::manager::events::Event;
    use crate::stats::collector::StatsCollector;

    /// A node of its own, and the events it raises.
    struct Node {
        fm: Arc<FlowManager>,
        tm: Arc<TunnelManager>,
        cfg: Arc<RwLock<AppConfig>>,
        dir: tempfile::TempDir,
        events: tokio::sync::mpsc::Receiver<Event>,
        /// Events read and not yet asked for, oldest first.
        unread: Vec<Event>,
        /// The node's resource state: `resources_critical` gates flow starts.
        resources: Arc<SystemResourceState>,
        /// The node's WHIP / WHEP channels.
        webrtc: WebrtcRegistry,
    }

    impl Node {
        /// Push a whole config of `inputs` and `flows`, as the manager does.
        async fn push(&self, inputs: &serde_json::Value, flows: serde_json::Value) {
            self.push_answer(inputs, flows).await.expect("the push");
        }

        /// [`Self::push`], answering as the command does.
        async fn push_answer(
            &self,
            inputs: &serde_json::Value,
            flows: serde_json::Value,
        ) -> Result<Option<serde_json::Value>, CommandError> {
            self.push_with_outputs(inputs, &serde_json::json!([]), flows).await
        }

        /// [`Self::push_answer`] of a config with `outputs` too.
        async fn push_with_outputs(
            &self,
            inputs: &serde_json::Value,
            outputs: &serde_json::Value,
            flows: serde_json::Value,
        ) -> Result<Option<serde_json::Value>, CommandError> {
            let mut config = serde_json::to_value(AppConfig::default()).expect("serialise");
            config["inputs"] = inputs.clone();
            config["outputs"] = outputs.clone();
            config["flows"] = flows;
            execute_command(
                "update_config",
                &serde_json::json!({ "config": config }),
                &self.fm,
                &self.tm,
                &self.cfg,
                &self.dir.path().join("config.json"),
                &self.dir.path().join("secrets.json"),
                &self.webrtc,
            )
            .await
        }

        /// The messages of the events raised so far that start with `text`.
        fn raised(&mut self, text: &str) -> Vec<String> {
            while let Ok(e) = self.events.try_recv() {
                self.unread.push(e);
            }
            self.unread
                .iter()
                .filter(|e| e.message.starts_with(text))
                .map(|e| e.message.clone())
                .collect()
        }

        /// Forget the events raised so far.
        fn forget_events(&mut self) {
            while self.events.try_recv().is_ok() {}
            self.unread.clear();
        }

        /// Where among the events raised so far, and not read since, the
        /// first with message `message` is.
        fn raised_at(&mut self, message: &str) -> Option<usize> {
            while let Ok(e) = self.events.try_recv() {
                self.unread.push(e);
            }
            self.unread.iter().position(|e| e.message == message)
        }

        /// Whether flow `flow` runs input `input`.
        async fn runs(&self, flow: &str, input: &str) -> bool {
            self.fm
                .running_input_ids(flow)
                .await
                .is_some_and(|ids| ids.iter().any(|id| id == input))
        }

        /// The category of the first event `flow`'s UDP input `input` on
        /// `port` raised about its bind, waited for 5 s at most: `udp` when it
        /// listens, `port_conflict` when it met its port bound. Events about
        /// other binds are kept for a later call, so binds made on tasks of
        /// their own can be asked about in any order. The listening event
        /// names the flow and the port, not the input, so one another input
        /// of the flow raised on that port is taken for it unless read first.
        async fn udp_bind(&mut self, flow: &str, input: &str, port: u16) -> Option<String> {
            let listening = format!("UDP input listening on 127.0.0.1:{port}");
            let about = |e: &Event| {
                e.flow_id.as_deref() == Some(flow)
                    && (e.message == listening
                        || (e.category == category::PORT_CONFLICT
                            && e.input_id.as_deref() == Some(input)))
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                while let Ok(e) = self.events.try_recv() {
                    self.unread.push(e);
                }
                if let Some(at) = self.unread.iter().position(about) {
                    return Some(self.unread.remove(at).category);
                }
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        /// Whether input `input` met a port bound (a Critical
        /// `port_conflict`) among the events raised and not read since:
        /// asked after [`Self::udp_bind`] has read its first bind event.
        fn met_a_port(&mut self, input: &str) -> bool {
            while let Ok(e) = self.events.try_recv() {
                self.unread.push(e);
            }
            self.unread.iter().any(|e| {
                e.category == category::PORT_CONFLICT && e.input_id.as_deref() == Some(input)
            })
        }

        /// The input flow `flow` has on air.
        fn on_air(&self, flow: &str) -> String {
            let runtime = self.fm.get_runtime(flow).expect("the flow runs");
            runtime.active_input_tx.borrow().clone()
        }

        /// Each input's `active` flag in the saved config.
        async fn flags(&self) -> Vec<(String, bool)> {
            let cfg = self.cfg.read().await;
            cfg.inputs
                .iter()
                .map(|i| (i.id.clone(), i.active))
                .collect()
        }
    }

    /// Run `checks` on a node of their own, then stop its flows whether they
    /// pass or not: a running input's thread would hold the test runtime's
    /// shutdown for ever.
    async fn on_a_node<F, Fut>(checks: F)
    where
        F: FnOnce(Node) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (event_sender, events) = crate::manager::events::event_channel();
        let resources = Arc::new(SystemResourceState::new());
        #[cfg(feature = "webrtc")]
        let webrtc: WebrtcRegistry = Some(Arc::new(
            crate::api::webrtc::registry::WebrtcSessionRegistry::new(),
        ));
        #[cfg(not(feature = "webrtc"))]
        let webrtc: WebrtcRegistry = ();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            resources.clone(),
            // Starts are gated once a test raises `resources_critical`.
            Some(crate::config::models::ResourceLimitAction::GateFlows),
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            webrtc.clone(),
        ));
        let node = Node {
            fm: fm.clone(),
            tm: Arc::new(TunnelManager::new(event_sender)),
            cfg: Arc::new(RwLock::new(AppConfig::default())),
            dir: tempfile::tempdir().expect("tempdir"),
            events,
            unread: Vec::new(),
            resources,
            webrtc,
        };
        let outcome = tokio::spawn(checks(node)).await;
        fm.stop_all().await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }

    fn udp(id: &str, port: u16, active: bool) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": id, "type": "udp", "active": active,
            "bind_addr": format!("127.0.0.1:{port}")
        })
    }

    fn flow(id: &str, input_ids: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": id, "enabled": true, "input_ids": input_ids, "output_ids": []
        })
    }

    /// Flow `a` gives its standby UDP input `x` up to flow `b`, which the
    /// second push lists first or second.
    async fn move_a_udp_input(port: u16, gaining_flow_first: bool) {
        on_a_node(move |mut node| async move {
            let inputs = serde_json::json!([
                udp("w", port, true),
                udp("x", port + 1, false),
                udp("v", port + 2, true)
            ]);
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["w", "x"]), flow("b", &["v"])]),
            )
            .await;
            let (a, b) = (flow("a", &["w"]), flow("b", &["v", "x"]));
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(&inputs, flows).await;
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(node.runs("b", "x").await, "b runs x");
            assert!(
                node.fm.psi_catalog_for_input("x").is_some(),
                "x has a publisher"
            );
            assert_eq!(
                node.udp_bind("b", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_moved_to_a_flow_listed_ahead_runs_there() {
        move_a_udp_input(29975, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_moved_to_a_flow_listed_after_runs_there() {
        move_a_udp_input(29773, false).await;
    }

    /// An SRT caller binds nothing, so it ran on the flow taking it on
    /// either way. What it lost was its entry in the publisher registry,
    /// which the flow giving it up took out after the other had made it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_srt_caller_moved_to_a_flow_listed_ahead_stays_registered() {
        on_a_node(|node| async move {
            let inputs = serde_json::json!([
                udp("w", 29776, true),
                {
                    "id": "x", "name": "x", "type": "srt", "active": false,
                    "mode": "caller", "remote_addr": "127.0.0.1:29778"
                },
                udp("v", 29777, true)
            ]);
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["w", "x"]), flow("b", &["v"])]),
            )
            .await;
            node.push(
                &inputs,
                serde_json::json!([flow("b", &["v", "x"]), flow("a", &["w"])]),
            )
            .await;
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(node.runs("b", "x").await, "b runs x");
            assert!(
                node.fm.psi_catalog_for_input("x").is_some(),
                "x has a publisher"
            );
            assert!(
                node.fm.subscribe_input("x").is_some(),
                "x is in the publisher registry"
            );
        })
        .await;
    }

    /// Two flows trading standby inputs: whichever is listed first takes on
    /// an input the other still runs, so no order of the flows serves. The
    /// one listed first holds its addition back until the other has let the
    /// input go, and neither is restarted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_flows_swapping_inputs_each_run_the_other_s() {
        on_a_node(|mut node| async move {
            let inputs = serde_json::json!([
                udp("w", 29779, true),
                udp("x", 29780, false),
                udp("v", 29781, true),
                udp("y", 29782, false)
            ]);
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["w", "x"]), flow("b", &["v", "y"])]),
            )
            .await;
            let (a, b) = (
                node.fm.get_runtime("a").expect("a runs"),
                node.fm.get_runtime("b").expect("b runs"),
            );
            node.push(
                &inputs,
                serde_json::json!([flow("b", &["v", "x"]), flow("a", &["w", "y"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&a, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert!(
                Arc::ptr_eq(&b, &node.fm.get_runtime("b").expect("b runs")),
                "b was not restarted"
            );
            for (owner, input, port) in [("b", "x", 29780), ("a", "y", 29782)] {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
                assert_eq!(
                    node.udp_bind(owner, input, port).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
        })
        .await;
    }

    /// Two flows trading the one input each has, on air: one of them is
    /// restarted, and the other switches to its new input in a Take. Each
    /// holds its addition of the other's input back, and its removal of its
    /// own input on air waits for that addition: a cycle, which is settled
    /// by rebuilding `b`, first in start order, from the pushed config. Its
    /// start waits while `a` holds `x`; `a` then takes `y` on, puts it on air
    /// in place of `x` and lets `x` go, and `b` starts with `x`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_flows_swapping_their_only_inputs_each_run_the_other_s() {
        on_a_node(|mut node| async move {
            let inputs = serde_json::json!([udp("x", 29988, true), udp("y", 29989, true)]);
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["x"]), flow("b", &["y"])]),
            )
            .await;
            let (a, b) = (
                node.fm.get_runtime("a").expect("a runs"),
                node.fm.get_runtime("b").expect("b runs"),
            );
            node.push(
                &inputs,
                serde_json::json!([flow("b", &["x"]), flow("a", &["y"])]),
            )
            .await;
            let a_after = node.fm.get_runtime("a").expect("a runs");
            let b_after = node.fm.get_runtime("b").expect("b runs");
            assert!(Arc::ptr_eq(&a, &a_after), "a was not restarted");
            assert!(!Arc::ptr_eq(&b, &b_after), "b was restarted");
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            for (owner, input, port) in [("b", "x", 29988), ("a", "y", 29989)] {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
                assert_eq!(
                    node.udp_bind(owner, input, port).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
        })
        .await;
    }

    /// As [`two_flows_swapping_their_only_inputs_each_run_the_other_s`],
    /// with the push flagging neither input: `b` is rebuilt with `x` on air,
    /// the member its take waited for, as `a` puts `y` on air in a Take, and
    /// the saved config says so. Before, `b` came back with nothing on air.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_flows_swapping_their_only_inputs_unflagged_each_put_the_other_s_on_air() {
        on_a_node(|node| async move {
            node.push(
                &serde_json::json!([udp("x", 29520, true), udp("y", 29521, true)]),
                serde_json::json!([flow("a", &["x"]), flow("b", &["y"])]),
            )
            .await;
            let b = node.fm.get_runtime("b").expect("b runs");
            node.push(
                &serde_json::json!([udp("x", 29520, false), udp("y", 29521, false)]),
                serde_json::json!([flow("b", &["x"]), flow("a", &["y"])]),
            )
            .await;
            assert!(
                !Arc::ptr_eq(&b, &node.fm.get_runtime("b").expect("b runs")),
                "b was rebuilt"
            );
            assert_eq!(node.on_air("b"), "x", "b has x on air");
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", true), ("y", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    /// Flow `b`, new or turned on by the push and listed ahead of flow `a`,
    /// starts with the standby input `x` that `a` gives up.
    async fn start_a_flow_on_a_moved_input(port: u16, b_was_disabled: bool) {
        on_a_node(move |mut node| async move {
            let inputs = serde_json::json!([
                udp("w", port, true),
                udp("x", port + 1, false),
                udp("v", port + 2, true)
            ]);
            let mut first = vec![flow("a", &["w", "x"])];
            if b_was_disabled {
                let mut b = flow("b", &["v", "x"]);
                b["enabled"] = serde_json::json!(false);
                first.push(b);
            }
            node.push(&inputs, serde_json::json!(first)).await;
            node.push(
                &inputs,
                serde_json::json!([flow("b", &["v", "x"]), flow("a", &["w"])]),
            )
            .await;
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(node.runs("b", "x").await, "b runs x");
            assert!(
                node.fm.psi_catalog_for_input("x").is_some(),
                "x has a publisher"
            );
            assert_eq!(
                node.udp_bind("b", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_flow_listed_ahead_starts_on_an_input_moved_to_it() {
        start_a_flow_on_a_moved_input(29990, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_turned_on_listed_ahead_starts_on_an_input_moved_to_it() {
        start_a_flow_on_a_moved_input(29993, true).await;
    }

    fn flags_of(flags: &[(&str, bool)]) -> Vec<(String, bool)> {
        flags
            .iter()
            .map(|(id, active)| (id.to_string(), *active))
            .collect()
    }

    /// Flow `a`'s on-air input `x` moves to flow `b`; `a` keeps its standby
    /// `w` and gains `y`, which the push flags active. `a` puts `y` on air in
    /// a Take, as the push asks, whichever flow is listed first. With `b`
    /// listed ahead, `b` holds its addition of `x` back until `a` has let it
    /// go.
    async fn move_the_input_on_air(port: u16, gaining_flow_first: bool) {
        on_a_node(move |node| async move {
            let inputs = |y_active| {
                serde_json::json!([
                    udp("x", port, true),
                    udp("w", port + 1, false),
                    udp("v", port + 2, true),
                    udp("y", port + 3, y_active)
                ])
            };
            node.push(
                &inputs(false),
                serde_json::json!([flow("a", &["x", "w"]), flow("b", &["v"])]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            assert_eq!(node.on_air("a"), "x");
            let (a, b) = (flow("a", &["w", "y"]), flow("b", &["v", "x"]));
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(&inputs(true), flows).await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(
                node.on_air("a"),
                "y",
                "a has on air the member the push flags"
            );
            assert!(node.runs("b", "x").await, "b runs x");
            assert!(
                node.fm.psi_catalog_for_input("x").is_some(),
                "x has a publisher"
            );
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", false), ("w", false), ("v", true), ("y", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_moved_ahead_hands_air_to_the_member_the_push_flags() {
        move_the_input_on_air(29700, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_moved_after_hands_air_to_the_member_the_push_flags() {
        move_the_input_on_air(29704, false).await;
    }

    /// Flow `a`'s only input `x`, on air, moves to flow `b`, and `a` gains `y`
    /// in its place: `a` puts `y` on air in a Take, with no restart,
    /// whichever flow is listed first. With `b` listed ahead, `b` holds its
    /// addition of `x` back until `a` has let it go.
    async fn replace_the_only_input_moved(port: u16, gaining_flow_first: bool) {
        on_a_node(move |mut node| async move {
            let inputs = |y_active| {
                serde_json::json!([
                    udp("x", port, true),
                    udp("v", port + 1, true),
                    udp("y", port + 2, y_active)
                ])
            };
            node.push(
                &inputs(false),
                serde_json::json!([flow("a", &["x"]), flow("b", &["v"])]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            let (a, b) = (flow("a", &["y"]), flow("b", &["v", "x"]));
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(&inputs(true), flows).await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            assert!(node.runs("b", "x").await, "b runs x");
            assert!(
                node.fm.psi_catalog_for_input("x").is_some(),
                "x has a publisher"
            );
            assert_eq!(
                node.udp_bind("b", "x", port).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_giving_its_only_input_up_ahead_takes_its_replacement_on_air() {
        replace_the_only_input_moved(29708, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_giving_its_only_input_up_after_takes_its_replacement_on_air() {
        replace_the_only_input_moved(29711, false).await;
    }

    /// Flow `a`'s on-air input `x` moves to flow `b`, listed ahead, and the
    /// push moves `a`'s standby `w` to another port: `w` is swapped in place
    /// before it is put on air in `x`'s place, as when `a` is listed first,
    /// with no restart, and `b` adds `x` once `a` has let it go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edited_member_takes_air_from_an_input_moved_ahead() {
        on_a_node(|mut node| async move {
            let inputs = |w_port: u16| {
                serde_json::json!([
                    udp("x", 29714, true),
                    udp("w", w_port, false),
                    udp("v", 29716, true)
                ])
            };
            node.push(
                &inputs(29715),
                serde_json::json!([flow("a", &["x", "w"]), flow("b", &["v"])]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &inputs(29717),
                serde_json::json!([flow("b", &["v", "x"]), flow("a", &["w"])]),
            )
            .await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(node.on_air("a"), "w", "a has w on air");
            assert_eq!(
                node.udp_bind("a", "w", 29717).await.as_deref(),
                Some(category::UDP),
                "a's w binds its new port"
            );
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// As [`move_the_input_on_air`], `b` listed ahead, with a change `a` is
    /// restarted for: `a` comes back from the pushed config with `y` on air,
    /// and the saved config says so, and `b` adds `x` once `a`'s restart has
    /// let it go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_restarted_after_giving_its_input_on_air_up_saves_what_is_on_air() {
        on_a_node(|node| async move {
            let inputs = |y_active| {
                serde_json::json!([
                    udp("x", 29718, true),
                    udp("w", 29719, false),
                    udp("v", 29720, true),
                    udp("y", 29721, y_active)
                ])
            };
            node.push(
                &inputs(false),
                serde_json::json!([flow("a", &["x", "w"]), flow("b", &["v"])]),
            )
            .await;
            let mut a = flow("a", &["w", "y"]);
            a["content_analysis"] = serde_json::json!({ "lite": true });
            node.push(
                &inputs(true),
                serde_json::json!([flow("b", &["v", "x"]), a]),
            )
            .await;
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", false), ("w", false), ("v", true), ("y", true)]),
                "the saved config says what is on air"
            );
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// Flow `a`'s only input `x`, on air, moves to flow `b`, listed first,
    /// and `a` takes on `y` in its place from flow `g`, which keeps its own
    /// `g0`: `a` puts `y` on air in a Take, with no restart, whether `g` is
    /// listed after `a` or ahead of it. Listed after, `g` still holds `y` at
    /// `a`'s turn, so `a` holds its addition of `y` back and its removal of
    /// `x` waits for it; once `g` lets `y` go, `a` adds it, puts it on air
    /// and lets `x` go, and `b` then adds `x`.
    async fn take_air_from_a_chained_move(port: u16, giver_of_y_last: bool) {
        on_a_node(move |mut node| async move {
            let inputs = |y_active| {
                serde_json::json!([
                    udp("x", port, true),
                    udp("v", port + 1, true),
                    udp("g0", port + 2, true),
                    udp("y", port + 3, y_active)
                ])
            };
            node.push(
                &inputs(false),
                serde_json::json!([
                    flow("a", &["x"]),
                    flow("b", &["v"]),
                    flow("g", &["g0", "y"])
                ]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            let (a, b, g) = (
                flow("a", &["y"]),
                flow("b", &["v", "x"]),
                flow("g", &["g0"]),
            );
            let flows = if giver_of_y_last {
                serde_json::json!([b, a, g])
            } else {
                serde_json::json!([b, g, a])
            };
            node.push(&inputs(true), flows).await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            assert!(!node.runs("g", "y").await, "g gave y up");
            for (owner, input, at) in [("b", "x", port), ("a", "y", port + 3)] {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", false), ("v", true), ("g0", true), ("y", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_taking_air_from_a_flow_listed_after_it_is_not_restarted() {
        take_air_from_a_chained_move(29722, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_taking_air_from_a_flow_listed_ahead_of_it_is_not_restarted() {
        take_air_from_a_chained_move(29726, false).await;
    }

    /// The inputs of [`a_flow_takes_air_on_the_port_another_flow_lets_go`]
    /// before the push, from `port`: flow `a` runs `x` (on air) and `w`, `b`
    /// runs `v`, and `c` runs `c0` (on air) and `q`, on `port + 4`.
    fn ports_in_use(port: u16) -> serde_json::Value {
        serde_json::json!([
            udp("x", port, true),
            udp("w", port + 1, false),
            udp("v", port + 2, true),
            udp("c0", port + 3, true),
            udp("q", port + 4, false)
        ])
    }

    /// Flow `a`'s on-air input `x` moves to flow `b`, listed first, and `a`
    /// takes on a new input `z`, flagged active, on the port of `q`, an input
    /// of flow `c` the push deletes. `c` lets `q` go at its turn, ahead of
    /// `a`'s, so `z` binds its port at its first try and `a` puts it on air
    /// in `x`'s place, as the push asks, with no restart; `b` adds `x` once
    /// `a` has let it go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_takes_air_on_the_port_another_flow_lets_go() {
        on_a_node(|mut node| async move {
            let port = 29730;
            node.push(
                &ports_in_use(port),
                serde_json::json!([
                    flow("a", &["x", "w"]),
                    flow("b", &["v"]),
                    flow("c", &["c0", "q"])
                ]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            let mut inputs = ports_in_use(port);
            inputs[4] = udp("z", port + 4, true);
            node.push(
                &inputs,
                serde_json::json!([
                    flow("b", &["v", "x"]),
                    flow("c", &["c0"]),
                    flow("a", &["w", "z"])
                ]),
            )
            .await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(
                node.udp_bind("a", "z", port + 4).await.as_deref(),
                Some(category::UDP),
                "a's z binds its port"
            );
            assert_eq!(
                node.on_air("a"),
                "z",
                "a has on air the member the push flags"
            );
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.flags().await,
                flags_of(&[
                    ("x", false),
                    ("w", false),
                    ("v", true),
                    ("c0", true),
                    ("z", true)
                ]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    /// As [`a_flow_takes_air_on_the_port_another_flow_lets_go`], but `a`
    /// keeps only `w`, moved to `q`'s port: `w` is swapped in place on its
    /// new port and put on air in `x`'s place, with no restart and no
    /// Warning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edited_member_takes_air_on_the_port_another_flow_lets_go() {
        on_a_node(|mut node| async move {
            let port = 29735;
            node.push(
                &ports_in_use(port),
                serde_json::json!([
                    flow("a", &["x", "w"]),
                    flow("b", &["v"]),
                    flow("c", &["c0", "q"])
                ]),
            )
            .await;
            let before = node.fm.get_runtime("a").expect("a runs");
            let mut inputs = ports_in_use(port);
            inputs[1] = udp("w", port + 4, false);
            inputs.as_array_mut().expect("inputs").truncate(4);
            node.push(
                &inputs,
                serde_json::json!([
                    flow("b", &["v", "x"]),
                    flow("c", &["c0"]),
                    flow("a", &["w"])
                ]),
            )
            .await;
            let after = node.fm.get_runtime("a").expect("a runs");
            assert!(Arc::ptr_eq(&before, &after), "a was not restarted");
            assert_eq!(
                node.udp_bind("a", "w", port + 4).await.as_deref(),
                Some(category::UDP),
                "a's w binds its new port"
            );
            assert_eq!(node.on_air("a"), "w", "a has w on air");
            assert_eq!(
                node.raised("Input 'w' could not restart"),
                Vec::<String>::new(),
                "no Warning that w was dropped"
            );
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// Flow `a` gives its standby `x` up to flow `b`, listed first, and
    /// replaces its standby `s` with `t` on the same port. An addition on the
    /// address of an input its own flow lets go is not held back: `a` adds
    /// `t` before it lets `s` go, so `t` meets the port bound and is rolled
    /// back, and is added again once `s` has gone, as on a push moving
    /// nothing, with no restart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_addition_on_its_own_flow_s_outgoing_port_is_retried_after_the_removal() {
        on_a_node(|mut node| async move {
            let port = 29755;
            let inputs = |last: &str| {
                serde_json::json!([
                    udp("w", port, true),
                    udp("x", port + 1, false),
                    udp(last, port + 2, false),
                    udp("v", port + 3, true)
                ])
            };
            node.push(
                &inputs("s"),
                serde_json::json!([flow("a", &["w", "x", "s"]), flow("b", &["v"])]),
            )
            .await;
            // Read now: the event names the flow and the port, not the input.
            assert_eq!(
                node.udp_bind("a", "s", port + 2).await.as_deref(),
                Some(category::UDP),
                "a's s binds the port"
            );
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &inputs("t"),
                serde_json::json!([flow("b", &["v", "x"]), flow("a", &["w", "t"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert_eq!(
                node.udp_bind("a", "t", port + 2).await.as_deref(),
                Some(category::PORT_CONFLICT),
                "t met s's port"
            );
            assert_eq!(
                node.udp_bind("a", "t", port + 2).await.as_deref(),
                Some(category::UDP),
                "once s is gone, t binds it"
            );
            assert!(node.runs("a", "t").await, "a runs t");
            assert!(!node.runs("a", "s").await, "a let s go");
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.udp_bind("b", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
        })
        .await;
    }

    /// Flow `f1`, assembled from a Switch slot with legs on `a` and `c` and
    /// a PID slot on `a`, gives its standby `b` up to `f2`, listed first, and
    /// takes on `c` from `f3`, listed after it, which the engine refuses
    /// (`c`, on its own clock, cannot play beside `a`): `f2` holds its
    /// addition of `b` back until `f1` lets it go, then runs it, and `f1`
    /// holds its addition of `c` back until `f3` lets it go, the engine then
    /// refusing it. The push applies and saves the rest, `c` left out of
    /// `f1`, and fails with the engine's code, as for an addition made at
    /// its flow's turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_addition_the_engine_refuses_is_left_out() {
        on_a_node(|mut node| async move {
            let port = 29820;
            let inputs = serde_json::json!([
                udp("a", port, true),
                udp("b", port + 1, false),
                udp("c", port + 2, false),
                udp("v", port + 3, true),
                udp("c0", port + 4, true)
            ]);
            let leg = |input: &str, pid: u16| {
                serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid })
            };
            let f1 = |input_ids: &[&str]| {
                let mut f1 = flow("f1", input_ids);
                f1["assembly"] = serde_json::json!({
                    "kind": "spts",
                    "pcr_source": { "input_id": "a", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                        { "source": { "type": "switch", "initial_input_id": "a",
                                      "legs": [leg("a", 256), leg("c", 256)] },
                          "out_pid": 512, "stream_type": 27 },
                        { "source": leg("a", 257), "out_pid": 513, "stream_type": 27 }
                    ]}]
                });
                f1
            };
            node.push(
                &inputs,
                serde_json::json!([
                    f1(&["a", "b"]),
                    flow("f2", &["v"]),
                    flow("f3", &["c0", "c"])
                ]),
            )
            .await;
            assert!(node.runs("f3", "c").await, "f3 runs c");
            let err = node
                .push_answer(
                    &inputs,
                    serde_json::json!([
                        flow("f2", &["v", "b"]),
                        f1(&["a", "c"]),
                        flow("f3", &["c0"])
                    ]),
                )
                .await
                .expect_err("c is refused");
            assert_eq!(
                err.code.as_deref(),
                Some("pid_bus_master_clock_mismatch"),
                "{}",
                err.message
            );
            assert!(
                err.message.ends_with(
                    "The rest of the change was applied and saved, leaving out input 'c' \
                     from flow 'f1'"
                ),
                "{}",
                err.message
            );
            assert_eq!(
                node.fm.running_input_ids("f1").await,
                Some(vec!["a".to_string()]),
                "f1 let b go and did not take c on"
            );
            assert!(node.runs("f2", "b").await, "f2 runs b");
            assert_eq!(
                node.udp_bind("f2", "b", port + 1).await.as_deref(),
                Some(category::UDP),
                "f2's b binds its port"
            );
            let saved = node.cfg.read().await.clone();
            let members = |id: &str| {
                saved
                    .flows
                    .iter()
                    .find(|f| f.id == id)
                    .map(|f| f.input_ids.clone())
            };
            assert_eq!(members("f1"), Some(vec!["a".to_string()]), "saved as it runs");
            assert_eq!(
                members("f2"),
                Some(vec!["v".to_string(), "b".to_string()])
            );
            assert_eq!(
                node.fm.running_input_ids("f3").await,
                Some(vec!["c0".to_string()]),
                "f3 let c go"
            );
            assert_eq!(members("f3"), Some(vec!["c0".to_string()]));
            assert_eq!(
                node.raised("Input 'c' could not"),
                Vec::<String>::new(),
                "the refusal is the command's answer, not a Warning"
            );
        })
        .await;
    }

    /// What a push still holds back once no flow can let go any more — it
    /// waits on a flow whose rebuild could not be resolved, which a
    /// validated config does not reach — is reported, not dropped:
    /// [`settle_held_back`] leaves an addition not made and makes a start
    /// anyway, each with a Warning `input_held_by_another_flow` naming the
    /// flow that still holds the input.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_waits_on_a_flow_that_never_lets_go_is_reported() {
        on_a_node(|mut node| async move {
            let port = 29825;
            let inputs = serde_json::json!([udp("x", port, true), udp("y", port + 1, true)]);
            node.push(
                &inputs,
                serde_json::json!([flow("g", &["x"]), flow("f", &["y"])]),
            )
            .await;
            node.forget_events();
            let config = node.cfg.read().await.clone();
            let x = config
                .inputs
                .iter()
                .find(|i| i.id == "x")
                .expect("x")
                .clone();
            let held_by_g = || crate::engine::manager::InputHolder {
                flow_id: "g".to_string(),
                input_id: "x".to_string(),
            };
            let h: FlowConfig = serde_json::from_value(flow("h", &["x"])).expect("h");
            let mut held = HeldBack::default();
            held.adds.push(HeldAdd {
                flow_id: "f".to_string(),
                def: x,
                swap: false,
                holder: held_by_g(),
                after_take: false,
            });
            held.starts.push(HeldStart {
                resolved: config.resolve_flow(&h).expect("h resolves"),
                kind: StartKind::New,
            });
            let (mut forced_actives, mut refused_adds) = (Vec::new(), Vec::new());
            settle_held_back(
                &node.fm,
                &WebrtcRegistry::default(),
                &config,
                &["g", "f"],
                &mut held,
                &mut forced_actives,
                &mut refused_adds,
            )
            .await;
            assert!(
                held.adds.is_empty() && held.starts.is_empty(),
                "nothing left held"
            );
            assert!(!node.runs("f", "x").await, "f's addition of x was not made");
            assert!(node.runs("g", "x").await, "g still runs x");
            assert!(node.fm.is_running("h"), "h was started anyway");
            assert_eq!(
                node.raised("Input 'x' is not running on flow 'f'"),
                [
                    "Input 'x' is not running on flow 'f', which the saved configuration lists \
                     it in: flow 'g' still holds its input 'x'"
                ],
            );
            assert_eq!(
                node.raised("Flow 'h' was started"),
                ["Flow 'h' was started with input 'x' while flow 'g' still holds its input 'x'"],
            );
            let reported: Vec<_> = node
                .unread
                .iter()
                .filter_map(|e| e.details.as_ref())
                .filter(|d| d["error_code"] == "input_held_by_another_flow")
                .map(|d| {
                    let field = |key: &str| d[key].as_str().unwrap_or_default().to_string();
                    [
                        field("flow_id"),
                        field("holder_flow_id"),
                        field("holder_input_id"),
                    ]
                })
                .collect();
            assert_eq!(
                reported,
                [["f", "g", "x"], ["h", "g", "x"]],
                "flow- and holder-scoped"
            );
            assert!(forced_actives.is_empty() && refused_adds.is_empty());
        })
        .await;
    }

    /// Three flows passing their only inputs round, each on air: `a` gives
    /// `x` to `b`, `b` gives `y` to `c`, `c` gives `z` to `a`. Each waits to
    /// take its input on air off air until it has its new one, a cycle,
    /// settled by rebuilding one of them from the pushed config; the other
    /// two then put their flagged member on air. Each runs its new input,
    /// bound at its first try, and the saved config says what is on air.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_flows_passing_their_inputs_round_each_run_the_next_s() {
        on_a_node(|mut node| async move {
            let port = 29745;
            let inputs = serde_json::json!([
                udp("x", port, true),
                udp("y", port + 1, true),
                udp("z", port + 2, true)
            ]);
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["x"]), flow("b", &["y"]), flow("c", &["z"])]),
            )
            .await;
            let before: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|id| node.fm.get_runtime(id).expect("runs"))
                .collect();
            node.push(
                &inputs,
                serde_json::json!([flow("a", &["z"]), flow("b", &["x"]), flow("c", &["y"])]),
            )
            .await;
            let restarted = ["a", "b", "c"]
                .iter()
                .zip(&before)
                .filter(|(id, before)| {
                    !Arc::ptr_eq(before, &node.fm.get_runtime(id).expect("runs"))
                })
                .count();
            assert_eq!(restarted, 1, "one flow restarted");
            for (owner, input, at) in [("a", "z", port + 2), ("b", "x", port), ("c", "y", port + 1)]
            {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert_eq!(node.on_air(owner), input, "{owner} has {input} on air");
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", true), ("y", true), ("z", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    /// Input-host flow `host1` gives its on-air input `h`, which flow
    /// `reader`'s assembly reads, up to `host2`, listed first, and puts its
    /// standby `k` on air: `host2` runs `h`, bound at its first try, and is
    /// the node's publisher of it, and `reader`, which held the demuxer of
    /// `h` on `host1`'s publisher, takes the one `host2`'s start brought up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_giving_up_an_input_an_assembly_reads_hands_the_reader_to_its_new_host() {
        on_a_node(|mut node| async move {
            let port = 29750;
            let inputs = |k_active| {
                serde_json::json!([
                    udp("h", port, true),
                    udp("k", port + 1, k_active),
                    udp("m", port + 2, true)
                ])
            };
            let reader = serde_json::json!({
                "id": "reader", "name": "reader", "enabled": true,
                "input_ids": [], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "h", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                        "out_pid": 256, "stream_type": 27,
                        "source": { "type": "pid", "input_id": "h", "source_pid": 256 }
                    }]}]
                }
            });
            node.push(
                &inputs(false),
                serde_json::json!([flow("host1", &["h", "k"]), flow("host2", &["m"]), reader]),
            )
            .await;
            let reader_runtime = node.fm.get_runtime("reader").expect("reader runs");
            let first = reader_runtime
                .foreign_demuxers
                .lock()
                .await
                .held
                .get("h")
                .map(|demuxer| demuxer.stopped.clone())
                .expect("reader holds a demuxer of h");
            let host1 = node.fm.get_runtime("host1").expect("host1 runs");
            node.push(
                &inputs(true),
                serde_json::json!([flow("host2", &["m", "h"]), flow("host1", &["k"]), reader]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&host1, &node.fm.get_runtime("host1").expect("host1 runs")),
                "host1 was not restarted"
            );
            assert_eq!(node.on_air("host1"), "k", "host1 has k on air");
            assert!(!node.runs("host1", "h").await, "host1 gave h up");
            assert!(node.runs("host2", "h").await, "host2 runs h");
            assert!(
                node.fm.psi_catalog_for_input("h").is_some(),
                "h has a publisher"
            );
            assert_eq!(
                node.udp_bind("host2", "h", port).await.as_deref(),
                Some(category::UDP),
                "host2's h binds its port"
            );
            assert!(
                first.is_cancelled(),
                "the demuxer on host1's publisher stopped"
            );
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let live = reader_runtime
                    .foreign_demuxers
                    .lock()
                    .await
                    .held
                    .get("h")
                    .is_some_and(|demuxer| !demuxer.stopped.is_cancelled());
                if live {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "reader holds a live demuxer of h"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    /// Flow `a` keeps `w` on air and gives its standby `x` up to flow `b`,
    /// taking on `y`, `b`'s input on air, as a standby; `b` puts `x` on air in
    /// `y`'s place, as the push flags it, and may keep a standby `v` of its
    /// own. `b` puts `x` on air in a Take, with no restart, whichever flow
    /// is listed first. With `b` listed first, `b` holds its addition of `x`
    /// back while `a` runs it, and its removal of `y` waits for it rather
    /// than put `v` on air; `a` then lets `x` go, `b` adds it, puts it on air
    /// and lets `y` go, and `a` adds `y`.
    async fn trade_a_standby_for_an_input_on_air(port: u16, b_standby: bool, a_first: bool) {
        on_a_node(move |mut node| async move {
            let inputs = |x_active: bool| {
                let mut inputs = vec![
                    udp("w", port, true),
                    udp("x", port + 1, x_active),
                    udp("y", port + 2, !x_active),
                ];
                if b_standby {
                    inputs.push(udp("v", port + 3, false));
                }
                serde_json::Value::Array(inputs)
            };
            let b = |on_air: &str| {
                if b_standby {
                    flow("b", &[on_air, "v"])
                } else {
                    flow("b", &[on_air])
                }
            };
            node.push(
                &inputs(false),
                serde_json::json!([flow("a", &["w", "x"]), b("y")]),
            )
            .await;
            assert_eq!(node.on_air("b"), "y");
            let (a_before, b_before) = (
                node.fm.get_runtime("a").expect("a runs"),
                node.fm.get_runtime("b").expect("b runs"),
            );
            let (a, b) = (flow("a", &["w", "y"]), b("x"));
            let flows = if a_first {
                serde_json::json!([a, b])
            } else {
                serde_json::json!([b, a])
            };
            node.push(&inputs(true), flows).await;
            assert!(
                Arc::ptr_eq(&a_before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert!(
                Arc::ptr_eq(&b_before, &node.fm.get_runtime("b").expect("b runs")),
                "b was not restarted"
            );
            assert_eq!(node.on_air("a"), "w", "a keeps w on air");
            assert_eq!(
                node.on_air("b"),
                "x",
                "b has on air the member the push flags"
            );
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(!node.runs("b", "y").await, "b gave y up");
            for (owner, input, at) in [("b", "x", port + 1), ("a", "y", port + 2)] {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            let mut flags = vec![("w", true), ("x", true), ("y", false)];
            if b_standby {
                flags.push(("v", false));
            }
            assert_eq!(
                node.flags().await,
                flags_of(&flags),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_trading_its_only_input_on_air_for_a_standby_listed_ahead_is_not_restarted() {
        trade_a_standby_for_an_input_on_air(29600, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_trading_its_input_on_air_for_a_standby_listed_ahead_puts_that_on_air() {
        trade_a_standby_for_an_input_on_air(29604, true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_trading_its_only_input_on_air_for_a_standby_listed_after_is_not_restarted() {
        trade_a_standby_for_an_input_on_air(29608, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_trading_its_input_on_air_for_a_standby_listed_after_puts_that_on_air() {
        trade_a_standby_for_an_input_on_air(29612, true, true).await;
    }

    /// Flow `hh` has its only input `h` on air, on `port + 3`; flow `rr` has
    /// `r` on air and the standbys `m` and `t`. The push deletes `h`, moves
    /// `t` to `hh`, flagged active, and re-points `rr`'s standby `m` onto
    /// `h`'s port. `t` is a UDP input on `port + 2`, or, with `t_srt`, an
    /// SRT caller, which binds nothing.
    ///
    /// `rr` takes `m`'s old definition out at its turn and holds the new one
    /// back while `hh` binds `h`'s port. Listed first, `hh` holds its
    /// addition of `t` back while `rr` runs it, and its removal of `h` waits
    /// for `t`. Whichever flow is listed first, once `rr` lets `t` go, `hh`
    /// adds it, puts it on air in a Take and lets `h` go, and `rr` then
    /// starts `m` on `h`'s port. Neither flow is restarted.
    async fn redefine_a_standby_onto_the_port_of_an_input_on_air(
        port: u16,
        t_srt: bool,
        hh_first: bool,
    ) {
        on_a_node(move |mut node| async move {
            let t = |active: bool| {
                if t_srt {
                    serde_json::json!({
                        "id": "t", "name": "t", "type": "srt", "active": active,
                        "mode": "caller", "remote_addr": format!("127.0.0.1:{}", port + 2)
                    })
                } else {
                    udp("t", port + 2, active)
                }
            };
            node.push(
                &serde_json::json!([
                    udp("r", port, true),
                    udp("m", port + 1, false),
                    t(false),
                    udp("h", port + 3, true)
                ]),
                serde_json::json!([flow("hh", &["h"]), flow("rr", &["r", "m", "t"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("hh", "h", port + 3).await.as_deref(),
                Some(category::UDP),
                "hh's h binds its port"
            );
            node.forget_events();
            let (hh_before, rr_before) = (
                node.fm.get_runtime("hh").expect("hh runs"),
                node.fm.get_runtime("rr").expect("rr runs"),
            );
            let (hh, rr) = (flow("hh", &["t"]), flow("rr", &["r", "m"]));
            let flows = if hh_first {
                serde_json::json!([hh, rr])
            } else {
                serde_json::json!([rr, hh])
            };
            node.push(
                &serde_json::json!([udp("r", port, true), udp("m", port + 3, false), t(true)]),
                flows,
            )
            .await;
            assert!(
                Arc::ptr_eq(&hh_before, &node.fm.get_runtime("hh").expect("hh runs")),
                "hh was not restarted"
            );
            assert!(
                Arc::ptr_eq(&rr_before, &node.fm.get_runtime("rr").expect("rr runs")),
                "rr was not restarted"
            );
            assert_eq!(
                node.on_air("hh"),
                "t",
                "hh has on air the member the push flags"
            );
            assert_eq!(node.on_air("rr"), "r", "rr keeps r on air");
            assert!(node.runs("hh", "t").await, "hh runs t");
            assert!(!node.runs("rr", "t").await, "rr gave t up");
            assert!(!node.runs("hh", "h").await, "hh let h go");
            assert!(
                node.fm.psi_catalog_for_input("t").is_some(),
                "t has a publisher"
            );
            if !t_srt {
                assert_eq!(
                    node.udp_bind("hh", "t", port + 2).await.as_deref(),
                    Some(category::UDP),
                    "hh's t binds its port"
                );
            }
            assert!(node.runs("rr", "m").await, "rr runs m");
            // A port conflict of a retried bind, if any, comes first.
            loop {
                match node.udp_bind("rr", "m", port + 3).await.as_deref() {
                    Some(category::UDP) => break,
                    Some(_) => continue,
                    None => panic!("rr's m never bound h's port"),
                }
            }
            assert_eq!(
                node.flags().await,
                flags_of(&[("r", true), ("m", false), ("t", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_re_pointed_onto_a_port_a_flow_listed_ahead_lets_go_restarts_nothing() {
        redefine_a_standby_onto_the_port_of_an_input_on_air(29640, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_re_pointed_onto_a_port_a_flow_listed_ahead_lets_go_for_an_srt_caller() {
        redefine_a_standby_onto_the_port_of_an_input_on_air(29644, true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_re_pointed_onto_a_port_a_flow_listed_after_lets_go_restarts_nothing() {
        redefine_a_standby_onto_the_port_of_an_input_on_air(29648, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_re_pointed_onto_a_port_a_flow_listed_after_lets_go_for_an_srt_caller() {
        redefine_a_standby_onto_the_port_of_an_input_on_air(29652, true, false).await;
    }

    /// Flow `a` keeps `w` on air, gives its standby `x` up to flow `b`,
    /// listed first, and re-points its standby `s` onto the port of `q`, a
    /// standby of flow `c`, listed after `a`, which the push deletes. `a`
    /// takes the old `s` out at its turn and holds the new one back while
    /// `c` binds `q`'s port; once `c` lets `q` go, `s` starts on its new
    /// port at its first try, with no Warning that it was dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_re_pointed_onto_a_port_a_flow_needing_nothing_lets_go_swaps_once_it_is_let_go() {
        on_a_node(|mut node| async move {
            let port = 29656;
            let inputs = |s_at: u16, q: bool| {
                let mut inputs = vec![
                    udp("w", port, true),
                    udp("x", port + 1, false),
                    udp("v", port + 2, true),
                    udp("c0", port + 3, true),
                    udp("s", s_at, false),
                ];
                if q {
                    inputs.push(udp("q", port + 4, false));
                }
                serde_json::Value::Array(inputs)
            };
            node.push(
                &inputs(port + 5, true),
                serde_json::json!([
                    flow("a", &["w", "x", "s"]),
                    flow("b", &["v"]),
                    flow("c", &["c0", "q"])
                ]),
            )
            .await;
            assert_eq!(
                node.udp_bind("c", "q", port + 4).await.as_deref(),
                Some(category::UDP),
                "c's q binds its port"
            );
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &inputs(port + 4, false),
                serde_json::json!([
                    flow("b", &["v", "x"]),
                    flow("a", &["w", "s"]),
                    flow("c", &["c0"])
                ]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert_eq!(
                node.udp_bind("a", "s", port + 4).await.as_deref(),
                Some(category::UDP),
                "a's s binds its new port at its first try"
            );
            assert_eq!(
                node.raised("Input 's' could not restart"),
                Vec::<String>::new(),
                "no Warning that s was dropped"
            );
            assert_eq!(node.on_air("a"), "w", "a keeps w on air");
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// Flow `a` keeps `w` on air, gives its standby `x` up to flow `b`,
    /// listed first, and takes on a standby `z` on the port of `q`, an input
    /// of flow `c`, listed ahead of `a`, which the push deletes. By `a`'s
    /// turn `c` has let `q` go, so `z` binds at its first try, and `b` adds
    /// `x` once `a` has let it go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_takes_on_a_port_a_flow_ahead_lets_go_at_its_first_try() {
        on_a_node(|mut node| async move {
            let port = 29632;
            let inputs = |last: serde_json::Value| {
                serde_json::json!([
                    udp("x", port, false),
                    udp("w", port + 1, true),
                    udp("v", port + 2, true),
                    udp("c0", port + 3, true),
                    last
                ])
            };
            node.push(
                &inputs(udp("q", port + 4, false)),
                serde_json::json!([
                    flow("a", &["x", "w"]),
                    flow("b", &["v"]),
                    flow("c", &["c0", "q"])
                ]),
            )
            .await;
            assert_eq!(
                node.udp_bind("c", "q", port + 4).await.as_deref(),
                Some(category::UDP),
                "c's q binds its port"
            );
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &inputs(udp("z", port + 4, false)),
                serde_json::json!([
                    flow("b", &["v", "x"]),
                    flow("c", &["c0"]),
                    flow("a", &["w", "z"])
                ]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert_eq!(
                node.udp_bind("a", "z", port + 4).await.as_deref(),
                Some(category::UDP),
                "a's z binds its port at its first try"
            );
            assert!(node.runs("a", "z").await, "a runs z");
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// The inputs flows `a`, `b` and `g` run before a push in the tests of a
    /// flow restarted as it gives an input up, from `port`: `a` runs `w` (on
    /// air) and `x`, `b` runs `v`, and `g` runs `g0` (on air) and `u`.
    fn restart_ahead_inputs(port: u16) -> serde_json::Value {
        serde_json::json!([
            udp("w", port, true),
            udp("x", port + 1, false),
            udp("v", port + 2, true),
            udp("g0", port + 3, true),
            udp("u", port + 4, false)
        ])
    }

    /// Push the flows of [`restart_ahead_inputs`] and read their binds,
    /// then forget the events raised.
    async fn run_restart_ahead_flows(node: &mut Node, port: u16) {
        node.push(
            &restart_ahead_inputs(port),
            serde_json::json!([
                flow("a", &["w", "x"]),
                flow("b", &["v"]),
                flow("g", &["g0", "u"])
            ]),
        )
        .await;
        for (owner, input, at) in [
            ("a", "w", port),
            ("a", "x", port + 1),
            ("b", "v", port + 2),
            ("g", "g0", port + 3),
            ("g", "u", port + 4),
        ] {
            assert_eq!(
                node.udp_bind(owner, input, at).await.as_deref(),
                Some(category::UDP),
                "{owner}'s {input} binds its port"
            );
        }
        node.forget_events();
    }

    /// Flow `a` gives its standby `x` up to flow `b`, listed first, and is
    /// restarted for a change of its own. `b` holds its addition of `x` back
    /// while `a` runs it; at its turn `a` is stopped and started again from
    /// the pushed config, without `x`, and `b` then adds `x`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_restarted_as_it_gives_an_input_up_starts_before_the_flow_ahead_takes_it() {
        on_a_node(|mut node| async move {
            let port = 29616;
            run_restart_ahead_flows(&mut node, port).await;
            let before = node.fm.get_runtime("a").expect("a runs");
            let mut a = flow("a", &["w"]);
            a["content_analysis"] = serde_json::json!({ "lite": true });
            node.push(
                &restart_ahead_inputs(port),
                serde_json::json!([flow("b", &["v", "x"]), a, flow("g", &["g0", "u"])]),
            )
            .await;
            let started = node.raised_at("Flow 'a' started").expect("a started");
            let added = node
                .raised_at("Input 'x' added to flow 'b'")
                .expect("b took x on");
            assert!(started < added, "a started before b took x on");
            assert!(
                !Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was restarted"
            );
            assert_eq!(node.on_air("a"), "w", "a has w on air");
            assert_eq!(
                node.udp_bind("a", "w", port).await.as_deref(),
                Some(category::UDP),
                "a's w binds its port"
            );
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.udp_bind("b", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
        })
        .await;
    }

    /// As [`a_flow_restarted_as_it_gives_an_input_up_starts_before_the_flow_ahead_takes_it`],
    /// but `a` also takes on `u` from flow `g`, listed ahead of `b`, which
    /// lets it go at its turn: `a` is started at its own turn, after `g` has
    /// let `u` go, and `u` binds at its first try.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_flow_starts_after_the_flow_ahead_lets_its_new_input_go() {
        on_a_node(|mut node| async move {
            let port = 29621;
            run_restart_ahead_flows(&mut node, port).await;
            let mut a = flow("a", &["w", "u"]);
            a["content_analysis"] = serde_json::json!({ "lite": true });
            node.push(
                &restart_ahead_inputs(port),
                serde_json::json!([flow("g", &["g0"]), flow("b", &["v", "x"]), a]),
            )
            .await;
            let removed = node
                .raised_at("Input 'u' removed from flow 'g'")
                .expect("g let u go");
            let started = node.raised_at("Flow 'a' started").expect("a started");
            assert!(removed < started, "a started after g let u go");
            assert_eq!(
                node.udp_bind("a", "u", port + 4).await.as_deref(),
                Some(category::UDP),
                "a's u binds its port"
            );
            assert!(node.runs("a", "w").await, "a runs w");
            assert!(node.runs("b", "x").await, "b runs x");
        })
        .await;
    }

    /// Assembled flow `r` reads its own input `i`, which the push moves to
    /// input-host flow `h`, listed first, its assembly then reading `i` on
    /// `h`, and `r` is restarted for a change of its own. `h` holds its
    /// addition of `i` back while `r` runs it; stopped at its turn, `r`
    /// holds its start back while `i` is still to be added to `h`, so it
    /// starts after `h` has taken `i` on, as a host starts ahead of a flow
    /// reading its input: its assembly reads the input at its start alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_reader_starts_after_its_host_takes_the_input_it_reads() {
        on_a_node(|mut node| async move {
            let port = 29627;
            let inputs = serde_json::json!([udp("m", port, true), udp("i", port + 1, true)]);
            let reader = |input_ids: &[&str]| {
                let mut reader = flow("r", input_ids);
                reader["assembly"] = serde_json::json!({
                    "kind": "spts",
                    "pcr_source": { "input_id": "i", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                        "out_pid": 256, "stream_type": 27,
                        "source": { "type": "pid", "input_id": "i", "source_pid": 256 }
                    }]}]
                });
                reader
            };
            node.push(&inputs, serde_json::json!([flow("h", &["m"]), reader(&["i"])]))
                .await;
            for (owner, input, at) in [("h", "m", port), ("r", "i", port + 1)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let mut r = reader(&[]);
            r["content_analysis"] = serde_json::json!({ "lite": true });
            node.push(&inputs, serde_json::json!([flow("h", &["m", "i"]), r]))
                .await;
            let added = node
                .raised_at("Input 'i' added to flow 'h'")
                .expect("h took i on");
            let started = node.raised_at("Flow 'r' started").expect("r started");
            assert!(added < started, "r started after h took i on");
            assert!(node.runs("h", "i").await, "h runs i");
            assert_eq!(
                node.udp_bind("h", "i", port + 1).await.as_deref(),
                Some(category::UDP),
                "h's i binds its port"
            );
            assert!(node.fm.get_runtime("r").is_some(), "r runs");
        })
        .await;
    }

    /// Three flows passing their standbys round, each keeping its input on
    /// air: `a` gives `x` to `b`, `b` gives `y` to `c` and `c` gives `z` to
    /// `a`, listed `c`, `a`, `b`. `c` holds its addition of `y` back while
    /// `b` binds it, and adds it once `b` has let it go: no flow is
    /// restarted, and each binds its new standby at its first try. Up to
    /// 0.119.0 `c` added `y` while `b` still bound its port and, its retry
    /// waiting only for `c`'s own removals, dropped it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_flows_passing_standbys_round_restart_nothing() {
        on_a_node(|mut node| async move {
            let port = 29783;
            let inputs = serde_json::json!([
                udp("w", port, true),
                udp("x", port + 1, false),
                udp("v", port + 2, true),
                udp("y", port + 3, false),
                udp("u", port + 4, true),
                udp("z", port + 5, false)
            ]);
            node.push(
                &inputs,
                serde_json::json!([
                    flow("a", &["w", "x"]),
                    flow("b", &["v", "y"]),
                    flow("c", &["u", "z"])
                ]),
            )
            .await;
            for (owner, input, at) in [("a", "x", port + 1), ("b", "y", port + 3), ("c", "z", port + 5)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let before: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|id| node.fm.get_runtime(id).expect("the flow runs"))
                .collect();
            node.push(
                &inputs,
                serde_json::json!([
                    flow("c", &["u", "y"]),
                    flow("a", &["w", "z"]),
                    flow("b", &["v", "x"])
                ]),
            )
            .await;
            for (id, runtime) in ["a", "b", "c"].iter().zip(&before) {
                assert!(
                    Arc::ptr_eq(runtime, &node.fm.get_runtime(id).expect("the flow runs")),
                    "{id} was not restarted"
                );
            }
            for (owner, input, at) in [("c", "y", port + 3), ("a", "z", port + 5), ("b", "x", port + 1)] {
                assert!(node.runs(owner, input).await, "{owner} runs {input}");
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port at its first try"
                );
                assert!(
                    node.fm.psi_catalog_for_input(input).is_some(),
                    "{input} has a publisher"
                );
            }
            let dropped: Vec<String> = node
                .raised("Input '")
                .into_iter()
                .filter(|m| m.contains("could not"))
                .collect();
            assert!(dropped.is_empty(), "no input was dropped: {dropped:?}");
            for (id, on_air) in [("a", "w"), ("b", "v"), ("c", "u")] {
                assert_eq!(node.on_air(id), on_air, "{id} keeps {on_air} on air");
            }
            assert_eq!(
                node.flags().await,
                flags_of(&[
                    ("w", true),
                    ("x", false),
                    ("v", true),
                    ("y", false),
                    ("u", true),
                    ("z", false)
                ]),
                "the saved flags are as they were"
            );
        })
        .await;
    }

    /// [`three_flows_passing_standbys_round_restart_nothing`] with SRT
    /// callers, which bind nothing, so a flow gaining one holds its addition
    /// back while another flow runs an input of the id: no flow ever runs an
    /// input another still runs, and each stays the node's publisher of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_flows_passing_srt_caller_standbys_round_keep_their_publishers() {
        on_a_node(|mut node| async move {
            let port = 29789;
            let caller = |id: &str, at: u16| {
                serde_json::json!({
                    "id": id, "name": id, "type": "srt", "active": false,
                    "mode": "caller", "remote_addr": format!("127.0.0.1:{at}")
                })
            };
            let inputs = serde_json::json!([
                udp("w", port, true),
                caller("x", 29770),
                udp("v", port + 1, true),
                caller("y", 29771),
                udp("u", port + 2, true),
                caller("z", 29772)
            ]);
            node.push(
                &inputs,
                serde_json::json!([
                    flow("a", &["w", "x"]),
                    flow("b", &["v", "y"]),
                    flow("c", &["u", "z"])
                ]),
            )
            .await;
            node.forget_events();
            node.push(
                &inputs,
                serde_json::json!([
                    flow("c", &["u", "y"]),
                    flow("a", &["w", "z"]),
                    flow("b", &["v", "x"])
                ]),
            )
            .await;
            for (gainer, giver, input) in [("c", "b", "y"), ("a", "c", "z"), ("b", "a", "x")] {
                assert!(!node.runs(giver, input).await, "{giver} gave {input} up");
                assert!(node.runs(gainer, input).await, "{gainer} runs {input}");
                assert!(
                    node.fm.subscribe_input(input).is_some(),
                    "{input} is in the publisher registry"
                );
                let removed = node
                    .raised_at(&format!("Input '{input}' removed from flow '{giver}'"))
                    .expect("the giver let the input go");
                let added = node
                    .raised_at(&format!("Input '{input}' added to flow '{gainer}'"))
                    .expect("the gainer took the input on");
                assert!(removed < added, "{giver} let {input} go before {gainer} took it on");
            }
        })
        .await;
    }

    /// Three flows each trading its input on air for a standby of its own
    /// and taking the next one's input on air in its place, flagged: `a`
    /// takes `z` from `c`, `b` takes `x` from `a` and `c` takes `y` from `b`,
    /// listed `c`, `a`, `b`. Each waits to take its input on air off air
    /// until it has its new one, a cycle, which is settled by rebuilding `c`,
    /// first in start order, from the pushed config: `a` and `b` switch in a
    /// Take, and no standby the push does not flag is put on air meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_flows_trading_on_air_with_standbys_rebuild_only_the_first_in_start_order() {
        on_a_node(|mut node| async move {
            let port = 29792;
            let inputs = serde_json::json!([
                udp("x", port, true),
                udp("p", port + 1, false),
                udp("y", port + 2, true),
                udp("q", port + 3, false),
                udp("z", port + 4, true),
                udp("r", port + 5, false)
            ]);
            node.push(
                &inputs,
                serde_json::json!([
                    flow("a", &["x", "p"]),
                    flow("b", &["y", "q"]),
                    flow("c", &["z", "r"])
                ]),
            )
            .await;
            for (owner, input, at) in [("a", "x", port), ("b", "y", port + 2), ("c", "z", port + 4)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let before: Vec<_> = ["a", "b", "c"]
                .iter()
                .map(|id| node.fm.get_runtime(id).expect("the flow runs"))
                .collect();
            node.push(
                &inputs,
                serde_json::json!([
                    flow("c", &["r", "y"]),
                    flow("a", &["p", "z"]),
                    flow("b", &["q", "x"])
                ]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before[0], &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert!(
                Arc::ptr_eq(&before[1], &node.fm.get_runtime("b").expect("b runs")),
                "b was not restarted"
            );
            assert!(
                !Arc::ptr_eq(&before[2], &node.fm.get_runtime("c").expect("c runs")),
                "c was rebuilt"
            );
            for (id, on_air, at) in [("a", "z", port + 4), ("b", "x", port), ("c", "y", port + 2)] {
                assert_eq!(node.on_air(id), on_air, "{id} has {on_air} on air");
                assert_eq!(
                    node.udp_bind(id, on_air, at).await.as_deref(),
                    Some(category::UDP),
                    "{id}'s {on_air} binds its port at its first try"
                );
            }
            assert_eq!(
                node.flags().await,
                flags_of(&[
                    ("x", true),
                    ("p", false),
                    ("y", true),
                    ("q", false),
                    ("z", true),
                    ("r", false)
                ]),
                "the saved config says what is on air"
            );
            let unflagged: Vec<String> = node
                .raised("Flow '")
                .into_iter()
                .filter(|m| {
                    m.contains("active input")
                        && ["'p'", "'q'", "'r'"].iter().any(|id| m.contains(&format!("to {id}")))
                })
                .collect();
            assert!(unflagged.is_empty(), "no unflagged standby went on air: {unflagged:?}");
        })
        .await;
    }

    /// A new assembled flow `r`, running no input of its own, reads `i`,
    /// which the push moves from flow `g` to input-host flow `h`, listed
    /// `h`, `r`, `g`. `h` holds its addition of `i` back while `g` runs it,
    /// and `r` holds its start back while `i` is still to be added to `h`:
    /// its assembly reads the input at its start alone. Once `g` lets `i`
    /// go, `h` takes it on and `r` starts, reading it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_reader_starts_after_its_host_takes_over_the_input_it_reads() {
        on_a_node(|mut node| async move {
            let port = 29798;
            let inputs = serde_json::json!([
                udp("m", port, true),
                udp("g0", port + 1, true),
                udp("i", port + 2, false)
            ]);
            node.push(&inputs, serde_json::json!([flow("g", &["g0", "i"]), flow("h", &["m"])]))
                .await;
            for (owner, input, at) in [("h", "m", port), ("g", "g0", port + 1), ("g", "i", port + 2)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let mut reader = flow("r", &[]);
            reader["assembly"] = serde_json::json!({
                "kind": "spts",
                "pcr_source": { "input_id": "i", "pid": 256 },
                "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [{
                    "out_pid": 256, "stream_type": 27,
                    "source": { "type": "pid", "input_id": "i", "source_pid": 256 }
                }]}]
            });
            node.push(
                &inputs,
                serde_json::json!([flow("h", &["m", "i"]), reader, flow("g", &["g0"])]),
            )
            .await;
            let added = node
                .raised_at("Input 'i' added to flow 'h'")
                .expect("h took i on");
            let started = node.raised_at("Flow 'r' started").expect("r started");
            assert!(added < started, "r started after h took i on");
            assert!(!node.runs("g", "i").await, "g gave i up");
            assert!(node.runs("h", "i").await, "h runs i");
            assert_eq!(
                node.udp_bind("h", "i", port + 2).await.as_deref(),
                Some(category::UDP),
                "h's i binds its port"
            );
            let reader_runtime = node.fm.get_runtime("r").expect("r runs");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let live = reader_runtime
                    .foreign_demuxers
                    .lock()
                    .await
                    .held
                    .get("i")
                    .is_some_and(|demuxer| !demuxer.stopped.is_cancelled());
                if live {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "r holds a live demuxer of i"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    /// Flow `b`'s Hitless slot has `p` as its primary and `x`, a standby of
    /// flow `a`, as its backup; the push moves `x` into `b`'s roster, listed
    /// ahead of `a`. A roster change of a Hitless leg restarts `b`, whose
    /// start waits while `a` runs `x`: once `a` lets `x` go, `b` starts, `x`
    /// binds its port at its first try and the slot forwards its datagrams.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_whose_hitless_slot_takes_on_a_moved_input_starts_once_it_is_let_go() {
        on_a_node(|mut node| async move {
            let port = 29801;
            let inputs = serde_json::json!([
                udp("w", port, true),
                udp("x", port + 1, false),
                udp("p", port + 2, true)
            ]);
            let b = |input_ids: &[&str]| {
                let leg = |input: &str| {
                    serde_json::json!({ "type": "pid", "input_id": input, "source_pid": 256 })
                };
                let mut b = flow("b", input_ids);
                b["assembly"] = serde_json::json!({
                    "kind": "spts",
                    "pcr_source": { "input_id": "p", "pid": 257 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                        { "source": { "type": "hitless", "primary": leg("p"), "backup": leg("x") },
                          "out_pid": 512, "stream_type": 27 },
                        { "source": { "type": "pid", "input_id": "p", "source_pid": 257 },
                          "out_pid": 513, "stream_type": 27 }
                    ]}]
                });
                b
            };
            node.push(&inputs, serde_json::json!([flow("a", &["w", "x"]), b(&["p"])]))
                .await;
            assert_eq!(
                node.udp_bind("a", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            node.forget_events();
            let before = node.fm.get_runtime("b").expect("b runs");
            node.push(&inputs, serde_json::json!([b(&["p", "x"]), flow("a", &["w"])]))
                .await;
            let runtime = node.fm.get_runtime("b").expect("b runs");
            assert!(!Arc::ptr_eq(&before, &runtime), "b was restarted");
            let removed = node
                .raised_at("Input 'x' removed from flow 'a'")
                .expect("a let x go");
            let started = node.raised_at("Flow 'b' started").expect("b started");
            assert!(removed < started, "b started after a let x go");
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.udp_bind("b", "x", port + 1).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port at its first try"
            );

            // The slot has its backup: x's datagrams reach the merger's
            // output while p, its primary, sends nothing.
            let (merged, merged_pid) = runtime.hitless_bus_key(512);
            let mut merged_rx = node.fm.node_es_bus().subscribe(&merged, merged_pid);
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("a sender");
            let mut packet = [0xFFu8; 188];
            packet[..5].copy_from_slice(&[0x47, 0x41, 0x00, 0x10, 0xC5]);
            let mut forwarded = false;
            for _ in 0..60 {
                let _ = sock.send_to(&packet, ("127.0.0.1", port + 1));
                let wait = Duration::from_millis(50);
                if let Ok(Ok(es)) = tokio::time::timeout(wait, merged_rx.recv()).await {
                    assert_eq!((es.source_pid, es.payload[4]), (256, 0xC5), "x's packet");
                    forwarded = true;
                    break;
                }
            }
            assert!(forwarded, "the slot forwards its backup, x");
        })
        .await;
    }

    /// Flow `a` deletes its input on air `x`, takes on `y` from flow `g`,
    /// listed after `a`, flagged, and a new standby `z` on `x`'s port. `a`'s
    /// removal of `x` waits while it holds its addition of `y` back, so `z`,
    /// which binds only once `x` is off air, waits for that take without a
    /// try: once `g` lets `y` go, `a` adds it, puts it on air and lets `x`
    /// go, and then adds `z`, which binds at its first try, with no restart
    /// and no Warning. Up to 0.119.0, and before `z` was deferred without a
    /// try, `z` was added at `a`'s turn and met `x`'s port bound, a Critical
    /// `port_conflict`, before it was added again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_addition_on_the_port_of_the_input_going_off_air_waits_for_the_take() {
        on_a_node(|mut node| async move {
            let port = 29804;
            node.push(
                &serde_json::json!([
                    udp("x", port, true),
                    udp("w", port + 1, false),
                    udp("g0", port + 2, true),
                    udp("y", port + 3, false)
                ]),
                serde_json::json!([flow("a", &["x", "w"]), flow("g", &["g0", "y"])]),
            )
            .await;
            for (owner, input, at) in [("a", "x", port), ("g", "y", port + 3)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &serde_json::json!([
                    udp("w", port + 1, false),
                    udp("g0", port + 2, true),
                    udp("y", port + 3, true),
                    udp("z", port, false)
                ]),
                serde_json::json!([flow("a", &["w", "y", "z"]), flow("g", &["g0"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert_eq!(node.on_air("a"), "y", "a has y on air");
            assert!(!node.runs("g", "y").await, "g gave y up");
            assert!(!node.runs("a", "x").await, "a let x go");
            assert!(node.runs("a", "z").await, "a runs z");
            assert_eq!(
                node.udp_bind("a", "y", port + 3).await.as_deref(),
                Some(category::UDP),
                "a's y binds its port at its first try"
            );
            assert_eq!(
                node.udp_bind("a", "z", port).await.as_deref(),
                Some(category::UDP),
                "once x is gone, z binds it at its first try"
            );
            assert!(!node.met_a_port("z"), "z never met x's port");
            assert!(
                node.raised("Input 'z' could not").is_empty(),
                "z was not dropped"
            );
        })
        .await;
    }

    /// The flow lifecycle events (flows started and stopped, inputs and
    /// outputs added and removed) of the events raised so far, in order.
    fn lifecycle(node: &mut Node) -> Vec<String> {
        node.raised("")
            .into_iter()
            .filter(|m| {
                m.contains(" added to flow '")
                    || m.contains(" removed from flow '")
                    || (m.starts_with("Flow '") && (m.ends_with("' started") || m.ends_with("' stopped")))
            })
            .collect()
    }

    /// A push that moves no input, and no address an input binds, from one
    /// running flow to another, and puts no input on the address of an input
    /// on air it takes away, holds nothing back: flow `a` hands the port of
    /// its standby `s`, deleted, to a new standby `t` and has its output
    /// re-pointed, and flow `b`'s standby `k` is re-pointed to a free port.
    /// What the engine is asked to do, in what order, is what 0.119.0 asked
    /// of it for the same push. A push moving nothing between flows that
    /// takes a flow's input on air away and adds an input on its address is
    /// not so: that addition is deferred without a try, and where it is the
    /// member to go on air the flow waits on itself and is rebuilt
    /// ([`replace_the_input_on_air_on_its_port`]).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_moving_nothing_takes_no_hold() {
        on_a_node(|mut node| async move {
            let port = 29808;
            let output = |at: u16| {
                serde_json::json!([{
                    "id": "o1", "name": "o1", "type": "udp",
                    "dest_addr": format!("127.0.0.1:{at}")
                }])
            };
            let mut a = flow("a", &["w", "s"]);
            a["output_ids"] = serde_json::json!(["o1"]);
            node.push_with_outputs(
                &serde_json::json!([
                    udp("w", port, true),
                    udp("s", port + 1, false),
                    udp("v", port + 2, true),
                    udp("k", port + 3, false)
                ]),
                &output(port + 6),
                serde_json::json!([a, flow("b", &["v", "k"])]),
            )
            .await
            .expect("the first push");
            for (owner, input, at) in [("a", "s", port + 1), ("b", "k", port + 3)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let mut a = flow("a", &["w", "t"]);
            a["output_ids"] = serde_json::json!(["o1"]);
            node.push_with_outputs(
                &serde_json::json!([
                    udp("w", port, true),
                    udp("t", port + 1, false),
                    udp("v", port + 2, true),
                    udp("k", port + 4, false)
                ]),
                &output(port + 7),
                serde_json::json!([a, flow("b", &["v", "k"])]),
            )
            .await
            .expect("the push");
            assert_eq!(
                node.udp_bind("a", "t", port + 1).await.as_deref(),
                Some(category::PORT_CONFLICT),
                "t met s's port"
            );
            assert_eq!(
                node.udp_bind("a", "t", port + 1).await.as_deref(),
                Some(category::UDP),
                "once s is gone, t binds it"
            );
            assert_eq!(
                node.udp_bind("b", "k", port + 4).await.as_deref(),
                Some(category::UDP),
                "b's k binds its new port"
            );
            let held = node.unread.iter().any(|e| {
                e.details
                    .as_ref()
                    .and_then(|d| d.get("error_code"))
                    .and_then(|code| code.as_str())
                    == Some("input_held_by_another_flow")
            });
            assert!(!held, "nothing was held by another flow");
            assert_eq!(lifecycle(&mut node), EXPECTED_LIFECYCLE, "as 0.119.0 did");
        })
        .await;
    }

    /// What [`a_push_moving_nothing_takes_no_hold`]'s push asks of the
    /// engine, as 0.119.0 (edge main a22fb25) asked it: `t` is added, meets
    /// `s`'s port and is rolled back, `s` goes, `t` is added again, the
    /// output is replaced, and `k` is swapped in place.
    const EXPECTED_LIFECYCLE: &[&str] = &[
        "Input 't' added to flow 'a'",
        "Input 't' removed from flow 'a'",
        "Input 's' removed from flow 'a'",
        "Input 't' added to flow 'a'",
        "Output 'o1' removed from flow 'a'",
        "Output 'o1' added to flow 'a'",
        "Input 'k' removed from flow 'b'",
        "Input 'k' added to flow 'b'",
    ];

    /// What moving `x` from flow `a` to flow `b`, with nothing restarted,
    /// asks of the engine.
    const X_MOVED_FROM_A_TO_B: &[&str] =
        &["Input 'x' removed from flow 'a'", "Input 'x' added to flow 'b'"];

    /// Flow `a` gives its standby `x` up to flow `b`, and the push moves `x`
    /// to another port as it does: `b` adds `x` on its new port as it adds
    /// any input it gains, with no restart, whichever flow is listed first.
    /// With `b` listed ahead, `b` holds its addition back until `a` has let
    /// `x` go. Up to 0.119.0 `b` took `x` for a member whose definition it
    /// had to swap, could not take out of its runtime an input it did not
    /// run, and was restarted for it.
    async fn move_a_standby_redefined(port: u16, gaining_flow_first: bool) {
        on_a_node(move |mut node| async move {
            let inputs = |x_at: u16| {
                serde_json::json!([
                    udp("w", port, true),
                    udp("x", x_at, false),
                    udp("v", port + 2, true)
                ])
            };
            node.push(
                &inputs(port + 1),
                serde_json::json!([flow("a", &["w", "x"]), flow("b", &["v"])]),
            )
            .await;
            node.forget_events();
            let (a_before, b_before) = (
                node.fm.get_runtime("a").expect("a runs"),
                node.fm.get_runtime("b").expect("b runs"),
            );
            let (a, b) = (flow("a", &["w"]), flow("b", &["v", "x"]));
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(&inputs(port + 3), flows).await;
            assert_eq!(
                lifecycle(&mut node),
                X_MOVED_FROM_A_TO_B,
                "x moves, and nothing restarts"
            );
            assert!(
                Arc::ptr_eq(&a_before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert!(
                Arc::ptr_eq(&b_before, &node.fm.get_runtime("b").expect("b runs")),
                "b was not restarted"
            );
            assert_eq!(node.on_air("a"), "w", "a keeps w on air");
            assert_eq!(node.on_air("b"), "v", "b keeps v on air");
            assert!(!node.runs("a", "x").await, "a gave x up");
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.udp_bind("b", "x", port + 3).await.as_deref(),
                Some(category::UDP),
                "b's x binds its new port"
            );
            assert_eq!(
                node.flags().await,
                flags_of(&[("w", true), ("x", false), ("v", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_redefined_as_it_moves_to_a_flow_listed_ahead_restarts_nothing() {
        move_a_standby_redefined(29830, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_redefined_as_it_moves_to_a_flow_listed_after_restarts_nothing() {
        move_a_standby_redefined(29834, false).await;
    }

    /// Flow `a`'s input on air `x` moves to flow `b`, which lists it ahead of
    /// `v`, its own input on air, and, with `edited`, the push moves `x` to
    /// another port as it does. The push flags `x` active still, as the
    /// manager's copy of the config has it, and `a`'s standby `w` active in
    /// its place. `b` keeps `v` on air and saved so, adding `x` as a standby
    /// with no restart, and `a` puts `w` on air in a Take, whichever flow is
    /// listed first. Up to 0.119.0 the push held `x` active and `v` passive
    /// in `b`'s saved flags, `x` having been on air, though in `a`; and with
    /// `edited`, `b` was restarted for `x` and came back with `x` on air.
    async fn move_the_input_on_air_ahead_of_another(
        port: u16,
        edited: bool,
        gaining_flow_first: bool,
    ) {
        on_a_node(move |mut node| async move {
            let x_at = if edited { port + 3 } else { port };
            node.push(
                &serde_json::json!([
                    udp("x", port, true),
                    udp("w", port + 1, false),
                    udp("v", port + 2, true)
                ]),
                serde_json::json!([flow("a", &["x", "w"]), flow("b", &["v"])]),
            )
            .await;
            node.forget_events();
            let (a_before, b_before) = (
                node.fm.get_runtime("a").expect("a runs"),
                node.fm.get_runtime("b").expect("b runs"),
            );
            let (a, b) = (flow("a", &["w"]), flow("b", &["x", "v"]));
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(
                &serde_json::json!([
                    udp("x", x_at, true),
                    udp("w", port + 1, true),
                    udp("v", port + 2, true)
                ]),
                flows,
            )
            .await;
            assert_eq!(
                lifecycle(&mut node),
                X_MOVED_FROM_A_TO_B,
                "x moves, and nothing restarts"
            );
            assert!(
                Arc::ptr_eq(&a_before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert!(
                Arc::ptr_eq(&b_before, &node.fm.get_runtime("b").expect("b runs")),
                "b was not restarted"
            );
            assert_eq!(node.on_air("b"), "v", "b keeps its own input on air");
            assert_eq!(
                node.on_air("a"),
                "w",
                "a has on air the member the push flags"
            );
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.udp_bind("b", "x", x_at).await.as_deref(),
                Some(category::UDP),
                "b's x binds its port"
            );
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", false), ("w", true), ("v", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_moved_to_a_flow_listed_ahead_leaves_that_flow_s_own_on_air() {
        move_the_input_on_air_ahead_of_another(29838, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_moved_to_a_flow_listed_after_leaves_that_flow_s_own_on_air() {
        move_the_input_on_air_ahead_of_another(29842, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_redefined_as_it_moves_to_a_flow_listed_ahead_restarts_nothing() {
        move_the_input_on_air_ahead_of_another(29846, true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_input_on_air_redefined_as_it_moves_to_a_flow_listed_after_restarts_nothing() {
        move_the_input_on_air_ahead_of_another(29850, true, false).await;
    }

    /// As [`move_the_input_on_air_ahead_of_another`], `x` not edited, with a
    /// change `b` is restarted for: `b` comes back from the pushed config
    /// with its own `v` on air, not `x`, whichever flow is listed first. Up
    /// to 0.119.0 the push held `x` active in `b`, so the restart put `x` on
    /// air in `b`: a Take no one asked for.
    async fn restart_a_flow_taking_on_an_input_on_air_elsewhere(
        port: u16,
        gaining_flow_first: bool,
    ) {
        on_a_node(move |node| async move {
            let inputs = |w_active| {
                serde_json::json!([
                    udp("x", port, true),
                    udp("w", port + 1, w_active),
                    udp("v", port + 2, true)
                ])
            };
            node.push(
                &inputs(false),
                serde_json::json!([flow("a", &["x", "w"]), flow("b", &["v"])]),
            )
            .await;
            let mut b = flow("b", &["x", "v"]);
            b["content_analysis"] = serde_json::json!({ "lite": true });
            let a = flow("a", &["w"]);
            let flows = if gaining_flow_first {
                serde_json::json!([b, a])
            } else {
                serde_json::json!([a, b])
            };
            node.push(&inputs(true), flows).await;
            assert_eq!(node.on_air("b"), "v", "b comes back on its own input");
            assert_eq!(node.on_air("a"), "w", "a has w on air");
            assert!(node.runs("b", "x").await, "b runs x");
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", false), ("w", true), ("v", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_restarted_ahead_as_it_takes_on_an_input_on_air_elsewhere_keeps_its_own() {
        restart_a_flow_taking_on_an_input_on_air_elsewhere(29854, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_restarted_after_as_it_takes_on_an_input_on_air_elsewhere_keeps_its_own() {
        restart_a_flow_taking_on_an_input_on_air_elsewhere(29665, false).await;
    }

    /// What [`move_an_input_onto_the_port_of_the_input_going_off_air`] and
    /// [`replace_the_input_on_air_on_its_port`] find once the push is done:
    /// flow `a` was rebuilt with `on_air` on air, though the push may flag
    /// nothing, and runs `runs`, the saved config says so, `on_air` binds
    /// `x`'s port at its first try, once `x` is gone, never having met it
    /// bound (a Critical `port_conflict`), and no member was put on air in
    /// `x`'s place.
    async fn rebuilt_with_on_air(
        node: &mut Node,
        before: &Arc<crate::engine::flow::FlowRuntime>,
        port: u16,
        on_air: &str,
        runs: &[&str],
        flags: &[(&str, bool)],
    ) {
        assert!(
            !Arc::ptr_eq(before, &node.fm.get_runtime("a").expect("a runs")),
            "a was rebuilt"
        );
        assert_eq!(node.on_air("a"), on_air, "a has {on_air} on air");
        assert!(!node.runs("a", "x").await, "a let x go");
        for input in runs {
            assert!(node.runs("a", input).await, "a runs {input}");
        }
        assert_eq!(
            node.flags().await,
            flags_of(flags),
            "the saved config says what is on air"
        );
        assert!(
            node.raised(&format!("Input '{on_air}' could not"))
                .is_empty(),
            "{on_air} was not dropped"
        );
        assert!(
            node.raised("Flow 'a': active input moved").is_empty(),
            "no member was put on air in x's place"
        );
        assert_eq!(
            node.udp_bind("a", on_air, port).await.as_deref(),
            Some(category::UDP),
            "{on_air} binds x's port at its first try, once x is gone"
        );
        assert!(!node.met_a_port(on_air), "{on_air} never met x's port");
    }

    /// As [`an_addition_on_the_port_of_the_input_going_off_air_waits_for_the_take`],
    /// with `y`, which flow `a` takes on from flow `g`, moved onto the port
    /// of `x`, the input on air `a` deletes, in place of a new `z`: an
    /// addition to `a` with its new definition, which binds only once `x`
    /// is off air. The push puts `y` on air in `x`'s place: with
    /// `y_flagged` it flags `y`, listed after `w`; without, it flags
    /// nothing and lists `y` first.
    ///
    /// `a` cannot put `y` on air until `x` has let its port go, nor let `x`
    /// go before something is on air, so it is rebuilt from the pushed
    /// config once every flow has had its turn, with `y` on air, flagged or
    /// not, whichever of `a` and `g` is listed first. With `a` listed first,
    /// `a` holds its addition of `y` back until `g` has let it go, and its
    /// take of `x` off air waits for `y`; added as soon as `g` let it go,
    /// `y` would meet `x`'s port bound and be dropped from the running flow
    /// with a Warning. With `g` listed first, `g` has let `y` go by `a`'s
    /// turn, and `a` defers `y` without a try, as binding `x`'s port. Either
    /// way the two then wait on each other, and `y` never meets `x`'s port
    /// bound.
    ///
    /// Before this rule, with `g` listed first `a` added `y`, which met
    /// `x`'s port bound (a Critical `port_conflict`), put `w` on air in
    /// `x`'s place, with no restart, and added `y` passive once `x` had
    /// gone, and with nothing flagged the rebuild with `a` listed first came
    /// back with nothing on air. Up to 0.119.0 `a` took `y` for an edited
    /// member, was restarted for it, and came back with `y` on air where the
    /// push flagged it.
    async fn move_an_input_onto_the_port_of_the_input_going_off_air(
        port: u16,
        a_first: bool,
        y_flagged: bool,
    ) {
        on_a_node(move |mut node| async move {
            node.push(
                &serde_json::json!([
                    udp("x", port, true),
                    udp("w", port + 1, false),
                    udp("g0", port + 2, true),
                    udp("y", port + 3, false)
                ]),
                serde_json::json!([flow("a", &["x", "w"]), flow("g", &["g0", "y"])]),
            )
            .await;
            for (owner, input, at) in [("a", "x", port), ("g", "y", port + 3)] {
                assert_eq!(
                    node.udp_bind(owner, input, at).await.as_deref(),
                    Some(category::UDP),
                    "{owner}'s {input} binds its port"
                );
            }
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            let a = if y_flagged {
                flow("a", &["w", "y"])
            } else {
                flow("a", &["y", "w"])
            };
            let g = flow("g", &["g0"]);
            let flows = if a_first {
                serde_json::json!([a, g])
            } else {
                serde_json::json!([g, a])
            };
            node.push(
                &serde_json::json!([
                    udp("w", port + 1, false),
                    udp("g0", port + 2, true),
                    udp("y", port, y_flagged)
                ]),
                flows,
            )
            .await;
            assert!(!node.runs("g", "y").await, "g gave y up");
            rebuilt_with_on_air(
                &mut node,
                &before,
                port,
                "y",
                &["w", "y"],
                &[("w", false), ("g0", true), ("y", true)],
            )
            .await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_moved_onto_the_port_of_the_input_going_off_air_ahead_goes_on_air() {
        move_an_input_onto_the_port_of_the_input_going_off_air(29870, true, true).await;
    }

    /// Before this rule `a` put `w` on air in `x`'s place and added `y`
    /// passive (the test was `…_after_binds_it` and said so), `y` having met
    /// `x`'s port bound.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_input_moved_onto_the_port_of_the_input_going_off_air_after_goes_on_air() {
        move_an_input_onto_the_port_of_the_input_going_off_air(29874, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unflagged_input_moved_onto_the_port_of_the_input_going_off_air_ahead_goes_on_air() {
        move_an_input_onto_the_port_of_the_input_going_off_air(29500, true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unflagged_input_moved_onto_the_port_of_the_input_going_off_air_after_goes_on_air() {
        move_an_input_onto_the_port_of_the_input_going_off_air(29504, false, false).await;
    }

    /// Flow `a` deletes its input on air `x` and takes on a new input `z` on
    /// `x`'s port, to go on air in its place: flagged, listed after the
    /// standby `w` `a` keeps (`standby`), or, with `z_flagged` false, with
    /// nothing flagged and listed first. `z` binds only once `x` is off air,
    /// and `x` cannot go before something is on air, so `a` defers `z`
    /// without a try and is rebuilt from the pushed config once every flow
    /// has had its turn, with `z` on air, `z` never meeting `x`'s port
    /// bound. Up to 0.119.0, and before this rule, `z` met `x`'s port bound
    /// (a Critical `port_conflict`), `a` put `w` on air in `x`'s place, with
    /// no restart, and added `z` passive once `x` had gone; and with no
    /// standby `a` was restarted at its turn, with nothing on air where the
    /// push flagged nothing.
    async fn replace_the_input_on_air_on_its_port(port: u16, standby: bool, z_flagged: bool) {
        on_a_node(move |mut node| async move {
            let (before_inputs, before_roster, inputs, roster) = if standby {
                (
                    serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                    vec!["x", "w"],
                    serde_json::json!([udp("w", port + 1, false), udp("z", port, z_flagged)]),
                    if z_flagged {
                        vec!["w", "z"]
                    } else {
                        vec!["z", "w"]
                    },
                )
            } else {
                (
                    serde_json::json!([udp("x", port, true)]),
                    vec!["x"],
                    serde_json::json!([udp("z", port, z_flagged)]),
                    vec!["z"],
                )
            };
            node.push(
                &before_inputs,
                serde_json::json!([flow("a", &before_roster)]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(&inputs, serde_json::json!([flow("a", &roster)]))
                .await;
            let (runs, flags): (&[&str], &[(&str, bool)]) = if standby {
                (&["w", "z"], &[("w", false), ("z", true)])
            } else {
                (&["z"], &[("z", true)])
            };
            rebuilt_with_on_air(&mut node, &before, port, "z", runs, flags).await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_input_on_the_port_of_the_input_on_air_it_replaces_goes_on_air() {
        replace_the_input_on_air_on_its_port(29508, true, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unflagged_new_input_on_the_port_of_the_input_on_air_it_replaces_goes_on_air() {
        replace_the_input_on_air_on_its_port(29511, true, false).await;
    }

    /// With no standby, the flow is rebuilt as it always was, now with `z`
    /// on air.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_input_replacing_the_only_input_on_air_on_its_port_goes_on_air() {
        replace_the_input_on_air_on_its_port(29514, false, true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unflagged_new_input_replacing_the_only_input_on_air_on_its_port_goes_on_air() {
        replace_the_input_on_air_on_its_port(29517, false, false).await;
    }

    /// Flow starts are gated (resources critical under `gate_flows`), so `a`
    /// cannot be rebuilt: a push replacing its input on air `x` with a new
    /// `z` on `x`'s port tries `z` at once, which is refused
    /// `input_resource_critical`, and hands `x`'s place to the standby `w`,
    /// the flow running on. Deferred to wait on itself, `z` had `a` rebuilt,
    /// and the gate refused the start: `a` was off air with the push acked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_input_on_the_port_of_the_input_on_air_is_refused_while_starts_are_gated() {
        on_a_node(|mut node| async move {
            let port = 29560;
            node.push(
                &serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                serde_json::json!([flow("a", &["x", "w"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            let before = node.fm.get_runtime("a").expect("a runs");
            node.resources
                .resources_critical
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let err = node
                .push_answer(
                    &serde_json::json!([udp("w", port + 1, false), udp("z", port, true)]),
                    serde_json::json!([flow("a", &["w", "z"])]),
                )
                .await
                .expect_err("z is refused");
            assert_eq!(
                err.code.as_deref(),
                Some("input_resource_critical"),
                "{err:?}"
            );
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs on")),
                "a was not rebuilt"
            );
            assert_eq!(node.on_air("a"), "w", "w is on air");
            assert!(node.runs("a", "w").await, "w runs");
            assert!(!node.runs("a", "z").await, "z does not run");
            assert!(!node.runs("a", "x").await, "x is gone");
        })
        .await;
    }

    /// Flow starts were gated after `a`'s turn: `a` waits on itself, to
    /// take `x` off air for `z`, which binds `x`'s port, when the push's
    /// turns end. [`settle_held_back`] hands `x`'s place to the standby `w`
    /// instead of rebuilding `a`, whose start the gate would refuse, and
    /// `z`'s addition, made once `x` is off air, is refused
    /// `input_resource_critical`. The rebuild left `a` down with the push
    /// acked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_waiting_on_itself_is_not_rebuilt_once_starts_are_gated() {
        on_a_node(|mut node| async move {
            let port = 29566;
            node.push(
                &serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                serde_json::json!([flow("a", &["x", "w"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            let before = node.fm.get_runtime("a").expect("a runs");
            let z: InputDefinition = serde_json::from_value(udp("z", port, true)).expect("z");
            let mut config = node.cfg.read().await.clone();
            config.inputs.push(z.clone());
            config.flows[0].input_ids = vec!["z".to_string(), "w".to_string()];
            let mut held = HeldBack::default();
            held.adds.push(HeldAdd {
                flow_id: "a".to_string(),
                def: z,
                swap: false,
                holder: crate::engine::manager::InputHolder {
                    flow_id: "a".to_string(),
                    input_id: "x".to_string(),
                },
                after_take: true,
            });
            held.takes.push(WaitingTake {
                flow_id: "a".to_string(),
                on_air: "x".to_string(),
                candidates: vec!["z".to_string(), "w".to_string()],
            });
            node.resources
                .resources_critical
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let (mut forced_actives, mut refused_adds) = (Vec::new(), Vec::new());
            settle_held_back(
                &node.fm,
                &node.webrtc,
                &config,
                &["a"],
                &mut held,
                &mut forced_actives,
                &mut refused_adds,
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs on")),
                "a was not rebuilt"
            );
            assert_eq!(node.on_air("a"), "w", "w is on air");
            assert!(!node.runs("a", "x").await, "x is gone");
            assert!(!node.runs("a", "z").await, "z does not run");
            assert_eq!(forced_actives, [("a".to_string(), "w".to_string())]);
            let refused: Vec<_> = refused_adds
                .iter()
                .map(|r| (r.input_id.as_str(), r.code))
                .collect();
            assert_eq!(refused, [("z", "input_resource_critical")]);
            assert!(
                held.adds.is_empty() && held.takes.is_empty(),
                "nothing left held"
            );
        })
        .await;
    }

    /// `a` replaces its input on air `x` with a WHIP input `h` pinned to
    /// `x`'s address and puts the standby `w` on air. `h` waits for `x` to go
    /// and is added after it, with its channel registered for browsers to
    /// pair with. Deferred and added on the retry, it was added with no
    /// channel, so no browser could publish to it until the flow restarted.
    #[cfg(feature = "webrtc")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_whip_input_added_after_the_input_on_air_goes_is_registered() {
        use crate::api::webrtc::registry::Signalling;
        on_a_node(|mut node| async move {
            let port = 29563;
            node.push(
                &serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                serde_json::json!([flow("a", &["x", "w"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &serde_json::json!([
                    udp("w", port + 1, true),
                    {
                        "id": "h", "name": "h", "type": "webrtc", "active": false,
                        "bind_addr": format!("127.0.0.1:{port}"),
                        "bearer_token": "whip-token"
                    }
                ]),
                serde_json::json!([flow("a", &["w", "h"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs on")),
                "a was not rebuilt"
            );
            assert_eq!(node.on_air("a"), "w", "w is on air");
            assert!(node.runs("a", "h").await, "h runs");
            let registry = node.webrtc.as_ref().expect("a registry");
            assert_eq!(
                registry.bearer_token(Signalling::Whip, "a").as_deref(),
                Some("whip-token"),
                "h's channel is registered"
            );
        })
        .await;
    }

    /// Flow `c`, listed first, deletes its input on air `q` and takes on
    /// `x`, on air in flow `a`, moved to another port; `a` deletes `x` and
    /// takes on a new `z` on `x`'s port, flagged. `c`'s take of `q` off air
    /// waits for `x`, which `a` still runs, and `a`'s take of `x` off air
    /// waits for `z`, which binds only once `x` is off air: `a` waits on
    /// itself, which nothing but its rebuild ends, and `c` waits on `a`.
    /// [`settle_held_back`] rebuilds `a` first, with `z` on air, though `c`
    /// comes first in start order: `a` lets `x` go, and `c` adds it and puts
    /// it on air, the pointer moved, with no restart. Taken in start order,
    /// `c` was rebuilt, off air from its stop until `a`'s rebuild let `x` go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flow_waiting_on_itself_is_rebuilt_ahead_of_a_flow_waiting_on_it() {
        on_a_node(|mut node| async move {
            let port = 29530;
            node.push(
                &serde_json::json!([
                    udp("q", port + 2, true),
                    udp("x", port, true),
                    udp("w", port + 1, false)
                ]),
                serde_json::json!([flow("c", &["q"]), flow("a", &["x", "w"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            node.forget_events();
            let (c, a) = (
                node.fm.get_runtime("c").expect("c runs"),
                node.fm.get_runtime("a").expect("a runs"),
            );
            node.push(
                &serde_json::json!([
                    udp("x", port + 3, true),
                    udp("w", port + 1, false),
                    udp("z", port, true)
                ]),
                serde_json::json!([flow("c", &["x"]), flow("a", &["w", "z"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&c, &node.fm.get_runtime("c").expect("c runs")),
                "c was not restarted"
            );
            assert!(
                !Arc::ptr_eq(&a, &node.fm.get_runtime("a").expect("a runs")),
                "a was rebuilt"
            );
            assert_eq!(node.on_air("c"), "x", "c has x on air");
            assert_eq!(node.on_air("a"), "z", "a has z on air");
            assert!(!node.runs("c", "q").await, "c let q go");
            assert!(!node.runs("a", "x").await, "a let x go");
            assert!(node.runs("c", "x").await, "c runs x");
            assert!(node.runs("a", "w").await, "a runs w");
            assert_eq!(
                node.udp_bind("c", "x", port + 3).await.as_deref(),
                Some(category::UDP),
                "c's x binds its new port"
            );
            assert_eq!(
                node.udp_bind("a", "z", port).await.as_deref(),
                Some(category::UDP),
                "a's z binds x's port at its first try"
            );
            assert_eq!(
                node.flags().await,
                flags_of(&[("x", true), ("w", false), ("z", true)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    /// Flow `a` deletes its input on air `x` for its standby `w`, flagged,
    /// and takes on a new standby `z` on `x`'s port. `w` goes on air in
    /// `x`'s place with no restart, and `z`, which binds only once `x` is
    /// off air, is added after `x` has gone, without a try before: it never
    /// meets `x`'s port bound. Up to 0.119.0 `z` was added first, met `x`'s
    /// port bound (a Critical `port_conflict`) and was added again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standby_on_the_port_of_the_input_going_off_air_meets_no_port_bound() {
        on_a_node(|mut node| async move {
            let port = 29550;
            node.push(
                &serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                serde_json::json!([flow("a", &["x", "w"])]),
            )
            .await;
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &serde_json::json!([udp("w", port + 1, true), udp("z", port, false)]),
                serde_json::json!([flow("a", &["w", "z"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not restarted"
            );
            assert_eq!(node.on_air("a"), "w", "w went on air in x's place");
            assert!(
                !node.raised("Flow 'a': active input moved").is_empty(),
                "the pointer move was reported"
            );
            assert!(!node.runs("a", "x").await, "a let x go");
            assert!(node.runs("a", "z").await, "a runs z");
            assert_eq!(
                node.udp_bind("a", "z", port).await.as_deref(),
                Some(category::UDP),
                "z binds x's port at its first try, once x is gone"
            );
            assert!(!node.met_a_port("z"), "z never met x's port");
            assert_eq!(
                node.flags().await,
                flags_of(&[("w", true), ("z", false)]),
                "the saved config says what is on air"
            );
        })
        .await;
    }

    /// Flow `a`, assembled from a PID slot on `w`, has its active pointer on
    /// `x`, a member its assembly does not read, and the push deletes `x`
    /// and adds `z` on `x`'s port, flagged. On an assembled flow the pointer
    /// is all the input on air is, so `a` is not rebuilt for `z` to go on
    /// air in `x`'s place, as a flow that is not assembled is: as before the
    /// rule, `z` meets `x`'s port bound, the pointer moves to `w`, `x` goes,
    /// and `z` is added again, with no restart. Rebuilt, `a` cut its program
    /// for nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_assembled_flow_is_not_rebuilt_for_an_input_on_the_port_of_its_input_on_air() {
        on_a_node(|mut node| async move {
            let port = 29540;
            let assembled = |input_ids: &[&str]| {
                let mut a = flow("a", input_ids);
                a["assembly"] = serde_json::json!({
                    "kind": "spts",
                    "pcr_source": { "input_id": "w", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                        { "source": { "type": "pid", "input_id": "w", "source_pid": 256 },
                          "out_pid": 512, "stream_type": 27 }
                    ]}]
                });
                a
            };
            node.push(
                &serde_json::json!([udp("x", port, true), udp("w", port + 1, false)]),
                serde_json::json!([assembled(&["x", "w"])]),
            )
            .await;
            assert_eq!(node.on_air("a"), "x", "a's pointer is on x");
            assert_eq!(
                node.udp_bind("a", "x", port).await.as_deref(),
                Some(category::UDP),
                "a's x binds its port"
            );
            node.forget_events();
            let before = node.fm.get_runtime("a").expect("a runs");
            node.push(
                &serde_json::json!([udp("w", port + 1, false), udp("z", port, true)]),
                serde_json::json!([assembled(&["w", "z"])]),
            )
            .await;
            assert!(
                Arc::ptr_eq(&before, &node.fm.get_runtime("a").expect("a runs")),
                "a was not rebuilt"
            );
            assert_eq!(node.on_air("a"), "w", "the pointer moved to w");
            assert!(!node.runs("a", "x").await, "a let x go");
            assert!(node.runs("a", "w").await, "a runs w");
            assert!(node.runs("a", "z").await, "a runs z");
            assert_eq!(
                node.udp_bind("a", "z", port).await.as_deref(),
                Some(category::PORT_CONFLICT),
                "z met x's port"
            );
            assert_eq!(
                node.udp_bind("a", "z", port).await.as_deref(),
                Some(category::UDP),
                "once x is gone, z binds it"
            );
            assert_eq!(
                node.flags().await,
                flags_of(&[("w", true), ("z", false)]),
                "the saved config says where the pointer is"
            );
        })
        .await;
    }
}

#[cfg(test)]
mod failed_output_removal_tests {
    //! A failed `remove_output` is classified against a **live**
    //! `FlowManager`, not asserted about.
    //!
    //! The command arm's whole job is to tell "the runtime has nothing to
    //! stop" from "the runtime cannot answer right now", and the two are
    //! reported by the same `Result::Err`. Get it wrong in the permissive
    //! direction and an output keeps emitting after the config has dropped
    //! it — running, absent from `config.json`, invisible to the manager and
    //! removable by nobody. Get it wrong in the restrictive direction and a
    //! passive output can never be detached, which is the bug the swallow was
    //! added to fix.
    //!
    //! UDP on loopback throughout: real sockets, no peer required, hermetic.
    use super::*;
    use crate::config::models::{AppConfig, FlowConfig, InputDefinition, OutputConfig};
    use crate::stats::collector::StatsCollector;

    fn fm() -> Arc<FlowManager> {
        let stats = Arc::new(StatsCollector::new());
        let (event_sender, rx) = crate::manager::events::event_channel();
        // Keep the receiver alive so the best-effort emitters don't turn every
        // event into a send error under `-- --nocapture`.
        Box::leak(Box::new(rx));
        let resource_state = Arc::new(crate::engine::resource_monitor::SystemResourceState::new());
        Arc::new(FlowManager::new(
            stats,
            false,
            event_sender,
            resource_state,
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ))
    }

    fn udp_input(id: &str, port: u16) -> InputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": true,
            "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
        }))
        .expect("input fixture")
    }

    /// `active: false` is the case the demo rig hit: `FlowRuntime::start`
    /// loops over `config.outputs.iter().filter(|o| o.active())`, so a passive
    /// output has no handle for the whole life of the flow.
    fn udp_output(id: &str, port: u16, active: bool) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": active,
            "type": "udp", "dest_addr": format!("127.0.0.1:{port}")
        }))
        .expect("output fixture")
    }

    fn config(input: InputDefinition, output: OutputConfig) -> AppConfig {
        let flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1",
            "input_ids": [input.id.clone()],
            "output_ids": [output.id().to_string()],
        }))
        .expect("flow fixture");
        AppConfig {
            inputs: vec![input],
            outputs: vec![output],
            flows: vec![flow],
            ..Default::default()
        }
    }

    async fn start(fm: &Arc<FlowManager>, cfg: &AppConfig) {
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        fm.create_flow(resolved).await.expect("create_flow");
    }

    /// The permissive half, and the one the swallow was written for: a passive
    /// output on a running flow. `remove_output` really does fail, and the
    /// failure really does mean "nothing is running".
    #[tokio::test]
    async fn a_passive_output_on_a_running_flow_is_not_attached() {
        let fm = fm();
        let cfg = config(udp_input("a", 41901), udp_output("o", 41951, false));
        start(&fm, &cfg).await;

        assert_eq!(
            fm.running_output_ids("f1").await,
            Some(Vec::new()),
            "a passive output must not have been spawned"
        );
        assert!(
            fm.remove_output("f1", "o").await.is_err(),
            "this is the failure the classification has to interpret; if it \
             starts succeeding the arm below is dead code"
        );

        assert_eq!(
            classify_failed_output_removal(&fm, "f1", "o", true).await,
            FailedOutputRemoval::NotAttached,
            "a running flow that holds no task for the output is authoritative — refusing \
             here is what made a passive output impossible to detach at all"
        );
        let _ = fm.destroy_flow("f1").await;
    }

    /// The restrictive half. An output the runtime is still holding must never
    /// be reported as absent, whatever the error said.
    #[tokio::test]
    async fn an_output_the_runtime_still_holds_is_never_read_as_absent() {
        let fm = fm();
        let cfg = config(udp_input("a", 41902), udp_output("o", 41952, true));
        start(&fm, &cfg).await;

        assert_eq!(
            fm.running_output_ids("f1").await,
            Some(vec!["o".to_string()]),
            "an active output must be spawned"
        );
        assert_eq!(
            classify_failed_output_removal(&fm, "f1", "o", true).await,
            FailedOutputRemoval::StillAttached,
        );
        let _ = fm.destroy_flow("f1").await;
    }

    /// The window this change exists to close. "Flow is not running" says
    /// nothing about the output, and an enabled flow that is absent from the
    /// registry is between lives — `destroy_flow` removes it before awaiting a
    /// stop that runs to tens of seconds, and `create_flow` inserts it only
    /// after every task has spawned. A rebuild resolves from a snapshot that
    /// still lists the output, so editing the config here leaves it running
    /// and unremovable.
    #[tokio::test]
    async fn an_enabled_flow_absent_from_the_registry_is_refused() {
        let fm = fm();
        // Deliberately never started, which is what mid-restart looks like
        // from the outside.
        assert_eq!(
            classify_failed_output_removal(&fm, "f1", "o", true).await,
            FailedOutputRemoval::BetweenLives {
                why: "is enabled but not in the registry, so it is most likely restarting",
            },
        );
    }

    /// And the escape hatch that keeps the original bug fixed: a disabled flow
    /// is not coming back on its own, so nothing of the output can be running
    /// and the config is the only plane left to edit.
    #[tokio::test]
    async fn a_disabled_flow_absent_from_the_registry_detaches() {
        let fm = fm();
        assert_eq!(
            classify_failed_output_removal(&fm, "f1", "o", false).await,
            FailedOutputRemoval::FlowAbsent,
        );
    }

    /// A flow mid-teardown is neither running nor absent, and must be told
    /// apart from both — the same `stopping` evidence #88 added for inputs.
    ///
    /// The window is held open deterministically rather than raced for: the
    /// test takes a read guard on the runtime's `output_handles`, and
    /// `FlowRuntime::stop` parks on the matching write. `destroy_flow` has by
    /// then removed the flow from the registry and set the `stopping` mark,
    /// and cannot clear it until `stop()` returns — which it cannot do until
    /// the guard drops. A first version of this test spawned the teardown and
    /// polled for the window; on a current-thread runtime the whole teardown
    /// ran inside one scheduling slice, the window was never observed, and a
    /// racy test that passes by never reaching its assertion proves nothing.
    #[tokio::test]
    async fn a_flow_being_torn_down_is_refused_even_when_disabled_in_config() {
        let fm = fm();
        let cfg = config(udp_input("a", 41903), udp_output("o", 41953, true));
        start(&fm, &cfg).await;

        let runtime = fm.get_runtime("f1").expect("flow should be running");
        let handles_guard = runtime.output_handles.read().await;

        let fm2 = Arc::clone(&fm);
        let stop = tokio::spawn(async move { fm2.destroy_flow("f1").await });
        // Hand the teardown the scheduler until it has published the mark.
        // It cannot get past the `output_handles` write while the guard is
        // held, so this terminates and then stays put.
        let mut parked = false;
        for _ in 0..1000 {
            if fm.is_stopping("f1") {
                parked = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(parked, "teardown never published the `stopping` mark");
        assert!(
            !fm.is_running("f1"),
            "`destroy_flow` removes the flow from the registry before stopping it — that \
             gap is the whole reason `is_stopping` has to be consulted"
        );

        assert_eq!(
            classify_failed_output_removal(&fm, "f1", "o", false).await,
            FailedOutputRemoval::BetweenLives {
                why: "is being torn down",
            },
            "a flow mid-teardown must not be read as absent — `enabled` is false here, so \
             `is_stopping` is the only thing standing between the config edit and a \
             runtime nobody can see"
        );

        drop(handles_guard);
        let _ = stop.await;
    }
}

#[cfg(test)]
mod output_diff_live_flow_tests {
    //! #88, output half: drive `diff_outputs` against a live `FlowManager`.
    //!
    //! The input half of this reconcile was fixed and the output half was not,
    //! so `running_output_ids(..).unwrap_or_default()` kept fabricating an
    //! empty running set for a flow that is not in the registry. Everything
    //! downstream then reads as "already reconciled": the removal loop iterates
    //! nothing, every add fails "Flow is not running" into a `tracing::warn!`,
    //! and the push persists and acks success having applied none of it.
    //!
    //! UDP on loopback throughout: real sockets, no peer required, hermetic.
    use super::*;
    use crate::config::models::{AppConfig, FlowConfig, InputDefinition, OutputConfig};
    use crate::stats::collector::StatsCollector;

    pub(super) fn fm() -> Arc<FlowManager> {
        let stats = Arc::new(StatsCollector::new());
        let (event_sender, rx) = crate::manager::events::event_channel();
        // Keep the receiver alive so the best-effort emitters don't turn every
        // event into a send error under `-- --nocapture`.
        Box::leak(Box::new(rx));
        let resource_state = Arc::new(crate::engine::resource_monitor::SystemResourceState::new());
        Arc::new(FlowManager::new(
            stats,
            false,
            event_sender,
            resource_state,
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ))
    }

    pub(super) fn udp_input(id: &str, port: u16) -> InputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": true,
            "type": "udp", "bind_addr": format!("127.0.0.1:{port}")
        }))
        .expect("input fixture")
    }

    pub(super) fn udp_output(id: &str, port: u16) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": true,
            "type": "udp", "dest_addr": format!("127.0.0.1:{port}")
        }))
        .expect("output fixture")
    }

    /// `outputs` are the flow's members; `spare` are defined on the node but
    /// not attached, so a diff can add them.
    pub(super) fn config(input: InputDefinition, outputs: Vec<OutputConfig>, spare: Vec<OutputConfig>) -> AppConfig {
        let flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "f1", "name": "f1",
            "input_ids": [input.id.clone()],
            "output_ids": outputs.iter().map(|o| o.id().to_string()).collect::<Vec<_>>(),
        }))
        .expect("flow fixture");
        let mut all = outputs;
        all.extend(spare);
        AppConfig {
            inputs: vec![input],
            outputs: all,
            flows: vec![flow],
            ..Default::default()
        }
    }

    pub(super) async fn start(fm: &Arc<FlowManager>, cfg: &AppConfig) {
        let resolved = cfg.resolve_flow(&cfg.flows[0]).expect("resolve");
        fm.create_flow(resolved).await.expect("create_flow");
    }

    /// The positive control, and the reason the guard cannot simply be "always
    /// defer": against a flow that really is in the registry, the reconcile
    /// still adds and removes in place and reports nothing to escalate.
    #[tokio::test]
    async fn a_running_flow_is_reconciled_in_place_and_defers_nothing() {
        let fm = fm();
        let cfg = config(
            udp_input("a", 42001),
            vec![udp_output("o1", 42051)],
            vec![udp_output("o2", 42052)],
        );
        start(&fm, &cfg).await;

        let outcome = diff_outputs(&fm, "f1", &["o2".to_string()], &cfg).await;

        assert_eq!(
            outcome,
            OutputDiffOutcome::default(),
            "a live flow needs no restart to take an output edit — that is the whole \
             point of the surgical path"
        );
        assert_eq!(
            fm.running_output_ids("f1").await,
            Some(vec!["o2".to_string()]),
            "o1 should have been torn down and o2 spawned"
        );
        let _ = fm.destroy_flow("f1").await;
    }

    /// #88: a flow that is not in the registry must not be diffed as if it were
    /// running with zero outputs. Nothing was reconciled, so the caller has to
    /// rebuild — the alternative is the push persisting and acking success
    /// while the rebuild in flight brings the OLD output set back up.
    #[tokio::test]
    async fn an_absent_flow_defers_the_whole_output_set_to_a_restart() {
        let fm = fm();
        let cfg = config(
            udp_input("a", 42002),
            vec![udp_output("o1", 42053)],
            vec![udp_output("o2", 42054)],
        );
        // Deliberately never started, which is what mid-restart looks like
        // from the outside.
        let outcome = diff_outputs(&fm, "f1", &["o2".to_string()], &cfg).await;
        assert!(
            outcome.deferred_to_restart,
            "diffing outputs against a flow that is not running must escalate, not \
             report success"
        );
    }

    /// Why the outcome is a flag and not the id list the input half returns.
    ///
    /// A flow with no outputs at all is legal, so "the new output set" is an
    /// empty list on exactly the push that removed the last output — the push
    /// that most needs the escalation. Carried as ids, that push would report
    /// nothing to escalate and slip straight back through the #88 hole.
    #[tokio::test]
    async fn removing_the_last_output_from_an_absent_flow_still_escalates() {
        let fm = fm();
        let cfg = config(udp_input("a", 42003), vec![udp_output("o1", 42055)], vec![]);
        let outcome = diff_outputs(&fm, "f1", &[], &cfg).await;
        assert!(
            outcome.deferred_to_restart,
            "an empty new output set is a real edit, not 'nothing to do'"
        );
    }

    /// A flow mid-teardown is neither running nor absent and must be told apart
    /// from both — `destroy_flow` drops it from the registry before awaiting a
    /// stop that runs to tens of seconds.
    ///
    /// The window is held open deterministically rather than raced for: the
    /// test takes a read guard on the runtime's `output_handles` and
    /// `FlowRuntime::stop` parks on the matching write, so the flow stays in
    /// the gap until the guard drops. A version that spawned the teardown and
    /// polled would, on a current-thread runtime, run the whole teardown inside
    /// one scheduling slice and pass by never reaching its assertion.
    #[tokio::test]
    async fn a_flow_being_torn_down_defers_rather_than_reporting_an_empty_runtime() {
        let fm = fm();
        let cfg = config(udp_input("a", 42004), vec![udp_output("o1", 42056)], vec![]);
        start(&fm, &cfg).await;

        let runtime = fm.get_runtime("f1").expect("flow should be running");
        let handles_guard = runtime.output_handles.read().await;

        let fm2 = Arc::clone(&fm);
        let stop = tokio::spawn(async move { fm2.destroy_flow("f1").await });
        let mut parked = false;
        for _ in 0..1000 {
            if fm.is_stopping("f1") {
                parked = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(parked, "teardown never published the `stopping` mark");

        // Not under the guard: `running_output_ids` takes a read lock too, and
        // read locks are shared, so this observes the registry miss rather than
        // deadlocking on the parked writer.
        let outcome = diff_outputs(&fm, "f1", &["o1".to_string()], &cfg).await;
        assert!(
            outcome.deferred_to_restart,
            "a flow mid-teardown must not be read as 'running with no outputs'"
        );

        drop(handles_guard);
        let _ = stop.await;
    }
}

#[cfg(test)]
mod output_activation_tests {
    //! `active` says whether an output's task may exist, and only
    //! `activate_output` changes it on an existing output. Driven through
    //! `execute_command` against a live `FlowManager`, so what is asserted is
    //! the ack, what is stored and written to disk, and what is running.
    //!
    //! Ports sit below the kernel's ephemeral range, as in
    //! `update_input_restart_tests`.
    use super::output_diff_live_flow_tests::{config, fm, start, udp_input, udp_output};
    use super::*;
    use crate::config::models::OutputConfig;
    use std::time::Duration;

    struct Rig {
        fm: Arc<FlowManager>,
        tm: Arc<TunnelManager>,
        cfg: Arc<RwLock<AppConfig>>,
        dir: tempfile::TempDir,
    }

    fn passive(mut output: OutputConfig) -> OutputConfig {
        output.set_active(false);
        output
    }

    /// Flow `f1` running on a UDP input bound to `port`, listing `listed`, with
    /// `spare` defined on the node and attached to nothing.
    async fn rig(port: u16, listed: Vec<OutputConfig>, spare: Vec<OutputConfig>) -> Rig {
        let fm = fm();
        let cfg = config(udp_input("a", port), listed, spare);
        start(&fm, &cfg).await;
        let tm = Arc::new(TunnelManager::new(fm.event_sender().clone()));
        Rig {
            fm,
            tm,
            cfg: Arc::new(RwLock::new(cfg)),
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    impl Rig {
        async fn command(
            &self,
            action_type: &str,
            action: serde_json::Value,
        ) -> Result<Option<serde_json::Value>, CommandError> {
            execute_command(
                action_type,
                &action,
                &self.fm,
                &self.tm,
                &self.cfg,
                &self.dir.path().join("config.json"),
                &self.dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        }

        async fn activate(&self, id: &str, active: bool) -> Result<Option<serde_json::Value>, CommandError> {
            let action = serde_json::json!({ "flow_id": "f1", "output_id": id, "active": active });
            self.command("activate_output", action).await
        }

        async fn running(&self) -> Vec<String> {
            let mut ids = self.fm.running_output_ids("f1").await.expect("f1 runs");
            ids.sort();
            ids
        }

        async fn stored(&self, id: &str) -> OutputConfig {
            let cfg = self.cfg.read().await;
            cfg.outputs.iter().find(|o| o.id() == id).expect("stored").clone()
        }

        /// The `active` this output carries in `config.json`.
        fn saved_active(&self, id: &str) -> bool {
            let saved = std::fs::read_to_string(self.dir.path().join("config.json")).expect("saved");
            let saved: serde_json::Value = serde_json::from_str(&saved).expect("saved is JSON");
            saved["outputs"]
                .as_array()
                .expect("outputs")
                .iter()
                .find(|o| o["id"] == id)
                .expect("saved output")["active"]
                .as_bool()
                .expect("active is written")
        }

        /// The node's config as a push would carry it, edited by `edit`.
        async fn push_of(&self, edit: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
            let mut push = serde_json::to_value(&*self.cfg.read().await).expect("serialise");
            edit(&mut push);
            serde_json::json!({ "config": push })
        }

        /// A token for `id`'s running task, which an action that stops or
        /// replaces that task cancels.
        async fn token_of(&self, id: &str) -> tokio_util::sync::CancellationToken {
            let runtime = self.fm.get_runtime("f1").expect("f1 runs");
            let handles = runtime.output_handles.read().await;
            handles.get(id).expect("running").cancel_token.clone()
        }
    }

    fn set_output_field(push: &mut serde_json::Value, id: &str, field: &str, value: serde_json::Value) {
        let outputs = push["outputs"].as_array_mut().expect("outputs");
        let output = outputs.iter_mut().find(|o| o["id"] == id).expect("pushed output");
        output[field] = value;
    }

    fn dest_of(output: &OutputConfig) -> String {
        serde_json::to_value(output).expect("serialise")["dest_addr"]
            .as_str()
            .expect("udp output has a dest_addr")
            .to_string()
    }

    /// A reconcile reaches every output the flow lists, so a passive one read
    /// as "not running" and was started.
    #[tokio::test]
    async fn a_reconcile_does_not_start_a_passive_output() {
        let rig = rig(27810, vec![udp_output("o1", 27811), passive(udp_output("o2", 27812))], vec![]).await;
        let cfg = rig.cfg.read().await.clone();
        let ids = cfg.flows[0].output_ids.clone();
        let outcome = diff_outputs(&rig.fm, "f1", &ids, &cfg).await;
        assert_eq!(outcome, OutputDiffOutcome::default());
        assert_eq!(rig.running().await, ["o1"]);
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// The other half of the rule: a task the config says may not exist goes.
    #[tokio::test]
    async fn a_reconcile_stops_a_running_output_the_config_says_is_passive() {
        let rig = rig(27813, vec![udp_output("o", 27814)], vec![]).await;
        assert_eq!(rig.running().await, ["o"]);
        let mut cfg = rig.cfg.read().await.clone();
        cfg.outputs[0].set_active(false);
        let ids = cfg.flows[0].output_ids.clone();
        let outcome = diff_outputs(&rig.fm, "f1", &ids, &cfg).await;
        assert_eq!(outcome, OutputDiffOutcome::default());
        assert!(rig.running().await.is_empty());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// `update_flow` and `update_config` both end in that reconcile.
    #[tokio::test]
    async fn update_flow_and_update_config_leave_a_passive_output_stopped() {
        let rig = rig(27815, vec![passive(udp_output("o", 27816))], vec![]).await;

        let flow = rig.cfg.read().await.flows[0].clone();
        let renamed = FlowConfig { name: "renamed".to_string(), ..flow };
        rig.command("update_flow", serde_json::json!({ "flow_id": "f1", "flow": renamed }))
            .await
            .expect("update_flow");
        assert!(rig.running().await.is_empty(), "update_flow started it");

        let push = rig.push_of(|p| p["device_name"] = "renamed".into()).await;
        rig.command("update_config", push).await.expect("update_config");
        assert!(rig.running().await.is_empty(), "update_config started it");
        assert!(!rig.stored("o").await.active());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A cached copy saying `active: true` neither starts it nor records it.
    #[tokio::test]
    async fn a_whole_config_push_does_not_start_a_passive_output() {
        let rig = rig(27817, vec![passive(udp_output("o", 27818))], vec![]).await;
        let push = rig
            .push_of(|p| set_output_field(p, "o", "active", true.into()))
            .await;
        rig.command("update_config", push).await.expect("update_config");
        assert!(rig.running().await.is_empty());
        assert!(!rig.stored("o").await.active());
        assert!(!rig.saved_active("o"));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A cached copy saying `active: false` does not touch an on-air output:
    /// the flag stands and the task is the one that was there.
    #[tokio::test]
    async fn a_whole_config_push_does_not_switch_off_an_active_output() {
        let rig = rig(27819, vec![udp_output("o", 27820)], vec![]).await;
        let token = rig.token_of("o").await;
        let push = rig
            .push_of(|p| set_output_field(p, "o", "active", false.into()))
            .await;
        rig.command("update_config", push).await.expect("update_config");
        assert_eq!(rig.running().await, ["o"]);
        assert!(!token.is_cancelled(), "the running task was replaced");
        assert!(rig.stored("o").await.active());
        assert!(rig.saved_active("o"));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// An id the push creates takes the value it carries, with no task.
    #[tokio::test]
    async fn a_whole_config_push_takes_active_on_an_id_it_adds() {
        let rig = rig(27821, vec![], vec![]).await;
        let push = rig
            .push_of(|p| {
                p["outputs"] = serde_json::json!([passive(udp_output("new", 27822))]);
                p["flows"][0]["output_ids"] = serde_json::json!(["new"]);
            })
            .await;
        rig.command("update_config", push).await.expect("update_config");
        assert!(rig.running().await.is_empty());
        assert!(!rig.stored("new").await.active());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A press landing while a push runs its diff is not overwritten at commit,
    /// though the hold ahead of the diff read the flag before the press.
    ///
    /// The window is held open: the push replaces `o`, so `remove_output` parks
    /// on the matching write while this test holds a read guard on
    /// `output_handles`, and a queued writer is what fails `try_read`. The
    /// press names a spare output, which is flag-only and so does not queue
    /// behind that writer.
    #[tokio::test]
    async fn a_press_during_a_push_is_kept_at_commit() {
        let rig = Arc::new(
            rig(27823, vec![udp_output("o", 27824)], vec![udp_output("spare", 27825)]).await,
        );
        let runtime = rig.fm.get_runtime("f1").expect("f1 runs");
        let handles_guard = runtime.output_handles.read().await;
        let push = rig
            .push_of(|p| set_output_field(p, "o", "dest_addr", "127.0.0.1:27826".into()))
            .await;
        let pusher = Arc::clone(&rig);
        let push = tokio::spawn(async move { pusher.command("update_config", push).await });
        let mut parked = false;
        for _ in 0..2000 {
            if runtime.output_handles.try_read().is_err() {
                parked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(parked, "the push never reached the replacement");

        rig.activate("spare", false).await.expect("the press");

        drop(handles_guard);
        push.await.expect("join").expect("update_config");
        assert!(!rig.stored("spare").await.active(), "the push undid the press");
        assert!(!rig.saved_active("spare"), "the push wrote the old flag to disk");
        assert_eq!(dest_of(&rig.stored("o").await), "127.0.0.1:27826", "the push still applied");
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// An old manager's modal sends no `active`, which parses as true.
    #[tokio::test]
    async fn update_output_of_a_passive_output_persists_the_edit_with_no_task() {
        let rig = rig(27827, vec![passive(udp_output("o", 27828))], vec![]).await;
        let action = serde_json::json!({
            "output_id": "o",
            "output": { "id": "o", "name": "o", "type": "udp", "dest_addr": "127.0.0.1:27829" },
        });
        rig.command("update_output", action).await.expect("update_output");
        assert!(rig.running().await.is_empty());
        let stored = rig.stored("o").await;
        assert!(!stored.active(), "the flag is held");
        assert_eq!(dest_of(&stored), "127.0.0.1:27829", "the edit is stored");
        assert!(!rig.saved_active("o"));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// Activation after that edit runs the edited definition: media reaches
    /// the edited address and not the one the flow started with.
    #[tokio::test]
    async fn activating_after_an_edit_sends_to_the_edited_address() {
        let original = tokio::net::UdpSocket::bind("127.0.0.1:27831").await.expect("bind");
        let edited = tokio::net::UdpSocket::bind("127.0.0.1:27832").await.expect("bind");
        let rig = rig(27830, vec![passive(udp_output("o", 27831))], vec![]).await;
        let edit = serde_json::json!({ "output_id": "o", "output": udp_output("o", 27832) });
        rig.command("update_output", edit).await.expect("update_output");
        assert!(rig.running().await.is_empty());

        rig.activate("o", true).await.expect("activate_output");
        assert_eq!(rig.running().await, ["o"]);

        // Seven null TS packets, sent until they come out: the input binds on
        // its own task, after the flow start has returned.
        let mut datagram = Vec::with_capacity(7 * 188);
        for _ in 0..7 {
            datagram.extend_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            datagram.extend_from_slice(&[0xFF; 184]);
        }
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let mut received = [0u8; 2048];
        let delivered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                sender.send_to(&datagram, "127.0.0.1:27830").await.expect("send");
                let wait = tokio::time::timeout(
                    Duration::from_millis(50),
                    edited.recv_from(&mut received),
                );
                if wait.await.is_ok() {
                    return;
                }
            }
        })
        .await;
        assert!(delivered.is_ok(), "nothing reached the edited address");
        let stray = tokio::time::timeout(
            Duration::from_millis(100),
            original.recv_from(&mut received),
        );
        assert!(stray.await.is_err(), "the old definition is sending to the original address");
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// The flow's start-time snapshot has never heard of this output, and
    /// activation used to answer "not a member of this flow" and ack success.
    #[tokio::test]
    async fn an_output_assigned_after_flow_start_can_be_activated() {
        let rig = rig(27833, vec![], vec![passive(udp_output("o", 27834))]).await;
        rig.cfg.write().await.flows[0].output_ids.push("o".to_string());
        rig.activate("o", true).await.expect("activate_output");
        assert_eq!(rig.running().await, ["o"]);
        assert!(rig.stored("o").await.active());
        assert!(rig.saved_active("o"));

        rig.activate("o", false).await.expect("activate_output");
        assert!(rig.running().await.is_empty());
        assert!(!rig.saved_active("o"));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// An MXL output, which the engine refuses on a build without that feature.
    #[cfg(not(feature = "mxl"))]
    fn mxl_output(active: bool) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "active": active, "type": "mxl_audio",
            "domain_path": "/dev/shm/bilbycast-test", "flow_name": "f",
        }))
        .expect("output fixture")
    }

    /// The flow's next start would refuse this output the same way and take
    /// every sibling off air with it, so the flag goes back and the flow can
    /// still restart.
    #[cfg(not(feature = "mxl"))]
    #[tokio::test]
    async fn a_refused_start_puts_the_flag_back_and_the_flow_can_still_restart() {
        let rig = rig(27835, vec![mxl_output(false), udp_output("sibling", 27851)], vec![]).await;
        let refused = rig.activate("m", true).await.expect_err("the start is refused");
        assert_eq!(refused.code.as_deref(), Some("output_activate_failed"));
        assert_eq!(rig.running().await, ["sibling"]);
        assert!(!rig.stored("m").await.active(), "the flag goes back");
        assert!(!rig.saved_active("m"), "and is written so");

        let action = serde_json::json!({ "flow_id": "f1" });
        rig.command("restart_flow", action).await.expect("the flow restarts");
        assert_eq!(rig.running().await, ["sibling"]);
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// "Back" is to what it was, not to passive: an output already flagged on
    /// that has no task stays flagged on.
    #[cfg(not(feature = "mxl"))]
    #[tokio::test]
    async fn a_refused_start_leaves_a_flag_that_was_already_on() {
        let rig = rig(27852, vec![], vec![mxl_output(true)]).await;
        rig.cfg.write().await.flows[0].output_ids.push("m".to_string());
        let refused = rig.activate("m", true).await.expect_err("the start is refused");
        assert_eq!(refused.code.as_deref(), Some("output_activate_failed"));
        assert!(rig.stored("m").await.active());
        assert!(rig.saved_active("m"));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A UDP output carrying `epoch_lock`.
    fn epoch_locked_output(id: &str, port: u16) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "active": false, "type": "udp",
            "dest_addr": format!("127.0.0.1:{port}"),
            "egress_pacing": "pcr",
            "epoch_lock": { "egress_offset_ms": 200 },
        }))
        .expect("output fixture")
    }

    impl Rig {
        /// `id`'s stats, once its wire emitter has started: that thread sets
        /// the pacing tier, then registers any `epoch_lock` offset.
        async fn stats_once_emitting(
            &self,
            id: &str,
        ) -> Arc<crate::stats::collector::OutputStatsAccumulator> {
            let runtime = self.fm.get_runtime("f1").expect("f1 runs");
            let stats = runtime.output_handles.read().await.get(id).expect("started").stats.clone();
            let started = tokio::time::timeout(Duration::from_secs(5), async {
                while stats.wire_pacing_tier.get().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(started.is_ok(), "the wire emitter never started");
            tokio::time::sleep(Duration::from_millis(50)).await;
            stats
        }
    }

    /// Flow start strips an `epoch_lock` the flow cannot honour, here for an
    /// input without `passthrough_clock`. Switching the output on must run what
    /// flow start would run, not arm a lock that changes egress timing on air
    /// and goes away at the next restart. The strip is in a clone, so the block
    /// stays in the config.
    #[tokio::test]
    async fn activation_does_not_arm_an_epoch_lock_the_flow_cannot_honour() {
        let rig = rig(27853, vec![epoch_locked_output("o", 27854)], vec![]).await;
        rig.activate("o", true).await.expect("activate_output");
        let stats = rig.stats_once_emitting("o").await;
        assert_eq!(stats.epoch_lock_offset_us.get(), None, "armed against the gate");
        let stored = serde_json::to_value(rig.stored("o").await).expect("serialise");
        assert_eq!(stored["epoch_lock"]["egress_offset_ms"], 200);
        assert_eq!(stored["active"], true);
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// The control for that test: the telemetry it reads does show a lock the
    /// flow can honour.
    #[tokio::test]
    async fn activation_arms_an_epoch_lock_the_flow_can_honour() {
        let rig = rig(27855, vec![epoch_locked_output("o", 27856)], vec![]).await;
        match &mut rig.cfg.write().await.inputs[0].config {
            crate::config::models::InputConfig::Udp(c) => c.passthrough_clock = Some(true),
            _ => panic!("the rig's input is UDP"),
        }
        rig.activate("o", true).await.expect("activate_output");
        let stats = rig.stats_once_emitting("o").await;
        assert_eq!(stats.epoch_lock_offset_us.get(), Some(&200_000));
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// The ack sees only a start the engine refuses. A UDP output binds on its
    /// own task, so a port held outside the config acks success and the task
    /// exits with its handle left behind. Pressing on again retries the start
    /// rather than reading that handle as a running task.
    #[tokio::test]
    async fn a_socket_failure_acks_success_and_a_second_press_retries_the_start() {
        let held = std::net::UdpSocket::bind("127.0.0.1:27857").expect("bind");
        let output: OutputConfig = serde_json::from_value(serde_json::json!({
            "id": "o", "name": "o", "active": false, "type": "udp",
            "dest_addr": "127.0.0.1:27858", "bind_addr": "127.0.0.1:27857",
        }))
        .expect("output fixture");
        let rig = rig(27859, vec![output], vec![]).await;

        rig.activate("o", true).await.expect("the ack does not see the socket");
        assert!(rig.stored("o").await.active());
        let runtime = rig.fm.get_runtime("f1").expect("f1 runs");
        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            while !runtime.output_handles.read().await["o"].handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(exited.is_ok(), "the task should fail its bind and exit");

        drop(held);
        rig.activate("o", true).await.expect("activate_output");
        rig.stats_once_emitting("o").await;
        assert!(!runtime.output_handles.read().await["o"].handle.is_finished());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    #[tokio::test]
    async fn an_unknown_output_is_refused_with_nothing_written() {
        let rig = rig(27836, vec![], vec![]).await;
        let refused = rig.activate("ghost", true).await.expect_err("no such output");
        assert!(refused.message.contains("not found"), "{}", refused.message);
        assert!(!rig.dir.path().join("config.json").exists());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// No running flow lists it: the flag is all there is, and flow start
    /// honours it. An empty hint is fine, since the flow is found from config.
    #[tokio::test]
    async fn with_no_running_flow_only_the_flag_changes() {
        let rig = rig(27837, vec![], vec![udp_output("spare", 27838)]).await;
        let action = serde_json::json!({ "flow_id": "", "output_id": "spare", "active": false });
        rig.command("activate_output", action).await.expect("activate_output");
        assert!(!rig.stored("spare").await.active());
        assert!(!rig.saved_active("spare"));
        assert!(rig.running().await.is_empty());
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// Uniqueness is enforced only among enabled flows, so a disabled flow can
    /// list the id ahead of the flow running it. Both activation and an edit
    /// act on the running one.
    #[tokio::test]
    async fn a_disabled_flow_listing_the_id_first_does_not_hide_the_running_flow() {
        let rig = rig(27839, vec![passive(udp_output("o", 27840))], vec![]).await;
        let disabled: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": "off", "name": "off", "enabled": false, "input_ids": [], "output_ids": ["o"],
        }))
        .expect("flow fixture");
        rig.cfg.write().await.flows.insert(0, disabled);

        rig.activate("o", true).await.expect("activate_output");
        assert_eq!(rig.running().await, ["o"]);

        let token = rig.token_of("o").await;
        let edit = serde_json::json!({ "output_id": "o", "output": udp_output("o", 27841) });
        rig.command("update_output", edit).await.expect("update_output");
        assert_eq!(rig.running().await, ["o"]);
        assert!(token.is_cancelled(), "the running task was left on the old definition");
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// A command with no `active` key parses as true; the id keeps its flag.
    #[tokio::test]
    async fn add_output_on_a_passive_id_keeps_it_passive() {
        let rig = rig(27842, vec![], vec![passive(udp_output("o", 27843))]).await;
        let action = serde_json::json!({
            "flow_id": "f1",
            "output": { "id": "o", "name": "o", "type": "udp", "dest_addr": "127.0.0.1:27844" },
        });
        rig.command("add_output", action).await.expect("add_output");
        assert!(rig.running().await.is_empty());
        let stored = rig.stored("o").await;
        assert!(!stored.active());
        assert_eq!(dest_of(&stored), "127.0.0.1:27844", "the sent definition is stored");
        assert!(rig.cfg.read().await.flows[0].output_ids.iter().any(|id| id == "o"), "attached");
        let _ = rig.fm.destroy_flow("f1").await;
    }

    /// The old task is stopped, not overwritten and left running, and what is
    /// stored is what runs.
    #[tokio::test]
    async fn add_output_on_a_running_id_replaces_it() {
        let rig = rig(27845, vec![udp_output("o", 27846)], vec![]).await;
        let token = rig.token_of("o").await;
        let action = serde_json::json!({ "flow_id": "f1", "output": udp_output("o", 27847) });
        rig.command("add_output", action).await.expect("add_output");
        assert!(token.is_cancelled(), "the old task is still running");
        assert_eq!(rig.running().await, ["o"]);
        assert!(!rig.token_of("o").await.is_cancelled());
        assert_eq!(dest_of(&rig.stored("o").await), "127.0.0.1:27847");
        let _ = rig.fm.destroy_flow("f1").await;
    }

    #[tokio::test]
    async fn add_output_of_a_new_id_takes_the_given_value() {
        let rig = rig(27848, vec![], vec![]).await;
        let off = serde_json::json!({ "flow_id": "f1", "output": passive(udp_output("off", 27849)) });
        rig.command("add_output", off).await.expect("add_output");
        let on = serde_json::json!({ "flow_id": "f1", "output": udp_output("on", 27850) });
        rig.command("add_output", on).await.expect("add_output");
        assert_eq!(rig.running().await, ["on"]);
        assert!(!rig.stored("off").await.active());
        assert!(rig.stored("on").await.active());
        let _ = rig.fm.destroy_flow("f1").await;
    }
}

#[cfg(test)]
mod forced_active_writeback_tests {
    //! #87: the reconciler's forced Take must reach `config.json`.
    //!
    //! When a push deletes the input that is on air, the reconciler moves the
    //! slot to a survivor so the removal is permitted. Before this, nothing
    //! wrote that back, so the persisted config had the *deleted* input flagged
    //! active and every surviving member inactive — a member set with no active
    //! input at all. The flow kept running until its next restart, then came up
    //! with `active_input()` == None, no forwarder matched, and every output
    //! emitted only NULL-PID padding while reporting healthy.
    use super::{apply_forced_active, AppConfig};

    fn config(members: &[(&str, bool)]) -> AppConfig {
        let inputs = members
            .iter()
            .map(|(id, active)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": id, "active": active,
                    "type": "udp", "bind_addr": "0.0.0.0:5000"
                }))
                .expect("input fixture")
            })
            .collect();
        AppConfig {
            inputs,
            flows: vec![
                serde_json::from_value(serde_json::json!({
                    "id": "f1", "name": "f1",
                    "input_ids": members.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                    "output_ids": [],
                }))
                .expect("flow fixture"),
            ],
            ..Default::default()
        }
    }

    fn active_ids(cfg: &AppConfig) -> Vec<&str> {
        cfg.inputs
            .iter()
            .filter(|d| d.active)
            .map(|d| d.id.as_str())
            .collect()
    }

    #[test]
    fn survivor_becomes_the_only_active_member() {
        // A was on air; the push drops it and the reconciler picks B.
        let mut cfg = config(&[("a", true), ("b", false)]);
        apply_forced_active(&mut cfg, "f1", "b");
        assert_eq!(active_ids(&cfg), vec!["b"]);
    }

    #[test]
    fn exactly_one_member_is_active_afterwards() {
        // The pathological shape this fixes: nothing active at all.
        let mut cfg = config(&[("a", false), ("b", false), ("c", false)]);
        apply_forced_active(&mut cfg, "f1", "c");
        assert_eq!(active_ids(&cfg), vec!["c"]);
        // And it is idempotent — a second reconcile must not clear it.
        apply_forced_active(&mut cfg, "f1", "c");
        assert_eq!(active_ids(&cfg), vec!["c"]);
    }

    #[test]
    fn inputs_outside_the_flow_are_untouched() {
        // Inputs are shared entities; only this flow's roster may be rewritten.
        let mut cfg = config(&[("a", true), ("b", false)]);
        let outsider: super::InputDefinition = serde_json::from_value(serde_json::json!({
            "id": "other", "name": "other", "active": true,
            "type": "udp", "bind_addr": "0.0.0.0:5001"
        }))
        .expect("fixture");
        cfg.inputs.push(outsider);
        apply_forced_active(&mut cfg, "f1", "b");
        let mut got = active_ids(&cfg);
        got.sort_unstable();
        assert_eq!(got, vec!["b", "other"]);
    }

    #[test]
    fn unknown_flow_is_a_no_op() {
        let mut cfg = config(&[("a", true), ("b", false)]);
        apply_forced_active(&mut cfg, "nope", "b");
        assert_eq!(active_ids(&cfg), vec!["a"]);
    }
}

/// Order the members the new config keeps by how well each qualifies to take
/// the on-air slot from an input that is being removed, best first.
///
/// The config's own `active` flag leads, because it is authoritative in exactly
/// this branch. [`hold_active_inputs`] pins a flow's activation back to the
/// incumbent — the member that flow itself had flagged on air before the push
/// — only while the incumbent is still a member, and deliberately lets the
/// pushed value stand for a flow that has none, which is precisely the flow
/// whose on-air input this roster drops. An input that flow gains while on
/// air in another flow is not its incumbent, so the flags read here are the
/// push's (up to 0.119.0 such an input was held active over the member the
/// push flagged). Choosing by position instead would put a different source
/// to air than the configuration being applied asks for, and
/// [`input_set_changed`] records that roster order carries no runtime meaning
/// at all, so position is not a tie-break anyone chose.
///
/// Ties keep roster order, and the list is complete rather than a single pick:
/// a candidate can fail to activate (its own addition failed earlier in the
/// same reconcile), and the next one should still get a turn.
fn surviving_active_candidates<'a>(
    new_input_ids: &'a [String],
    input_defs: &[InputDefinition],
    removing: &str,
) -> Vec<&'a str> {
    let mut candidates: Vec<&str> = new_input_ids
        .iter()
        .map(|s| s.as_str())
        .filter(|c| *c != removing)
        .collect();
    // Stable, so equally-qualified candidates stay in roster order.
    candidates.sort_by_key(|c| !input_defs.iter().any(|d| d.id == *c && d.active));
    candidates
}

#[cfg(test)]
mod surviving_active_candidates_tests {
    //! The survivor choice is the one part of the removal retry that is pure,
    //! and it is the part that decides what goes to air — so it is pinned here
    //! rather than left to the live-`FlowManager` harness the rest of the
    //! reconcile still needs.
    use super::{surviving_active_candidates, InputDefinition};

    fn defs(inputs: &[(&str, bool)]) -> Vec<InputDefinition> {
        inputs
            .iter()
            .map(|(id, active)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": id, "active": active,
                    "type": "udp", "bind_addr": "0.0.0.0:5000"
                }))
                .expect("fixture")
            })
            .collect()
    }

    fn roster(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// The failure this ordering exists to prevent: a restore names one input
    /// as the one to be on air while the roster happens to list another first.
    /// Choosing by position puts the wrong source to air, silently.
    #[test]
    fn the_configs_active_flag_outranks_roster_position() {
        let members = roster(&["cam-b", "cam-c"]);
        let cfg = defs(&[("cam-a", false), ("cam-b", false), ("cam-c", true)]);
        assert_eq!(
            surviving_active_candidates(&members, &cfg, "cam-a"),
            vec!["cam-c", "cam-b"],
        );
    }

    /// Nothing flagged — roster order is all that is left, and it must survive
    /// the sort rather than be shuffled by it.
    #[test]
    fn with_nothing_flagged_active_roster_order_stands() {
        let members = roster(&["a", "b", "c"]);
        let cfg = defs(&[("a", false), ("b", false), ("c", false)]);
        assert_eq!(
            surviving_active_candidates(&members, &cfg, "gone"),
            vec!["a", "b", "c"],
        );
    }

    /// An input on its way out is never a candidate to replace itself, however
    /// it is flagged — that would hand the slot straight back and refuse again.
    #[test]
    fn the_departing_input_is_excluded_even_when_flagged_active() {
        let members = roster(&["a", "b"]);
        let cfg = defs(&[("a", true), ("b", false)]);
        assert_eq!(surviving_active_candidates(&members, &cfg, "a"), vec!["b"]);
    }

    /// A roster that keeps nobody offers no survivor, so the caller escalates
    /// to a restart instead of activating something that is not there.
    #[test]
    fn emptying_a_flow_offers_no_survivor() {
        let cfg = defs(&[("a", true)]);
        assert!(surviving_active_candidates(&[], &cfg, "a").is_empty());
    }

    /// Every survivor is offered, not just the best one: the front-runner can
    /// fail to activate because its own addition failed earlier in the same
    /// reconcile, and the next one still has to get a turn.
    #[test]
    fn every_survivor_is_offered_not_just_the_front_runner() {
        let members = roster(&["a", "b", "c"]);
        let cfg = defs(&[("a", false), ("b", true), ("c", false)]);
        assert_eq!(
            surviving_active_candidates(&members, &cfg, "gone"),
            vec!["b", "a", "c"],
        );
    }
}

/// Write a reconciler-forced Take into the config's `active` flags.
///
/// Mirrors what `activate_input` does: within the flow's member set, exactly
/// one input is active. Scoped to `flow.input_ids` so a shared input entity
/// referenced by another flow is not disturbed.
fn apply_forced_active(cfg: &mut AppConfig, flow_id: &str, survivor: &str) {
    let Some(flow) = cfg.flows.iter().find(|f| f.id == flow_id) else {
        return;
    };
    let members = flow.input_ids.clone();
    for def in cfg.inputs.iter_mut() {
        if members.contains(&def.id) {
            def.active = def.id == survivor;
        }
    }
    tracing::info!(
        "Config diff: recorded forced Take on flow '{flow_id}' — input '{survivor}' is now \
         active in config, matching what the reconciler put on air"
    );
}

/// What `diff_inputs` did that the caller must persist.
///
/// `unreconciled` is the pre-existing return: inputs the engine refused to
/// surrender, which escalate to a full flow restart.
///
/// `forced_active` is the half that used to be dropped on the floor. When a
/// push deletes the input that is on air, the reconciler hands the slot to a
/// survivor so `remove_input` will let go. That Take is real and it is on air —
/// but unlike `activate_input` nothing wrote it back into `cfg.inputs[].active`,
/// so `config.json` stopped tracking the runtime. The next restart of that flow
/// then resolved a member set in which **no member is active**,
/// `ResolvedFlow::active_input()` returned `None`, no per-input forwarder
/// matched, and every output emitted only the 250 ms NULL-PID keepalive while
/// the flow reported running: latent black output on a flow that looked healthy
/// when it was edited (issue #87).
///
/// `refused_adds` are the inputs the new member set adds that the engine
/// refused to take on for a reason a restart would refuse too
/// ([`RefusedAdd::CODES`], from [`FlowRuntime::add_input`]'s
/// `InputMembershipError`): a Switch leg on another clock than the program it
/// would play in, `pid_bus_master_clock_mismatch`, which the same check
/// refuses the whole flow for at its start, and `input_resource_critical`,
/// while flow starts are gated. The caller leaves each out of the flow it
/// saves, and of any restart, and fails the command with the engine's code
/// once the rest of the edit is applied and saved; [`refused_adds_error`].
/// They used to be saved as members and the command acked: the flow ran
/// without them and was refused at its next start. Any other failure keeps
/// the Warning every add failure had, the input left in the saved flow for
/// its next start to bring. An input the running plan reads as a Hitless leg
/// is no longer refused at all: the engine starts it and the slot takes it
/// in place. Up to 0.119.0 it was refused `hitless_leg_change_requires_restart`
/// and came here as such a failure, so a saved member the plan read as a leg
/// stayed stopped, the slot unprotected, until the flow restarted (edge#247).
#[derive(Debug, Default)]
struct InputDiffOutcome {
    unreconciled: Vec<String>,
    forced_active: Option<String>,
    refused_adds: Vec<RefusedAdd>,
}

/// An input the engine refused to add to a running flow, with its code.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefusedAdd {
    flow_id: String,
    input_id: String,
    code: &'static str,
    message: String,
}

impl RefusedAdd {
    /// The `InputMembershipError` codes of an add refused as the flow's
    /// restart would refuse it.
    const CODES: [&'static str; 2] = ["pid_bus_master_clock_mismatch", "input_resource_critical"];

    /// Leave the refused inputs out of `flow`'s members.
    fn leave_out(refused: &[RefusedAdd], flow: &mut FlowConfig) {
        flow.input_ids
            .retain(|id| !refused.iter().any(|r| r.flow_id == flow.id && r.input_id == *id));
    }
}

/// The command's answer when the engine refused inputs an edit added: the
/// first refusal's code on `command_ack.error_code`, every refusal's message,
/// and what became of the edit — applied and saved, those inputs left out of
/// their flows, so the node's `config.json` holds what is running.
fn refused_adds_error(refused: &[RefusedAdd]) -> CommandError {
    let each: Vec<String> = refused.iter().map(|r| r.message.clone()).collect();
    let left_out: Vec<String> =
        refused.iter().map(|r| format!("'{}' from flow '{}'", r.input_id, r.flow_id)).collect();
    CommandError::with_code(
        format!(
            "{}. The rest of the change was applied and saved, leaving out input {}",
            each.join("; "),
            left_out.join(", input ")
        ),
        refused[0].code,
    )
}

/// An addition a whole-config push holds back while another running flow
/// still holds what it needs: an input of its id, or one binding an address
/// it binds ([`FlowManager::input_held_elsewhere`]). [`drain_held_back`]
/// makes it once that flow has let go (edge#244).
#[derive(Debug, Clone)]
struct HeldAdd {
    /// The flow gaining the input.
    flow_id: String,
    /// The input as the push defines it.
    def: InputDefinition,
    /// A new definition of a member, the old one already out
    /// ([`replace_edited_inputs`]), not an addition to the roster.
    swap: bool,
    /// Who held what it needs, when last asked.
    holder: crate::engine::manager::InputHolder,
    /// It may bind the address of the input on air its own flow takes off
    /// air: made once that flow's [`WaitingTake`] is done. It was deferred
    /// while the take waited, having met an address bound or binding that
    /// input's address (deferred without a try, the member the take is to put
    /// on air among them), or it is an input another flow still runs, moved
    /// here onto that address. Where it is the member the take waits for,
    /// the flow waits on itself, and [`settle_held_back`] rebuilds the flow
    /// with it on air, ahead of any cycle between flows.
    after_take: bool,
}

/// The removal of a running flow's input on air, waiting while the member to
/// go on air in its place (`candidates`' first) is a [`HeldAdd`] of the flow:
/// held for another flow, or binding the address of the input on air.
#[derive(Debug, Clone)]
struct WaitingTake {
    flow_id: String,
    on_air: String,
    /// [`surviving_active_candidates`], in order.
    candidates: Vec<String>,
}

/// Which start of a flow a whole-config push holds back, for its failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartKind {
    /// A flow new in the push.
    New,
    /// A flow the push turns on.
    Enabled,
    /// A flow restarted for its change ([`flow_fields_requiring_restart`],
    /// a Hitless leg, an edit that cannot be swapped in place).
    Restart,
    /// A flow rebuilt from the push ([`rebuild_flow`]).
    Rebuild,
}

/// A flow start a whole-config push holds back while another running flow
/// holds an input the flow runs, or while an input its assembly reads of
/// another flow is still to be added or started ([`start_waits`]).
struct HeldStart {
    resolved: ResolvedFlow,
    kind: StartKind,
}

/// What a whole-config push holds back while another running flow holds what
/// it needs (edge#244), and within one flow while the member to go on air in
/// place of its input on air binds that input's address. A push that moves
/// no input, and no address an input binds, from one running flow to another
/// holds nothing back for another flow (validation holds each id to one
/// enabled flow and each address to one input), but a flow whose input on
/// air goes for a member on its address still waits on itself
/// ([`HeldAdd::after_take`]).
#[derive(Default)]
struct HeldBack {
    adds: Vec<HeldAdd>,
    takes: Vec<WaitingTake>,
    starts: Vec<HeldStart>,
}

impl HeldBack {
    /// Forget what was held back for `flow_id`, which is being destroyed: its
    /// start from the pushed config brings every input it lists.
    fn purge(&mut self, flow_id: &str) {
        self.adds.retain(|add| add.flow_id != flow_id);
        self.takes.retain(|take| take.flow_id != flow_id);
        self.starts.retain(|start| start.resolved.config.id != flow_id);
    }

    /// The flow that holds back the addition or the start of `input_id`.
    fn pending(&self, input_id: &str) -> Option<&str> {
        self.adds
            .iter()
            .find(|add| add.def.id == input_id)
            .map(|add| add.flow_id.as_str())
            .or_else(|| {
                self.starts
                    .iter()
                    .find(|start| start.resolved.inputs.iter().any(|d| d.id == input_id))
                    .map(|start| start.resolved.config.id.as_str())
            })
    }
}

/// Why the start of `resolved` waits, if it does: the input it waits for and
/// who holds it. It waits while another running flow holds one of its inputs
/// (an input of the id, or one binding its address), and while an input its
/// assembly reads of another flow is held back there ([`HeldBack::pending`]):
/// an assembly resolves an Essence slot and samples its PCR source at its
/// start alone, so it starts once its host runs the input.
async fn start_waits(
    flow_manager: &FlowManager,
    held: &HeldBack,
    resolved: &ResolvedFlow,
) -> Option<(String, crate::engine::manager::InputHolder)> {
    let flow_id = resolved.config.id.as_str();
    for def in &resolved.inputs {
        if let Some(holder) = flow_manager.input_held_elsewhere(flow_id, def).await {
            return Some((def.id.clone(), holder));
        }
    }
    let assembly = resolved.config.assembly.as_ref()?;
    for read in assembly.input_ids() {
        if resolved.inputs.iter().any(|d| d.id == read) {
            continue;
        }
        if let Some(host) = held.pending(read) {
            let holder = crate::engine::manager::InputHolder {
                flow_id: host.to_string(),
                input_id: read.to_string(),
            };
            return Some((read.to_string(), holder));
        }
    }
    None
}

/// Start `resolved`, a whole-config push's `kind` of start, and register its
/// WebRTC channels. A failure is logged; a rebuild's raises a Critical, the
/// flow being off air.
async fn start_now(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    resolved: ResolvedFlow,
    kind: StartKind,
) {
    let id = resolved.config.id.clone();
    match flow_manager.create_flow(resolved).await {
        Ok(_runtime) => {
            #[cfg(feature = "webrtc")]
            register_whip_if_needed(webrtc_sessions, &_runtime);
            #[cfg(feature = "webrtc")]
            register_whep_if_needed(webrtc_sessions, &_runtime);
        }
        Err(e) => match kind {
            StartKind::New => tracing::warn!("Failed to start new flow '{id}': {e}"),
            StartKind::Enabled => tracing::warn!("Failed to start flow '{id}': {e}"),
            StartKind::Restart => tracing::warn!("Failed to restart flow '{id}': {e}"),
            // This push still persists and still acks success, so a line in
            // the journal is not enough: the flow is off air and only an
            // event says so.
            StartKind::Rebuild => {
                tracing::error!("Config diff: flow '{id}' failed to restart after its rebuild: {e}");
                flow_manager.event_sender().emit_flow(
                    EventSeverity::Critical,
                    category::FLOW,
                    format!(
                        "Flow '{id}' was stopped to apply a configuration change and could not be \
                         restarted: {e}"
                    ),
                    &id,
                );
            }
        },
    }
    #[cfg(not(feature = "webrtc"))]
    let _ = webrtc_sessions;
}

/// Start `resolved`, or hold its start back while it waits ([`start_waits`])
/// for [`drain_held_back`] to make. A flow restarted so stays off air from
/// its stop at its turn until the flow holding what it needs has let it go.
async fn start_or_hold(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    held: &mut HeldBack,
    resolved: ResolvedFlow,
    kind: StartKind,
) {
    if let Some((input_id, holder)) = start_waits(flow_manager, held, &resolved).await {
        tracing::info!(
            "Config diff: flow '{}' waits to start until flow '{}' lets its input '{}' go \
             (for input '{input_id}')",
            resolved.config.id,
            holder.flow_id,
            holder.input_id,
        );
        held.starts.push(HeldStart { resolved, kind });
        return;
    }
    start_now(flow_manager, webrtc_sessions, resolved, kind).await;
}

/// Rebuild running flow `flow` from the pushed config, without the inputs the
/// engine refused to add: the one rebuild of a whole-config push's reconcile,
/// for a flow it could not reconcile in place, a flow whose take cannot be
/// done once its new input is let go ([`drain_held_back`]), and the flow
/// [`settle_held_back`] rebuilds to end a cycle or a wait on itself. A
/// restart the configs ask for (`flow_fields_requiring_restart`, a Hitless
/// leg, an edit that cannot be swapped) is the flow's turn's own, destroyed
/// and then resolved as before.
///
/// Resolved BEFORE the flow is destroyed. A config push touches every flow
/// and cannot abort on one of them, so a rebuild that was never going to
/// resolve has to leave the flow running rather than take it off air on the
/// way to finding that out. Without the inputs the engine refused to add, as
/// it is saved: its start would refuse them too, and the whole flow with them.
///
/// `on_air` is the member a [`WaitingTake`] the rebuild ends was to put on
/// air: the flow starts with it on air, and it alone, whatever the push
/// flags (a push may flag none, and the flow would start with nothing on
/// air), and it is returned for the caller to record in the saved config
/// ([`apply_forced_active`]), as a take put on air is. `None` where the
/// flow did not resolve, or the member is not among those it starts with.
/// [`settle_held_back`] passes none for an assembled flow ([`is_assembled`]),
/// whose `active` flags place no more than its pointer.
async fn rebuild_flow(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    new_config: &AppConfig,
    flow: &FlowConfig,
    refused_adds: &[RefusedAdd],
    on_air: Option<&str>,
    held: &mut HeldBack,
) -> Option<String> {
    let id = flow.id.as_str();
    let mut rebuilt = flow.clone();
    RefusedAdd::leave_out(refused_adds, &mut rebuilt);
    match new_config.resolve_flow(&rebuilt) {
        Ok(mut resolved) => {
            let on_air = on_air.filter(|member| resolved.inputs.iter().any(|d| d.id == *member));
            if let Some(member) = on_air {
                for def in &mut resolved.inputs {
                    def.active = def.id == member;
                }
            }
            let _ = flow_manager.destroy_flow(id).await;
            held.purge(id);
            start_or_hold(flow_manager, webrtc_sessions, held, resolved, StartKind::Rebuild).await;
            on_air.map(str::to_string)
        }
        Err(e) => {
            tracing::error!(
                "Config diff: flow '{id}' could not be resolved for restart: {e} — left running on its previous configuration"
            );
            flow_manager.event_sender().emit_flow(
                EventSeverity::Critical,
                category::FLOW,
                format!(
                    "Flow '{id}' is still running the inputs and outputs the pushed configuration \
                     replaced, and that configuration could not be resolved to restart it: {e}"
                ),
                id,
            );
            None
        }
    }
}

/// Make a [`HeldAdd`] whose holder has let go: add the input, or start the
/// member's new definition, with the retry an addition deferred for a bind
/// failure gets. An addition refused as a restart would refuse it joins
/// `refused_adds`; any other failure raises the Warning [`reconcile_inputs`]
/// and [`replace_edited_inputs`] raise for it.
async fn make_held_add(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    add: &HeldAdd,
    refused_adds: &mut Vec<RefusedAdd>,
) {
    let (id, flow_id) = (add.def.id.as_str(), add.flow_id.as_str());
    tracing::info!(
        "Config diff: flow '{}' let input '{}' go — now {} input '{id}' on flow '{flow_id}'",
        add.holder.flow_id,
        add.holder.input_id,
        if add.swap { "applying the edited definition of" } else { "adding" },
    );
    let failed = match add_one(flow_manager, flow_id, &add.def, webrtc_sessions).await {
        AddResult::Added => None,
        AddResult::Refused(refusal) => {
            refused_adds.push(refusal);
            None
        }
        AddResult::Failed(e) => Some(e.to_string()),
        AddResult::Deferred => {
            match retry_until_bound(flow_manager, flow_id, &add.def, webrtc_sessions).await {
                None => None,
                Some(RetryFailure::Refused {
                    code: Some("input_already_member"),
                    ..
                }) => None,
                Some(failure) => Some(failure.message().to_string()),
            }
        }
    };
    let Some(message) = failed else {
        return;
    };
    let text = if add.swap {
        format!(
            "Input '{id}' could not restart with its new settings and has been dropped from the \
             running flow: {message}"
        )
    } else {
        format!(
            "Input '{id}' could not start and has been dropped from the running flow '{flow_id}', \
             which the saved configuration still lists it in: {message}"
        )
    };
    flow_manager.event_sender().emit_input(EventSeverity::Warning, category::FLOW, text, id);
}

/// Make what a whole-config push held back whose holder has let go, round
/// after round until a round makes nothing: the additions (and swaps), then
/// the takes whose member to go on air is no longer held back, then the
/// starts no longer waiting. Called after every flow's turn, so a flow's own
/// order is kept: what a flow holds back exists only once its turn has run.
///
/// A take put on air joins `forced_actives`, as the turn's own does; a take
/// that cannot be done rebuilds its flow ([`rebuild_flow`]).
async fn drain_held_back(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    new_config: &AppConfig,
    held: &mut HeldBack,
    forced_actives: &mut Vec<(String, String)>,
    refused_adds: &mut Vec<RefusedAdd>,
) {
    loop {
        let mut progress = false;

        let mut at = 0;
        while at < held.adds.len() {
            let flow_id = held.adds[at].flow_id.clone();
            // Its flow has gone; its next start brings the input.
            if !flow_manager.is_running(&flow_id) {
                held.adds.remove(at);
                progress = true;
                continue;
            }
            if held.adds[at].after_take && held.takes.iter().any(|take| take.flow_id == flow_id) {
                at += 1;
                continue;
            }
            if let Some(holder) = flow_manager.input_held_elsewhere(&flow_id, &held.adds[at].def).await {
                held.adds[at].holder = holder;
                at += 1;
                continue;
            }
            let add = held.adds.remove(at);
            progress = true;
            make_held_add(flow_manager, webrtc_sessions, &add, refused_adds).await;
        }

        let mut at = 0;
        while at < held.takes.len() {
            let take = &held.takes[at];
            let first_held = take.candidates.first().is_some_and(|first| {
                held.adds.iter().any(|add| add.flow_id == take.flow_id && add.def.id == *first)
            });
            if first_held {
                at += 1;
                continue;
            }
            let take = held.takes.remove(at);
            progress = true;
            let candidates: Vec<&str> = take.candidates.iter().map(String::as_str).collect();
            let why = match hand_air_over(flow_manager, &take.flow_id, &take.on_air, &candidates).await {
                Ok(Some(survivor)) => {
                    forced_actives.push((take.flow_id.clone(), survivor));
                    continue;
                }
                Ok(None) => "no member it keeps could go on air".to_string(),
                Err(e) => e.to_string(),
            };
            tracing::warn!(
                "Config diff: flow '{}' restarting — could not take its input '{}' off air: {why}",
                take.flow_id,
                take.on_air,
            );
            if let Some(flow) = new_config.flows.iter().find(|f| f.id == take.flow_id) {
                rebuild_flow(
                    flow_manager,
                    webrtc_sessions,
                    new_config,
                    flow,
                    refused_adds,
                    None,
                    held,
                )
                .await;
            }
        }

        let mut at = 0;
        while at < held.starts.len() {
            if start_waits(flow_manager, held, &held.starts[at].resolved).await.is_some() {
                at += 1;
                continue;
            }
            let start = held.starts.remove(at);
            progress = true;
            start_now(flow_manager, webrtc_sessions, start.resolved, start.kind).await;
        }

        if !progress {
            break;
        }
    }
}

/// End a whole-config push's reconcile: drain what is held back
/// ([`drain_held_back`]), and while a take still waits, a flow waits on
/// itself (its take on a member that binds the address of the input on air
/// it takes off, [`HeldAdd::after_take`]) or flows wait on each other in a
/// cycle (each to take on air the input on air in the next), so rebuild one
/// of them from the pushed config ([`rebuild_flow`]), with the member its
/// take waits for on air, recorded in `forced_actives` as a take put on air
/// is, and drain again: the wait is ended by a rebuild, never by putting on
/// air another member than the take's. An assembled flow ([`is_assembled`]),
/// whose `active` flags place no more than its pointer, is rebuilt on the
/// push's flags, as before the rule.
///
/// A flow waiting on itself is rebuilt first, the first of them in
/// `start_order`: nothing but its rebuild ends its wait, and a flow waiting
/// on it, as for the input on air it lets go, then takes that on in place,
/// with no rebuild. Only once none is left is the flow first in
/// `start_order` of those still waiting rebuilt, to end a cycle. Taken in
/// start order alone, a flow waiting on such a flow was rebuilt too.
///
/// What is left then waits on a flow that could not let go (its rebuild
/// could not be resolved, which raised a Critical): each addition is left
/// not running, which the saved config still lists, with a Warning
/// `input_held_by_another_flow`, and each start is made anyway, with that
/// Warning where another flow still holds one of its inputs.
async fn settle_held_back(
    flow_manager: &Arc<FlowManager>,
    webrtc_sessions: &WebrtcRegistry,
    new_config: &AppConfig,
    start_order: &[&str],
    held: &mut HeldBack,
    forced_actives: &mut Vec<(String, String)>,
    refused_adds: &mut Vec<RefusedAdd>,
) {
    loop {
        drain_held_back(flow_manager, webrtc_sessions, new_config, held, forced_actives, refused_adds)
            .await;
        let in_start_order = |take: &&WaitingTake| {
            start_order.iter().position(|id| *id == take.flow_id).unwrap_or(usize::MAX)
        };
        let waits_on_itself = |take: &&WaitingTake| {
            take.candidates.first().is_some_and(|first| {
                held.adds.iter().any(|add| {
                    add.after_take && add.flow_id == take.flow_id && add.def.id == *first
                })
            })
        };
        let Some((flow_id, going, candidates, itself)) = held
            .takes
            .iter()
            .filter(waits_on_itself)
            .min_by_key(in_start_order)
            .map(|take| (take, true))
            .or_else(|| {
                held.takes
                    .iter()
                    .min_by_key(in_start_order)
                    .map(|take| (take, false))
            })
            .map(|(take, itself)| {
                (
                    take.flow_id.clone(),
                    take.on_air.clone(),
                    take.candidates.clone(),
                    itself,
                )
            })
        else {
            break;
        };
        held.takes.retain(|take| take.flow_id != flow_id);
        // Flow starts gated since the flow's turn: its rebuild would be
        // refused and leave it down. The input on air is handed to another
        // member that runs instead, and the addition it waited for, made
        // once the take is done, is refused `input_resource_critical`, as at
        // a turn taken while gated. With no other member to hand it to, the
        // flow is rebuilt, as before the rule.
        if itself && flow_manager.flow_starts_gated() {
            let others: Vec<&str> = candidates.iter().skip(1).map(String::as_str).collect();
            match hand_air_over(flow_manager, &flow_id, &going, &others).await {
                Ok(Some(survivor)) => {
                    forced_actives.push((flow_id, survivor));
                    continue;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    "Config diff: flow '{flow_id}' could not take its input '{going}' off air \
                     while flow starts are gated: {e}"
                ),
            }
        }
        let Some(flow) = new_config.flows.iter().find(|f| f.id == flow_id) else {
            continue;
        };
        let on_air = candidates.first().cloned().filter(|_| !is_assembled(flow));
        tracing::warn!(
            "Config diff: a take of an input on air waits on what waits on it — rebuilding flow \
             '{flow_id}' from the pushed configuration, with {on_air:?} on air"
        );
        if let Some(member) = rebuild_flow(
            flow_manager,
            webrtc_sessions,
            new_config,
            flow,
            refused_adds,
            on_air.as_deref(),
            held,
        )
        .await
        {
            forced_actives.push((flow_id, member));
        }
    }

    let held_by_another_flow = |flow_id: &str, input_id: &str, holder: &crate::engine::manager::InputHolder, what: String| {
        tracing::warn!("{what}");
        flow_manager.event_sender().send(Event {
            severity: EventSeverity::Warning,
            category: category::FLOW.to_string(),
            message: what,
            details: Some(serde_json::json!({
                "error_code": "input_held_by_another_flow",
                "flow_id": flow_id,
                "input_id": input_id,
                "holder_flow_id": holder.flow_id,
                "holder_input_id": holder.input_id,
            })),
            flow_id: Some(flow_id.to_string()),
            input_id: Some(input_id.to_string()),
            output_id: None,
        });
    };
    for add in std::mem::take(&mut held.adds) {
        let (id, flow_id) = (add.def.id.as_str(), add.flow_id.as_str());
        held_by_another_flow(
            flow_id,
            id,
            &add.holder,
            format!(
                "Input '{id}' is not running on flow '{flow_id}', which the saved configuration \
                 lists it in: flow '{}' still holds its input '{}'",
                add.holder.flow_id, add.holder.input_id
            ),
        );
    }
    for start in std::mem::take(&mut held.starts) {
        if let Some((input_id, holder)) = start_waits(flow_manager, held, &start.resolved).await {
            let flow_id = start.resolved.config.id.as_str();
            held_by_another_flow(
                flow_id,
                &input_id,
                &holder,
                format!(
                    "Flow '{flow_id}' was started with input '{input_id}' while flow '{}' still \
                     holds its input '{}'",
                    holder.flow_id, holder.input_id
                ),
            );
        }
        start_now(flow_manager, webrtc_sessions, start.resolved, start.kind).await;
    }
}

/// Reconcile a running flow's input roster against the new config, and report
/// the ids that could not be reconciled.
///
/// **Additions run before removals.** They used to run after, which made a
/// 1→1 replacement impossible to satisfy: the outgoing input was still the
/// flow's only member and therefore still the active one, and
/// [`FlowRuntime::remove_input`] refuses to pull the input that is on air.
/// The removal was attempted, refused, and the refusal discarded — so the
/// deleted input kept feeding every output while the persisted config, the
/// deployment record and the manager UI all showed the replacement. Adding
/// first means a replacement always has a survivor to hand the slot to.
///
/// Returns the ids still running that the new config does not contain, and
/// stops at the first one — the same contract, and the same reason, as
/// [`replace_edited_inputs`]. A non-empty result means **the runtime no longer
/// matches its configuration** and the caller should escalate to a flow restart
/// rather than persist a config the engine did not adopt.
///
/// An *addition* that fails is left out of the ids returned, again matching
/// [`replace_edited_inputs`]: a restart would hit the identical failure having
/// interrupted the on-air input to get there. One the engine refuses as a
/// restart would ([`RefusedAdd::CODES`]) is returned in
/// [`InputDiffOutcome::refused_adds`], for the caller to leave out of the flow
/// it saves and fail the command with that code; any other failure is reported
/// as an operator-visible event, the input left in the saved flow. The one case
/// where that costs something is a swap onto an address the outgoing input
/// still holds — additions run first, so the incoming listener meets a bound
/// port — which is why the event says so rather than the flow quietly running
/// one input short.
///
/// The `update_flow` route's reconcile: [`reconcile_inputs`] holding nothing
/// back.
async fn diff_inputs(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    new_input_ids: &[String],
    input_defs: &[InputDefinition],
    webrtc_sessions: &WebrtcRegistry,
) -> InputDiffOutcome {
    reconcile_inputs(flow_manager, flow_id, new_input_ids, input_defs, webrtc_sessions, None, false)
        .await
        .0
}

/// [`diff_inputs`], and for a whole-config push (`hold` is `Some`) what it
/// held back for another flow to let go of (edge#244).
///
/// With `hold` set, an addition another running flow still holds — an input
/// of its id, or one binding an address it binds
/// ([`FlowManager::input_held_elsewhere`]) — is not made: it is returned as a
/// [`HeldAdd`] for [`drain_held_back`] to make once that flow lets it go. And
/// the removal of the input on air waits, as a [`WaitingTake`], while the
/// member the push puts on air in its place ([`surviving_active_candidates`]'
/// first) is held back so, or binds the address of the input on air (it
/// binds only once that is off air); the other removals run meanwhile.
/// An addition binding an address the input on air the new roster drops
/// binds ([`config::validation::inputs_share_a_bind`], as validation judges
/// two inputs of one config) is deferred without a try, as if it had met
/// that address bound: added at once, it would meet it bound and raise a
/// Critical `port_conflict`. Such an addition, and any addition that meets
/// its address bound, is retried once the removals have run, or, while a
/// take waits, held back until the take, the input on air being what can
/// hold its address; and so is a held addition binding the address of the
/// input on air ([`HeldAdd::after_take`]). Where that is the member to go on
/// air, it and the take wait on each other, and [`settle_held_back`]
/// rebuilds the flow with that member on air, rather than another member
/// going on air in its place. Not on an `assembled` flow
/// ([`is_assembled`]), whose input on air is no more than its active
/// pointer: there an addition is tried at once and the pointer moved, as
/// before the rule. `hold` names the members whose new definitions
/// [`replace_edited_inputs`] held back, which are not added here.
///
/// With `hold` `None` this is [`diff_inputs`] exactly. With it set, where no
/// other flow holds anything the flow needs and no addition binds the
/// address of an input on air the new roster drops, it asks of the engine
/// what [`diff_inputs`] asks.
///
/// [`config::validation::inputs_share_a_bind`]: crate::config::validation::inputs_share_a_bind
async fn reconcile_inputs(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    new_input_ids: &[String],
    input_defs: &[InputDefinition],
    webrtc_sessions: &WebrtcRegistry,
    hold: Option<&std::collections::HashSet<String>>,
    assembled: bool,
) -> (InputDiffOutcome, Vec<HeldAdd>, Option<WaitingTake>) {
    use std::collections::HashSet;

    // A flow that is mid-teardown is neither running nor absent. Without this
    // check `running_input_ids` returns None, `unwrap_or_default()` fabricates an
    // empty running set, every add fails "Flow is not running" and is swallowed,
    // the removal loop iterates nothing, `unreconciled` comes back empty so no
    // escalation fires — and the push persists and acks success on a runtime that
    // adopted none of it (#88). Report it as unreconciled instead: the caller's
    // escalation destroys and rebuilds the flow from the new config, which is the
    // correct outcome and the only one that actually applies the operator's edit.
    let Some(running) = flow_manager.running_input_ids(flow_id).await else {
        let why = if flow_manager.is_stopping(flow_id) {
            "mid-teardown"
        } else {
            "not in the registry"
        };
        tracing::warn!(
            "Config diff: flow '{flow_id}' is {why} — deferring its input reconcile to a full \
             restart rather than diffing against a flow that is not there"
        );
        let outcome = InputDiffOutcome {
            unreconciled: new_input_ids.to_vec(),
            forced_active: None,
            refused_adds: Vec::new(),
        };
        return (outcome, Vec::new(), None);
    };
    let running_set: HashSet<&str> = running.iter().map(|s| s.as_str()).collect();
    let new_set: HashSet<&str> = new_input_ids.iter().map(|s| s.as_str()).collect();

    tracing::info!(
        "Flow '{flow_id}' input reconcile: running={:?} -> new={:?}",
        running,
        new_input_ids,
    );

    // Adds that failed to bind, or bind the address of the input on air going
    // and were not tried. Retried once after the removal loop has freed the
    // addresses the outgoing inputs were holding — see the bind-failure arm.
    let mut deferred_adds: Vec<&str> = Vec::new();
    // Adds the engine refused with a code of its own; see `InputDiffOutcome`.
    let mut refused_adds: Vec<RefusedAdd> = Vec::new();
    // Adds another running flow still holds what they need of.
    let mut held: Vec<HeldAdd> = Vec::new();
    // The input on air, where the new roster drops it: it holds its address
    // until its take is done. Not on an assembled flow, where it is no more
    // than the active pointer: an addition there is tried at once, and the
    // pointer moved to a member that runs, with no rebuild. Nor while flow
    // starts are gated: the flow could not be rebuilt, so an addition is
    // tried at once and refused `input_resource_critical`, the flow left on
    // a member that runs.
    let on_air_going = match (hold, flow_manager.get_runtime(flow_id)) {
        (Some(_), Some(runtime)) if !assembled && !flow_manager.flow_starts_gated() => {
            let on_air = runtime.active_input_tx.borrow().clone();
            let live = runtime.live_inputs.read().await;
            live.iter()
                .find(|d| d.id == on_air && !new_set.contains(d.id.as_str()))
                .cloned()
        }
        _ => None,
    };
    // Whether `def` binds the address of the input on air going: it can bind
    // only once that is off air.
    let binds_where_on_air = |def: &InputDefinition| {
        on_air_going
            .as_ref()
            .is_some_and(|going| crate::config::validation::inputs_share_a_bind(going, def))
    };

    // Add newly referenced inputs FIRST — see the note on this function.
    for &id in &new_set {
        if running_set.contains(id) || hold.is_some_and(|swaps| swaps.contains(id)) {
            continue;
        }
        let Some(input_def) = input_defs.iter().find(|d| d.id == id) else {
            tracing::warn!(
                "Config diff: input '{id}' referenced by flow '{flow_id}' but not found in top-level inputs"
            );
            // Same reasoning as the bind-failure arm below: the config on disk
            // will claim this input is a member and the runtime will not have
            // it, so the operator has to be told rather than left to notice.
            flow_manager.event_sender().emit_input(
                EventSeverity::Warning,
                category::FLOW,
                format!(
                    "Input '{id}' is referenced by flow '{flow_id}' but is not defined on this \
                     node — the flow is running without it"
                ),
                id,
            );
            continue;
        };
        if hold.is_some()
            && let Some(holder) = flow_manager.input_held_elsewhere(flow_id, input_def).await
        {
            tracing::info!(
                "Config diff: input '{id}' waits to be added to flow '{flow_id}' until flow '{}' \
                 lets its input '{}' go",
                holder.flow_id,
                holder.input_id,
            );
            // An input moved here and onto the address of the input on air
            // can bind only once that is off air.
            held.push(HeldAdd {
                flow_id: flow_id.to_string(),
                def: input_def.clone(),
                swap: false,
                holder,
                after_take: binds_where_on_air(input_def),
            });
            continue;
        }
        // It binds the address of the input on air going, which that input
        // lets go only once something else is on air: tried now, it would
        // meet the address bound and raise a Critical `port_conflict` for
        // nothing. Deferred without a try, as if it had met it, for the take
        // below to wait on or the retry after it.
        if binds_where_on_air(input_def) {
            tracing::info!(
                "Config diff: input '{id}' binds an address of input '{}', on air on flow \
                 '{flow_id}' and being removed — adding it once that is off air",
                on_air_going.as_ref().map_or("", |going| going.id.as_str()),
            );
            deferred_adds.push(id);
            continue;
        }
        match add_one(flow_manager, flow_id, input_def, webrtc_sessions).await {
            AddResult::Added => {}
            // Refused as a restart would refuse it: the engine has raised its
            // events, and the caller leaves the input out of what it saves.
            AddResult::Refused(refusal) => refused_adds.push(refusal),
            AddResult::Failed(e) => {
                flow_manager.event_sender().emit_input(
                    EventSeverity::Warning,
                    category::FLOW,
                    format!(
                        "Input '{id}' could not be added to flow '{flow_id}' and is not running \
                         even though the saved configuration lists it: {e}"
                    ),
                    id,
                );
            }
            // Defer rather than give up. Additions run before removals (#84: a
            // 1->1 replacement is unsatisfiable the other way round, because the
            // outgoing input is still the flow's only member and therefore still
            // the active one, so `remove_input` refuses). But add-first means a
            // same-address swap has the incoming listener meeting a port the
            // outgoing input still holds — a purely transient collision that
            // exists only because of the ordering, which no validation can see
            // because the two inputs live in different config snapshots (#90).
            //
            // The removals below free that address. Retrying afterwards fixes
            // the swap without reordering the general case and without
            // escalating to a restart. If it still fails then, it was not the
            // ordering, and the retry reports it exactly as this arm used to.
            AddResult::Deferred => deferred_adds.push(id),
        }
    }

    // Now remove what the new config dropped.
    let mut unreconciled: Vec<String> = Vec::new();
    // The last survivor the reconciler put on air, if any — returned so the
    // caller can write it into `cfg.inputs[].active` before persisting.
    let mut forced_active: Option<String> = None;
    // The removal of the input on air, waiting for its replacement.
    let mut waiting: Option<WaitingTake> = None;
    for id in running_set.iter().copied() {
        if new_set.contains(id) {
            continue;
        }
        tracing::info!(
            "Config diff: removing input '{id}' from flow '{flow_id}' (running, not in new config)"
        );
        let mut err = match flow_manager.remove_input(flow_id, id).await {
            Ok(()) => continue,
            Err(e) => e,
        };

        // The engine refuses to pull the input that is on air. That refusal is
        // right, and for a replacement it is also precisely what the operator
        // asked for — so move the slot onto a member the new config keeps and
        // ask again. Only this one code is retried: an assembly reference or a
        // hitless leg genuinely needs a restart, and a retry would just be
        // refused twice for the same reason.
        let active_conflict = err
            .downcast_ref::<crate::engine::flow::InputMembershipError>()
            .is_some_and(|m| m.code == "active_input_in_use");
        if active_conflict {
            let candidates = surviving_active_candidates(new_input_ids, input_defs, id);
            // The member to go on air is still held elsewhere: wait for it,
            // and carry on with the other removals, which another flow may be
            // waiting on in its turn. So too where it binds the address of
            // the input on air (deferred above, not tried): it binds only
            // once that is off air, which it is only once something else is
            // on air, so the two wait on each other and [`settle_held_back`]
            // rebuilds the flow with it on air, rather than another member
            // going on air in its place.
            if let Some(swaps) = hold
                && let Some(&first) = candidates.first()
            {
                let held_elsewhere =
                    swaps.contains(first) || held.iter().any(|add| add.def.id == first);
                let binds_its_address = deferred_adds.contains(&first)
                    && input_defs
                        .iter()
                        .any(|d| d.id == first && binds_where_on_air(d));
                if held_elsewhere || binds_its_address {
                    tracing::info!(
                        "Config diff: '{id}' is on air on flow '{flow_id}' and is being removed — \
                         waiting for '{first}', which {}, to go on air first",
                        if held_elsewhere {
                            "another flow still holds"
                        } else {
                            "binds its address"
                        },
                    );
                    waiting = Some(WaitingTake {
                        flow_id: flow_id.to_string(),
                        on_air: id.to_string(),
                        candidates: candidates.iter().map(|c| c.to_string()).collect(),
                    });
                    continue;
                }
            }
            match hand_air_over(flow_manager, flow_id, id, &candidates).await {
                Ok(Some(survivor)) => {
                    forced_active = Some(survivor);
                    continue;
                }
                Ok(None) => {}
                // A second refusal is a different reason than the one the
                // reassignment cleared; another survivor cannot help.
                Err(e) => err = e,
            }
        }

        // Loud, because the alternative is what this function used to do:
        // persist a configuration the engine never adopted and let the flow
        // keep forwarding a deleted input with everything reporting success.
        tracing::error!(
            "Config diff: could not remove input '{id}' from flow '{flow_id}': {err} — \
             the running flow no longer matches its configuration"
        );
        unreconciled.push(id.to_string());
        // Stop here, exactly as `replace_edited_inputs` does: the caller's
        // restart rebuilds every input from the new config, so carrying on
        // would only churn inputs that are about to be torn down anyway — and
        // each further removal of an on-air input would move the active slot
        // again on a flow already condemned to a restart.
        break;
    }

    // Second chance for adds that lost a race with an outgoing input's address.
    // Only reached once the removals above have actually run, which is the whole
    // point (#90). Skipped when the flow is already condemned to a restart — that
    // rebuild starts every input from the new config, so retrying here would just
    // churn a port that is about to be torn down anyway.
    if unreconciled.is_empty() {
        for id in deferred_adds {
            let Some(input_def) = input_defs.iter().find(|d| d.id == id) else {
                continue;
            };
            // The input on air still runs while its take waits, and its
            // address may be the one this addition met: added after the take.
            if let Some(take) = &waiting {
                held.push(HeldAdd {
                    flow_id: flow_id.to_string(),
                    def: input_def.clone(),
                    swap: false,
                    holder: crate::engine::manager::InputHolder {
                        flow_id: flow_id.to_string(),
                        input_id: take.on_air.clone(),
                    },
                    after_take: true,
                });
                continue;
            }
            tracing::info!(
                "Config diff: retrying input '{id}' on flow '{flow_id}' now that the removals \
                 have released their addresses"
            );
            match retry_until_bound(flow_manager, flow_id, input_def, webrtc_sessions).await {
                None => {
                    tracing::info!(
                        "Config diff: input '{id}' started on retry — the collision was the \
                         add-before-remove ordering, not the configuration"
                    );
                }
                // Nothing was added, so nothing was dropped: the input is a
                // member already (another command added it, or the engine
                // refused an earlier attempt's rollback, which is logged),
                // and `FlowManager::add_input` has raised its Warning.
                Some(RetryFailure::Refused { code: Some("input_already_member"), message }) => {
                    tracing::warn!(
                        "Config diff: input '{id}' was not retried on flow '{flow_id}': {message}"
                    );
                }
                Some(failure) => {
                    // A bind failure was rolled back inside the retry loop; a
                    // refusal added nothing.
                    // Same loudness as before the retry existed: the flow keeps
                    // running without this input while the config on disk lists
                    // it, so silence would leave the operator's own edit looking
                    // like it had applied.
                    flow_manager.event_sender().emit_input(
                        EventSeverity::Warning,
                        category::FLOW,
                        format!(
                            "Input '{id}' could not start and has been dropped from the running \
                             flow '{flow_id}', which the saved configuration still lists it in: \
                             {}",
                            failure.message()
                        ),
                        id,
                    );
                }
            }
        }
    }

    let outcome = InputDiffOutcome {
        unreconciled,
        forced_active,
        refused_adds,
    };
    (outcome, held, waiting)
}

/// What [`add_one`] made of an addition to a running flow.
enum AddResult {
    /// Running, or a member already (running, as the edit asks).
    Added,
    /// It failed to bind and was taken back out: another input may still
    /// hold its address.
    Deferred,
    /// Refused as a restart would refuse it ([`RefusedAdd::CODES`]).
    Refused(RefusedAdd),
    /// The engine refused it otherwise.
    Failed(anyhow::Error),
}

/// Add `input_def` to running flow `flow_id` and wait out its first bind
/// ([`FIRST_BIND_WAIT`]), taking it back out if it fails to bind, and
/// register a WHIP-server input's session channel. One addition of
/// [`reconcile_inputs`], or one [`drain_held_back`] makes once the flow
/// holding what it needs has let it go.
async fn add_one(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    input_def: &InputDefinition,
    webrtc_sessions: &WebrtcRegistry,
) -> AddResult {
    let id = input_def.id.as_str();
    tracing::info!("Config diff: adding input '{id}' to flow '{flow_id}'");
    let spawn_started_at = std::time::Instant::now();
    let hot_added = match flow_manager.add_input(flow_id, input_def.clone()).await {
        Ok(info) => info,
        Err(e) => {
            tracing::warn!("Failed to add input '{id}' to flow '{flow_id}': {e}");
            if let Some(refusal) = e.downcast_ref::<crate::engine::flow::InputMembershipError>() {
                // A member already: running, as the edit asks.
                if refusal.code == "input_already_member" {
                    return AddResult::Added;
                }
                // Refused as a restart would refuse it. Any other refusal is
                // a failure, the input left in the saved flow.
                if RefusedAdd::CODES.contains(&refusal.code) {
                    return AddResult::Refused(RefusedAdd {
                        flow_id: flow_id.to_string(),
                        input_id: id.to_string(),
                        code: refusal.code,
                        message: refusal.message.clone(),
                    });
                }
            }
            return AddResult::Failed(e);
        }
    };
    if let Some(err) =
        wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at).await
    {
        tracing::warn!(
            "Input '{id}' bind failure on flow '{flow_id}': {} — rolling back",
            err.message,
        );
        if let Err(rollback) = flow_manager.roll_back_added_input(flow_id, id).await {
            tracing::warn!(
                "Failed to roll back input '{id}' on flow '{flow_id}' after it failed to \
                 bind: {rollback}"
            );
        }
        return AddResult::Deferred;
    }
    register_hot_added_whip(flow_id, hot_added, webrtc_sessions);
    AddResult::Added
}

/// Register the WHIP session channel of an input added to a running flow, if
/// it is a WHIP server, so browsers can pair without a flow restart.
fn register_hot_added_whip(
    flow_id: &str,
    hot_added: crate::engine::flow::HotAddedInputInfo,
    webrtc_sessions: &WebrtcRegistry,
) {
    #[cfg(feature = "webrtc")]
    if let Some((tx, bearer_token)) = hot_added.whip_info
        && let Some(registry) = webrtc_sessions
    {
        registry.register_whip_input(flow_id, tx, bearer_token);
        tracing::info!(
            "Registered hot-added WHIP input '{}' for flow '{flow_id}' (diff path)",
            hot_added.input_id,
        );
    }
    #[cfg(not(feature = "webrtc"))]
    let _ = (flow_id, hot_added, webrtc_sessions);
}

/// Put a member the new roster keeps on air in place of `on_air`, which the
/// push takes out of running flow `flow_id`, and take `on_air` out: each of
/// `candidates` in turn ([`surviving_active_candidates`]) until one goes on
/// air. `Ok(Some(member))` once `on_air` is out; `Ok(None)` when no candidate
/// could go on air; `Err` the refusal of the removal that followed one.
async fn hand_air_over(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    on_air: &str,
    candidates: &[&str],
) -> anyhow::Result<Option<String>> {
    for &survivor in candidates {
        tracing::info!(
            "Config diff: '{on_air}' is on air and is being removed — activating '{survivor}' first"
        );
        // `reassign_active_input`, not `switch_active_input`: this only
        // needs the pointer moved so the removal gate lets go. The Take
        // wrapper would additionally splice every PID-bus slot carrying
        // the survivor, cutting an assembled flow's program on air when
        // nothing in the operator's edit asked for it.
        if let Err(e) = flow_manager.reassign_active_input(flow_id, survivor).await {
            tracing::warn!(
                "Failed to activate '{survivor}' on flow '{flow_id}' before removing '{on_air}': {e}"
            );
            continue;
        }
        // Only once the removal actually succeeded is this the slot's real
        // occupant — a reassignment followed by a refusal leaves the engine
        // on the survivor but the flow condemned to a restart, and that
        // restart resolves from config anyway.
        flow_manager.remove_input(flow_id, on_air).await?;
        return Ok(Some(survivor.to_string()));
    }
    Ok(None)
}

/// The retry of an addition deferred for a bind failure: up to four
/// attempts 150 ms apart, the first at once. `None` once the input runs.
async fn retry_until_bound(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    input_def: &InputDefinition,
    webrtc_sessions: &WebrtcRegistry,
) -> Option<RetryFailure> {
    // `remove_input` returns once the input task has been signalled, not
    // once its socket is closed, so the freed address can still be held
    // for a moment. A single retry therefore races the teardown it is
    // waiting on — measured flaky in the #89 harness. A few attempts a
    // short interval apart make it deterministic without inventing a
    // synchronous close path through the whole input stack.
    const RETRY_ATTEMPTS: usize = 4;
    const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
    let mut retry_err = None;
    for attempt in 0..RETRY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
        retry_err = retry_deferred_add(flow_manager, flow_id, input_def, webrtc_sessions)
            .await
            .err();
        // Only a bind failure is the race the retry waits out: the
        // engine refuses the next attempt as it refused this one.
        if !matches!(retry_err, Some(RetryFailure::BindFailed(_))) {
            break;
        }
    }
    retry_err
}

/// Why [`retry_deferred_add`] did not start an input.
#[derive(Debug)]
enum RetryFailure {
    /// The engine refused the add, which added nothing: its
    /// `InputMembershipError` code where it has one, and its message.
    Refused { code: Option<&'static str>, message: String },
    /// The input was added and failed to bind, and was taken back out.
    BindFailed(String),
}

impl RetryFailure {
    fn message(&self) -> &str {
        match self {
            Self::Refused { message, .. } | Self::BindFailed(message) => message,
        }
    }
}

/// One attempt of [`diff_inputs`]' retry of an add deferred for a bind
/// failure: add `input_def` to `flow_id` and wait out its bind.
///
/// Takes back only an input this attempt added that then failed to bind,
/// so the next attempt is not refused as an existing member. An add the
/// engine refused added nothing, and the member it may have met is not this
/// attempt's: `input_already_member` is how it meets a concurrent
/// `add_input` of the same input (WS commands run at once), which a rollback
/// would take out, a Hitless leg's input included since
/// `roll_back_added_input` takes one out (edge#247), the other command
/// having saved it.
async fn retry_deferred_add(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    input_def: &InputDefinition,
    webrtc_sessions: &WebrtcRegistry,
) -> Result<(), RetryFailure> {
    let id = input_def.id.as_str();
    let spawn_started_at = std::time::Instant::now();
    let hot_added = match flow_manager.add_input(flow_id, input_def.clone()).await {
        Ok(info) => info,
        Err(refused) => {
            return Err(RetryFailure::Refused {
                code: refused
                    .downcast_ref::<crate::engine::flow::InputMembershipError>()
                    .map(|m| m.code),
                message: refused.to_string(),
            });
        }
    };
    let Some(failed) =
        wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at).await
    else {
        register_hot_added_whip(flow_id, hot_added, webrtc_sessions);
        return Ok(());
    };
    if let Err(rollback) = flow_manager.roll_back_added_input(flow_id, id).await {
        tracing::warn!(
            "Failed to roll back input '{id}' on flow '{flow_id}' after it failed to bind on a \
             retry: {rollback}"
        );
    }
    Err(RetryFailure::BindFailed(failed.message))
}

/// Apply edited input **definitions** to a running flow in place, and report
/// the ids that could not be applied that way.
///
/// The roster diff ([`diff_inputs`]) reconciles membership and skips anything
/// already running; this is its sibling for a member that stayed a member but
/// changed. Swapping in place matters because the alternative is a full flow
/// restart, and in a switcher flow that takes the *on-air* input down to land
/// an edit to a standby one.
///
/// **The engine is the authority on what can be swapped.**
/// [`FlowRuntime::remove_input`] runs all four of its refusal checks —
/// `input_not_member`, `active_input_in_use`, `pid_bus_input_in_use`,
/// `hitless_leg_change_requires_restart` — before it mutates a single thing,
/// so a refusal here costs nothing and the caller falls back to the restart
/// that those cases genuinely need. Duplicating the conditions in this layer
/// would just give them somewhere to drift apart.
///
/// Returns the ids that need the full restart, and stops at the first one:
/// the caller's restart rebuilds every input from the new config, so carrying
/// on would only swap inputs that are about to be torn down anyway.
///
/// A new definition that fails to *bind* (the operator re-pointed a listener
/// onto a busy port) is rolled back and reported as an event rather than
/// escalated to a restart — a restart would hit the identical bind failure,
/// having interrupted the on-air input to get there.
///
/// A new definition binding an address another running flow still holds
/// ([`FlowManager::input_held_elsewhere`]: re-pointed onto the port of an
/// input that flow lets go at its turn) is not started once the old one is
/// out: it is returned as a held swap ([`HeldAdd::swap`]) for
/// [`drain_held_back`] to start once that flow has let the address go, and
/// never needs the restart (edge#244). Up to 0.119.0, where the flow
/// re-pointing it came first in start order, it was started at once and,
/// meeting the address bound, dropped from the running flow with a Warning.
async fn replace_edited_inputs(
    flow_manager: &Arc<FlowManager>,
    flow_id: &str,
    edited: &[String],
    input_defs: &[InputDefinition],
    webrtc_sessions: &WebrtcRegistry,
) -> (Vec<String>, Vec<HeldAdd>) {
    let mut needs_restart = Vec::new();
    let mut held = Vec::new();

    for id in edited {
        let Some(new_def) = input_defs.iter().find(|d| d.id == *id) else {
            tracing::warn!(
                "Config diff: edited input '{id}' referenced by flow '{flow_id}' but not found in top-level inputs"
            );
            continue;
        };

        if let Err(e) = flow_manager.remove_input(flow_id, id).await {
            tracing::info!(
                "Config diff: input '{id}' on flow '{flow_id}' cannot be swapped in place ({e}) — falling back to a flow restart"
            );
            needs_restart.push(id.clone());
            break;
        }

        if let Some(holder) = flow_manager.input_held_elsewhere(flow_id, new_def).await {
            tracing::info!(
                "Config diff: edited input '{id}' waits to be started on flow '{flow_id}' until \
                 flow '{}' lets its input '{}' go",
                holder.flow_id,
                holder.input_id,
            );
            held.push(HeldAdd {
                flow_id: flow_id.to_string(),
                def: new_def.clone(),
                swap: true,
                holder,
                after_take: false,
            });
            continue;
        }

        tracing::info!(
            "Config diff: applying edited definition of input '{id}' to running flow '{flow_id}' in place"
        );
        let spawn_started_at = std::time::Instant::now();
        let hot_added = match flow_manager.add_input(flow_id, new_def.clone()).await {
            Ok(info) => info,
            Err(e) => {
                tracing::warn!(
                    "Failed to re-add input '{id}' to flow '{flow_id}' after an edit: {e} — falling back to a flow restart"
                );
                needs_restart.push(id.clone());
                break;
            }
        };

        if let Some(err) =
            wait_for_first_bind_failure(flow_manager.event_sender(), flow_id, spawn_started_at)
                .await
        {
            tracing::warn!(
                "Edited input '{id}' failed to bind on flow '{flow_id}': {} — rolling back",
                err.message,
            );
            let _ = flow_manager.remove_input(flow_id, id).await;
            // Loud: the flow keeps running without this input, and the config
            // on disk still says it is a member. Silence here would leave the
            // operator's own edit looking like it had applied.
            flow_manager.event_sender().emit_input(
                EventSeverity::Warning,
                category::FLOW,
                format!(
                    "Input '{id}' could not restart with its new settings and has been \
                     dropped from the running flow: {}",
                    err.message
                ),
                id,
            );
            continue;
        }

        // Same registration the hot-add path does — a WHIP-server input that
        // was re-spawned under a new definition needs a fresh session channel
        // or browsers can no longer pair with it.
        #[cfg(feature = "webrtc")]
        if let Some((tx, bearer_token)) = hot_added.whip_info
            && let Some(registry) = webrtc_sessions
        {
            registry.register_whip_input(flow_id, tx, bearer_token);
            tracing::info!(
                "Re-registered WHIP input '{id}' for flow '{flow_id}' after an in-place swap"
            );
        }
        #[cfg(not(feature = "webrtc"))]
        let _ = hot_added;
    }

    #[cfg(not(feature = "webrtc"))]
    let _ = webrtc_sessions;
    (needs_restart, held)
}

/// Detect whether the delta between the saved rosters `old_ids` and
/// `new_ids` adds or removes an input a Hitless slot of the running flow
/// reads. Used to gate the surgical input diff — when any added/removed id
/// appears in the current hitless inputs the caller falls back to a full
/// flow restart instead. It compares saved rosters, not what runs, so an
/// input both rosters list that is not running is left to [`diff_inputs`], whose
/// `add_input` starts it and whose slot takes it in place (edge#247).
async fn input_delta_touches_hitless(
    flow_manager: &FlowManager,
    flow_id: &str,
    old_ids: &[String],
    new_ids: &[String],
) -> bool {
    use std::collections::HashSet;
    let old_set: HashSet<&str> = old_ids.iter().map(|s| s.as_str()).collect();
    let new_set: HashSet<&str> = new_ids.iter().map(|s| s.as_str()).collect();
    if old_set == new_set {
        return false;
    }
    let Some(hitless) = flow_manager.flow_hitless_inputs(flow_id).await else {
        return false;
    };
    if hitless.is_empty() {
        return false;
    }
    // Any id in the symmetric difference that's also in the hitless set
    // would change the merger's leg list.
    for id in old_set.symmetric_difference(&new_set) {
        if hitless.contains(*id) {
            return true;
        }
    }
    false
}

async fn diff_outputs_with_configs(
    flow_manager: &FlowManager,
    flow_id: &str,
    new_output_ids: &[String],
    old_config: &AppConfig,
    new_config: &AppConfig,
) -> OutputDiffOutcome {
    diff_outputs_inner(flow_manager, flow_id, new_output_ids, old_config, new_config).await
}

/// What [`diff_outputs`] could not apply in place, and therefore what the
/// caller has to escalate to a full flow restart.
///
/// A flag rather than the id list [`InputDiffOutcome`] carries, because the two
/// halves are not symmetric: a flow with **no** outputs at all is a legal flow,
/// so an empty list would read as "nothing to escalate" on exactly the push
/// that removed the last output — the case this type exists for.
///
/// `#[must_use]` deliberately. This is a `bool` in a coat, and the defect it
/// closes was a reconcile whose result nobody looked at; a future call site
/// that forgets to look has to be a compile-time warning, not a repeat.
#[must_use]
#[derive(Debug, Default, PartialEq, Eq)]
struct OutputDiffOutcome {
    /// The flow was absent from the registry, so **nothing** was reconciled —
    /// no removal, no add, no replacement — and the new output set reaches the
    /// runtime only via a rebuild.
    deferred_to_restart: bool,
}

async fn diff_outputs_inner(
    flow_manager: &FlowManager,
    flow_id: &str,
    new_output_ids: &[String],
    old_config: &AppConfig,
    new_config: &AppConfig,
) -> OutputDiffOutcome {
    use std::collections::HashSet;

    // The #88 trap, on the output half of the same reconcile the input half
    // already had fixed. `running_output_ids` returns `None` for a flow that is
    // not in the registry, and `unwrap_or_default()` turns that into "running
    // with no outputs at all": the removal loop iterates nothing, every add
    // fails "Flow is not running" into a `tracing::warn!`, the replacement arm
    // is never reached — and `update_flow` / `update_config` persist the new
    // config and ack success having applied none of it.
    //
    // That is not a narrow window. A flow is absent from the registry for the
    // whole of a restart: `destroy_flow` removes it before awaiting a stop that
    // runs to tens of seconds, and `create_flow` inserts it only once every
    // task has spawned. Whatever rebuild is in flight resolved from a snapshot
    // taken BEFORE this edit, so it brings the old output set back up while the
    // config on disk describes the new one — an output running, absent from
    // `config.json`, and removable by nobody.
    //
    // Report it as unreconciled instead of retrying, exactly as `diff_inputs`
    // does: the caller destroys and rebuilds the flow from the new config,
    // which is the only outcome that actually applies the operator's edit. A
    // retry loop would have to guess how long a teardown takes and would still
    // be racing the same rebuild.
    let Some(running_ids) = flow_manager.running_output_ids(flow_id).await else {
        let why = if flow_manager.is_stopping(flow_id) {
            "mid-teardown"
        } else {
            "not in the registry"
        };
        tracing::warn!(
            "Config diff: flow '{flow_id}' is {why} — deferring its output reconcile to a \
             full restart rather than diffing against a flow that is not there"
        );
        return OutputDiffOutcome {
            deferred_to_restart: true,
        };
    };
    let running_set: HashSet<&str> = running_ids.iter().map(|s| s.as_str()).collect();
    let new_set: HashSet<&str> = new_output_ids.iter().map(|s| s.as_str()).collect();

    tracing::info!(
        "Flow '{flow_id}' output reconcile: running={:?} -> new={:?}",
        running_ids,
        new_output_ids,
    );

    // Remove outputs that are currently running but no longer referenced
    for id in running_set.iter().copied() {
        if !new_set.contains(id) {
            tracing::info!("Config diff: removing output '{id}' from flow '{flow_id}' (running, not in new config)");
            if let Err(e) = flow_manager.remove_output(flow_id, id).await {
                tracing::warn!("Failed to remove output '{id}' from flow '{flow_id}': {e}");
            }
        }
    }

    // Add new outputs or replace changed ones
    for &id in &new_set {
        let new_output = match new_config.outputs.iter().find(|o| o.id() == id) {
            Some(o) => o,
            None => {
                tracing::warn!("Config diff: output '{id}' referenced by flow '{flow_id}' but not found in top-level outputs");
                continue;
            }
        };

        // A passive output may not have a task, whatever brought one about.
        if !new_output.active() {
            if running_set.contains(id) {
                tracing::info!("Config diff: stopping output '{id}' on flow '{flow_id}' (passive)");
                if let Err(e) = flow_manager.remove_output(flow_id, id).await {
                    tracing::warn!("Failed to stop passive output '{id}' on flow '{flow_id}': {e}");
                }
            }
            continue;
        }

        if !running_set.contains(id) {
            // Not currently running — spawn it
            tracing::info!("Config diff: adding output '{id}' to flow '{flow_id}'");
            if let Err(e) = flow_manager.add_output(flow_id, new_output.clone()).await {
                tracing::warn!("Failed to add output '{id}' to flow '{flow_id}': {e}");
                flow_manager.event_sender().emit_output(
                    EventSeverity::Warning, category::FLOW,
                    format!("Output '{id}' could not start during config sync: {e}"), id,
                );
            }
        } else {
            // Running — check whether the config actually changed and replace if so
            let old_output = old_config.outputs.iter().find(|o| o.id() == id);

            match old_output {
                Some(old) if old != new_output => {
                    tracing::warn!("Config diff: REPLACING output '{id}' in flow '{flow_id}' — configs differ!");
                    tracing::warn!("  old: {:?}", serde_json::to_value(old).ok());
                    tracing::warn!("  new: {:?}", serde_json::to_value(new_output).ok());
                    if let Err(e) = flow_manager.remove_output(flow_id, id).await {
                        tracing::warn!("Failed to remove output '{id}' for replacement: {e}");
                    }
                    if let Err(e) = flow_manager.add_output(flow_id, new_output.clone()).await {
                        tracing::warn!("Failed to re-add output '{id}' after replacement: {e}");
                        flow_manager.event_sender().emit_output(
                            EventSeverity::Warning, category::FLOW,
                            format!("Output '{id}' could not restart with new settings during config sync: {e}"), id,
                        );
                    }
                }
                Some(_) => {
                    tracing::info!("Config diff: output '{id}' unchanged, keeping alive");
                }
                None => {
                    // Running but absent from old config — treat as replacement so the
                    // runtime task is swapped for one matching the new definition.
                    tracing::warn!("Config diff: output '{id}' is running but missing from old config — replacing");
                    if let Err(e) = flow_manager.remove_output(flow_id, id).await {
                        tracing::warn!("Failed to remove output '{id}' for replacement: {e}");
                    }
                    if let Err(e) = flow_manager.add_output(flow_id, new_output.clone()).await {
                        tracing::warn!("Failed to add output '{id}' to flow '{flow_id}': {e}");
                        flow_manager.event_sender().emit_output(
                            EventSeverity::Warning, category::FLOW,
                            format!("Output '{id}' could not restart during config sync: {e}"), id,
                        );
                    }
                }
            }
        }
    }

    // The flow was in the registry throughout, so every delta above was
    // dispatched against a runtime that could answer. Per-output failures are
    // reported as events by the arms that raise them and deliberately do not
    // condemn the whole flow to a restart — only "there was no runtime to diff
    // against at all" does.
    OutputDiffOutcome::default()
}

/// Persist config to disk (fire-and-forget, logs on error).
///
/// Offloads blocking file I/O to the Tokio blocking thread pool to avoid
/// stalling the async manager client loop.
/// Persist the in-memory config to disk after a manager command mutated it.
///
/// Returns the failure as a `CommandError` (code `config_persist_failed`) so the
/// caller propagates it into the `command_ack` rather than silently acking
/// success. A swallowed persist failure is exactly the Issue-16 trap: the live
/// engine + in-memory `AppConfig` reflect the change (e.g. a deleted tunnel) but
/// `config.json` on disk still holds the old entry, so the next restart
/// resurrects it while the manager believes the mutation stuck. Surfacing the
/// error lets the manager/operator see the on-disk/runtime divergence
/// immediately — the local REST tunnel handlers (`api::tunnels`) already behave
/// this way; this brings the manager-WS path to parity.
async fn persist_config(
    config: &AppConfig,
    config_path: &Path,
    secrets_path: &Path,
) -> Result<(), CommandError> {
    if let Err(e) =
        save_config_split_async(config_path.to_path_buf(), secrets_path.to_path_buf(), config.clone()).await
    {
        tracing::error!("Failed to persist config after manager command: {e}");
        return Err(CommandError::with_code(
            format!("config change applied in memory but failed to persist to disk: {e}"),
            "config_persist_failed",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod create_tunnel_psk_tests {
    //! The manager's `create_tunnel` upserting a tunnel that is running.
    use super::*;
    use crate::api::tunnels::tests::{direct, free_addr, keyed, relay};
    use crate::stats::collector::StatsCollector;

    struct Node {
        fm: Arc<FlowManager>,
        tm: Arc<TunnelManager>,
        cfg: Arc<RwLock<AppConfig>>,
        dir: tempfile::TempDir,
    }

    impl Node {
        /// A node holding and running `tunnel`.
        async fn running(tunnel: TunnelConfig) -> Self {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let (event_sender, rx) = crate::manager::events::event_channel();
            Box::leak(Box::new(rx));
            let fm = Arc::new(FlowManager::new(
                Arc::new(StatsCollector::new()),
                false,
                event_sender.clone(),
                Arc::new(SystemResourceState::new()),
                None,
                None,
                #[cfg(all(feature = "display", target_os = "linux"))]
                crate::display::claim_registry::DisplayClaimRegistry::new(),
                #[cfg(feature = "webrtc")]
                None,
            ));
            let tm = Arc::new(TunnelManager::new(event_sender));
            tm.create_tunnel(tunnel.clone()).await.expect("the tunnel starts");
            let cfg = Arc::new(RwLock::new(AppConfig { tunnels: vec![tunnel], ..Default::default() }));
            let dir = tempfile::tempdir().expect("tempdir");
            Node { fm, tm, cfg, dir }
        }

        async fn create_tunnel(&self, tunnel: &TunnelConfig) -> Result<Option<serde_json::Value>, CommandError> {
            self.command("create_tunnel", serde_json::json!({ "tunnel": tunnel })).await
        }

        async fn command(&self, action: &str, payload: serde_json::Value) -> Result<Option<serde_json::Value>, CommandError> {
            execute_command(
                action,
                &payload,
                &self.fm,
                &self.tm,
                &self.cfg,
                &self.dir.path().join("config.json"),
                &self.dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        }
    }

    /// A push that leaves a running direct tunnel's secrets out keeps them,
    /// the PSK and the end-to-end key alike, and the tunnel runs on the edit.
    #[tokio::test]
    async fn create_tunnel_without_the_secrets_keeps_them() {
        let id = uuid::Uuid::new_v4().to_string();
        let local = free_addr();
        let key = "ab".repeat(32);
        let node = Node::running(keyed(direct(&id, &local, "before", Some("held-psk")), &key)).await;

        node.create_tunnel(&direct(&id, &local, "after", None))
            .await
            .expect("the secrets the tunnel holds are kept");
        assert_eq!(node.tm.tunnel_status(&id).expect("the tunnel runs").name, "after");
        let cfg = node.cfg.read().await;
        assert_eq!(cfg.tunnels[0].name, "after");
        assert_eq!(cfg.tunnels[0].tunnel_psk.as_deref(), Some("held-psk"));
        assert_eq!(cfg.tunnels[0].tunnel_encryption_key.as_deref(), Some(key.as_str()));
        drop(cfg);
        node.tm.stop_all().await;
    }

    /// A push that makes a running tunnel direct with no PSK to keep is
    /// refused with a validation error and the tunnel still running as it
    /// was.
    #[tokio::test]
    async fn create_tunnel_direct_with_no_psk_to_keep_leaves_the_tunnel_running() {
        let id = uuid::Uuid::new_v4().to_string();
        let local = free_addr();
        let node = Node::running(relay(&id, &local)).await;

        let err = node
            .create_tunnel(&direct(&id, &local, "after", None))
            .await
            .expect_err("no PSK to keep");
        assert_eq!(err.code.as_deref(), Some("validation_error"));
        assert!(err.message.contains("tunnel_psk is required for direct mode"), "{}", err.message);
        let status = node.tm.tunnel_status(&id).expect("the tunnel still runs");
        assert_eq!((status.mode.as_str(), status.name.as_str()), ("relay", "relayed"));
        assert_eq!(node.cfg.read().await.tunnels, vec![relay(&id, &local)]);
        node.tm.stop_all().await;
    }

    /// A whole-config push that makes a running tunnel direct with no PSK is
    /// refused with a validation error before anything is torn down, and the
    /// tunnel runs on as it was; one that renames it, its secrets left out,
    /// is taken.
    #[tokio::test]
    async fn update_config_making_a_tunnel_direct_with_no_psk_leaves_it_running() {
        let id = uuid::Uuid::new_v4().to_string();
        let local = free_addr();
        let node = Node::running(relay(&id, &local)).await;
        let push = |tunnel: TunnelConfig| {
            let config = AppConfig { tunnels: vec![tunnel], ..Default::default() };
            serde_json::json!({ "config": config })
        };

        let err = node
            .command("update_config", push(direct(&id, &local, "after", None)))
            .await
            .expect_err("no PSK to keep");
        assert_eq!(err.code.as_deref(), Some("validation_error"));
        assert!(err.message.contains("tunnel_psk is required for direct mode"), "{}", err.message);
        let status = node.tm.tunnel_status(&id).expect("the tunnel still runs");
        assert_eq!((status.mode.as_str(), status.name.as_str()), ("relay", "relayed"));
        assert_eq!(node.cfg.read().await.tunnels, vec![relay(&id, &local)]);

        let mut renamed = relay(&id, &local);
        renamed.name = "renamed".to_string();
        renamed.tunnel_encryption_key = None;
        node.command("update_config", push(renamed))
            .await
            .expect("the node's key is put back, and the tunnel is valid");
        assert_eq!(node.tm.tunnel_status(&id).expect("the tunnel runs").name, "renamed");
        node.tm.stop_all().await;
    }
}

#[cfg(test)]
mod persist_config_tests {
    use super::persist_config;
    use crate::config::models::AppConfig;
    use std::path::PathBuf;

    /// Issue-16 guard: a manager command that mutates config but then fails to
    /// write config.json must surface a `config_persist_failed` CommandError, not
    /// silently ack success. Previously the failure was swallowed (warn-only), so
    /// the manager believed e.g. a tunnel deletion stuck while config.json on disk
    /// still held it — resurrecting it on the next restart. Here an unwritable
    /// path (parent dir absent → atomic temp-write fails) stands in for the
    /// real-world permission/disk-full cause the customer hit.
    #[tokio::test]
    async fn persist_failure_surfaces_command_error() {
        let bad = PathBuf::from("/nonexistent-bilbycast-persist-test-dir/config.json");
        let bad_secrets = PathBuf::from("/nonexistent-bilbycast-persist-test-dir/secrets.json");
        let err = persist_config(&AppConfig::default(), &bad, &bad_secrets)
            .await
            .expect_err("persist to a nonexistent directory must fail, not be swallowed");
        assert_eq!(err.code.as_deref(), Some("config_persist_failed"));
    }

    /// The happy path returns Ok and actually writes config.json to disk.
    #[tokio::test]
    async fn persist_success_writes_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let secrets_path = dir.path().join("secrets.json");
        persist_config(&AppConfig::default(), &cfg_path, &secrets_path)
            .await
            .expect("persist to a writable directory must succeed");
        assert!(cfg_path.exists(), "config.json should be written on the success path");
    }
}

#[cfg(test)]
mod update_config_commit_coverage {
    //! A guard for the silent-drop class that has now bitten seven times.
    //!
    //! `update_config` validates an incoming config, applies the interesting
    //! parts live, ACKs — and then commits a hand-written list of fields into
    //! the in-memory `AppConfig` before persisting. A root field missing from
    //! that list is accepted, applied (sometimes), reported successful, echoed
    //! back at its OLD value by `GetConfig`, and lost at the next restart.
    //! `cellular_uplinks`, `starlink_uplinks`, `bond_uplinks`,
    //! `shared_leg_broker`, `logging`, `nmos_registration` and `upgrades` each
    //! carry a comment recording their turn; `tuning` was the seventh.
    //!
    //! Source-scanning rather than behavioural, because the failure is an
    //! omission: there is no wrong value to assert on, only an absent line. A
    //! new root field now fails this test until it is either committed or
    //! explicitly exempted with a reason.

    /// Root fields deliberately NOT copied by the commit block, with why.
    /// Adding to this list is a decision; leaving a field out of both lists is
    /// the bug.
    const EXEMPT: &[(&str, &str)] = &[
        ("version", "schema version, not operator-settable"),
        ("node_id", "node identity — a push must never move it"),
        (
            "setup_enabled",
            "owned by the setup wizard + first manager registration",
        ),
        ("setup_token", "local-only secret, stripped from GetConfig"),
        (
            "manager",
            "carries node_secret / registration_token; merged from secrets.json, \
             never taken from a manager push",
        ),
    ];

    fn app_config_fields() -> Vec<String> {
        let src = include_str!("../config/models.rs");
        let start = src
            .find("pub struct AppConfig {")
            .expect("AppConfig must exist");
        let body = &src[start..];
        let end = body.find("\n}").expect("AppConfig must be closed");
        body[..end]
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                l.strip_prefix("pub ")
                    .and_then(|r| r.split(':').next())
                    .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_'))
                    .map(str::to_string)
            })
            .collect()
    }

    fn committed_fields() -> Vec<String> {
        let src = include_str!("client.rs");
        let start = src
            .find("// Apply new config and persist")
            .expect("the commit block must be findable by its comment");
        let block = &src[start..];
        let end = block
            .find("save_config_split_async")
            .expect("the commit block ends at the persist call");
        block[..end]
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                l.strip_prefix("cfg.")
                    .and_then(|r| r.split(&[' ', '='][..]).next())
                    .map(str::to_string)
            })
            .collect()
    }

    #[test]
    fn every_root_config_field_is_committed_or_explicitly_exempt() {
        let committed = committed_fields();
        let mut missing = Vec::new();
        for field in app_config_fields() {
            if committed.contains(&field) || EXEMPT.iter().any(|(n, _)| *n == field) {
                continue;
            }
            missing.push(field);
        }
        assert!(
            missing.is_empty(),
            "these root config fields are neither committed by `update_config` nor \
             listed in EXEMPT: {missing:?}\n\
             A field in neither list is accepted from the manager, reported saved, \
             echoed back at its old value by GetConfig, and lost on restart. Either \
             add `cfg.<field> = new_config.<field>.clone();` to the commit block, or \
             add it to EXEMPT with the reason it must not be taken from a push."
        );
    }

    #[test]
    fn an_absent_tuning_block_is_preserved_rather_than_clearing_it() {
        // `tuning.ingress_dejitter_ms` ENABLES the ingress de-jitter buffer,
        // so treating an omitted block as "clear" would let any push that
        // does not carry tuning — a device rename, a visual deploy, a config
        // restore, a reconcile retry — silently switch a live buffer off on
        // every raw UDP/RTP input. Clearing is an explicit `{}`.
        let src = include_str!("client.rs");
        assert!(
            src.contains("if new_config.tuning.is_none() {")
                && src.contains("new_config.tuning = old_config.tuning.clone();"),
            "an absent `tuning` block must be restored from the old config"
        );
    }

    #[test]
    fn tuning_is_committed() {
        // The specific regression: `tuning` was applied live by
        // `install_node_defaults` but never stored, so the Tuning tab changed
        // the media path, then read back blank.
        assert!(
            committed_fields().iter().any(|f| f == "tuning"),
            "config.tuning must be committed, or a pushed Tuning tab value is \
             applied to the live node defaults and then lost"
        );
    }

    #[test]
    fn the_exempt_list_only_names_real_fields() {
        // A typo'd or stale exemption would silently excuse a field that no
        // longer exists while hiding one that does.
        let fields = app_config_fields();
        for (name, _why) in EXEMPT {
            assert!(
                fields.iter().any(|f| f == name),
                "EXEMPT names `{name}`, which is not a field of AppConfig"
            );
        }
    }
}

#[cfg(test)]
mod multiviewer_capability_gate {
    //! The **negative** half of the `mv-compositor` gate, required by
    //! MULTIVIEWER_PLAN.md §10.4.
    //!
    //! The positive half — that the bit appears when the feature and an encoder
    //! are both present — is asserted in `engine::input_mosaic`, and only runs
    //! under `cargo test --features multiviewer`. This one runs in the DEFAULT
    //! suite, which is the half that matters for the failure mode the plan
    //! names: a manager that sees `mv-compositor` offers the operator a wall,
    //! and an edge that cannot composite one accepts the input and then dies at
    //! the first frame with "no video encoder is compiled into this build".
    //!
    //! Cheap enough to be free — it rides the existing default `cargo test`.
    //! Without it, nothing mechanically stops the bit being hoisted out of its
    //! `#[cfg]` during a refactor, and the default suite would not notice.

    /// `feature multiviewer` — the exact line `nightly-release.yml`'s
    /// `Verify binary` step matches with `grep -qx`.
    ///
    /// A rename here turns that release gate **vacuous**, which is the failure
    /// this whole area exists to prevent: a `grep` that matches nothing passes
    /// silently unless something pins the string.
    #[test]
    fn compiled_features_reports_multiviewer_iff_it_is_compiled_in() {
        assert_eq!(
            super::compiled_features().contains(&"multiviewer"),
            cfg!(feature = "multiviewer"),
            "nightly-release.yml asserts `feature multiviewer` with grep -qx; \
             this list must track the cfg"
        );
    }

    #[cfg(not(feature = "multiviewer"))]
    #[test]
    fn a_build_without_the_feature_never_advertises_a_compositor() {
        let caps = super::edge_capabilities();
        assert!(
            !caps.contains(&"mv-compositor"),
            "a default build advertised mv-compositor; a manager would offer a \
             wall this binary cannot composite. caps = {caps:?}"
        );
    }

    /// The positive half: with the feature on, the bit tracks the encoder.
    ///
    /// Not a restatement of the code. Both halves of the gate are compile-time,
    /// so this pins that they stay *the same* condition: the bit is advertised
    /// exactly when `select_video_backend()` resolves. Drift either way is a
    /// real failure — a bit without an encoder puts a wall in the operator's
    /// picker that dies at the first frame, and an encoder without the bit
    /// hides a wall the node could actually draw.
    ///
    /// On a CI runner with no `video-encoder-*` feature both sides take the
    /// None branch, so this passes while exercising only half the space. That
    /// is worth stating rather than hiding: the assertion is an equivalence,
    /// and the runner only ever proves one side of it.
    /// The string the manager gates DVR provisioning on, spelled the same
    /// way on both sides of the wire.
    ///
    /// `dvr_edge.rs` in bilbycast-manager refuses to activate a session on an
    /// edge whose health tick does not carry exactly this, because such an
    /// edge takes every command and never cuts a clip. Advertised on every
    /// build, because the exporter is compiled in on every build; diverge
    /// the spelling here and every DVR activation in the fleet fails with the
    /// manager's own refusal.
    #[test]
    fn clip_export_is_advertised_under_the_name_the_manager_reads() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"clip-export"), "caps = {caps:?}");
    }

    /// The manager's tunnel modal tells an operator a tunnel's backup relay
    /// works the old way on any edge whose capability list lacks exactly this.
    #[test]
    fn native_relay_meet_is_advertised_under_the_name_the_manager_reads() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"native-relay-meet"), "caps = {caps:?}");
    }

    /// `video_encode.scan` is gated on this string in the manager UI; an
    /// edge that honours the field must say so under exactly this name.
    #[test]
    fn video_encode_scan_is_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"video-encode-scan"), "caps = {caps:?}");
    }

    /// `audio_encode.ts_signalling` is gated on this string (or, for edges
    /// of the 0.112 vintage, on `video-encode-scan`) in the manager UI; an
    /// edge that honours the field must say so under exactly this name, on
    /// every build — the field needs no optional feature.
    #[test]
    fn audio_ts_signalling_is_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"audio-ts-signalling"), "caps = {caps:?}");
    }

    /// An SRT input's `redundancy.path_differential_ms` is gated on this
    /// string in the manager UI, on every build.
    #[test]
    fn srt_path_differential_is_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"srt-path-differential"), "caps = {caps:?}");
    }

    /// The manager accepts Switch legs on different clocks for an edge that
    /// says this, on every build.
    #[test]
    fn switch_clocks_are_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"pid_bus_switch_clocks"), "caps = {caps:?}");
    }

    /// The manager warns of a Take to an input whose PCR rides a PID of its
    /// own only for an edge that does not say this, on every build.
    #[test]
    fn pcr_feeds_are_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"pid_bus_pcr_feed"), "caps = {caps:?}");
    }

    /// A manager judging an `add_input` of a Hitless leg's input ahead of
    /// the edge can refuse it for an edge that does not say this alone, on
    /// every build.
    #[test]
    fn hitless_leg_hot_add_is_advertised() {
        let caps = super::edge_capabilities();
        assert!(caps.contains(&"hitless_leg_hot_add"), "caps = {caps:?}");
    }

    #[cfg(feature = "multiviewer")]
    #[test]
    fn with_the_feature_the_bit_tracks_the_encoder_backend() {
        let caps = super::edge_capabilities();
        let has_backend = crate::engine::input_test_pattern::select_video_backend().is_some();
        assert_eq!(
            caps.contains(&"mv-compositor"),
            has_backend,
            "the capability and the encoder must be the same condition; \
             caps = {caps:?}, backend resolved = {has_backend}"
        );
    }
}

#[cfg(test)]
mod manager_link_tests {
    //! The manager link end to end: the real session loop, reconnect loop and
    //! command handler, against a fake manager over an in-memory WebSocket.
    //! The pieces each test leans on are unit-tested in `manager::link`; these
    //! pin the wiring between them, which is where the lockouts and the
    //! flapping actually came from.

    use super::*;
    use crate::engine::hardware_probe::{AvxClass, CpuInfo, LiveUtilizationState, StaticCapabilities};
    use crate::stats::collector::StatsCollector;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Bytes;
    use tokio_tungstenite::tungstenite::protocol::Role;

    type Ws = WebSocketStream<DuplexStream>;

    const OLD: &str = "old-secret";
    const NEW: &str = "new-secret";

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn manager_config(secret: Option<&str>, token: Option<&str>) -> ManagerConfig {
        ManagerConfig {
            enabled: true,
            urls: vec!["wss://manager.test/ws/node".into()],
            accept_self_signed_cert: false,
            cert_fingerprint: None,
            registration_token: token.map(str::to_string),
            node_id: secret.map(|_| "node-1".to_string()),
            node_secret: secret.map(str::to_string),
        }
    }

    fn static_caps() -> StaticCapabilities {
        StaticCapabilities {
            hw_encoders: Default::default(),
            hw_decoders: Default::default(),
            hw_encoder_session_limits: Default::default(),
            hw_decoder_session_limits: Default::default(),
            hw_encoder_chroma: Default::default(),
            vaapi: Default::default(),
            hw_encoder_diagnostics: None,
            cpu: CpuInfo { brand: "Test CPU".into(), physical_cores: 1, logical_cores: 1, avx_class: AvxClass::None },
            sw_capacity: Default::default(),
            wire_pacing_txtime: false,
        }
    }

    /// An edge with no flows, its config files in a temporary directory.
    struct Edge {
        dir: tempfile::TempDir,
        deps: ManagerClientDeps,
        event_rx: mpsc::Receiver<Event>,
        manager: ManagerConfig,
    }

    impl Edge {
        fn new(manager: ManagerConfig) -> Self {
            Self::in_dir(tempfile::tempdir().unwrap(), "", manager)
        }

        /// An edge whose config files live at `subdir` under `dir`; a subdir
        /// that does not exist makes every save fail.
        fn in_dir(dir: tempfile::TempDir, subdir: &str, manager: ManagerConfig) -> Self {
            let (event_sender, event_rx) = crate::manager::events::event_channel();
            let resource_state = Arc::new(SystemResourceState::new());
            let flow_manager = Arc::new(FlowManager::new(
                Arc::new(StatsCollector::new()),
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
            let app_config = AppConfig { manager: Some(manager.clone()), ..Default::default() };
            let base = dir.path().join(subdir);
            let deps = ManagerClientDeps {
                flow_manager,
                tunnel_manager: Arc::new(TunnelManager::new(event_sender)),
                ws_stats_tx: broadcast::channel(16).0,
                app_config: Arc::new(RwLock::new(app_config)),
                config_path: base.join("config.json"),
                secrets_path: base.join("secrets.json"),
                api_addr: "127.0.0.1:8080".into(),
                monitor_addr: None,
                webrtc_sessions: WebrtcRegistry::default(),
                resource_state,
                static_caps: Arc::new(static_caps()),
                live_gpu: Arc::new(LiveUtilizationState::new()),
                standby_listeners: None,
                cellular_cache: Arc::new(crate::util::cellular::CellularCache::new()),
                starlink_cache: Arc::new(crate::util::starlink::StarlinkCache::new()),
                start_time: Instant::now(),
                manager_link: crate::manager::link_state::ManagerLinkState::new(true),
            };
            Self { dir, deps, event_rx, manager }
        }

        fn credentials(&self) -> SharedCredentials {
            LinkCredentials::shared(self.manager.clone())
        }

        /// Write the running config to the files, as an edge that has been
        /// running has them.
        async fn save(&self) {
            let config = self.deps.app_config.read().await.clone();
            crate::config::persistence::save_config_split(&self.deps.config_path, &self.deps.secrets_path, &config)
                .unwrap();
        }

        /// Make every later write of the file at `path` fail where it starts
        /// — its temporary sibling is a directory — and leave the other file
        /// writable. A full disk fails the bigger file alone the same way.
        fn block_writes_to(path: &Path) {
            std::fs::create_dir(path.with_extension("json.tmp")).unwrap();
        }

        /// What a restart would read: the secret in the files.
        fn secret_on_disk(&self) -> Option<String> {
            crate::config::persistence::load_config_split(&self.deps.config_path, &self.deps.secrets_path)
                .ok()?
                .manager?
                .node_secret
        }

        /// One session with `manager` playing the other end. Returns how the
        /// session ended and what `manager` returned.
        async fn session<F, Fut, R>(&mut self, creds: &SharedCredentials, manager: F) -> (Result<(), LinkError>, R)
        where
            F: FnOnce(Ws) -> Fut,
            Fut: std::future::Future<Output = R>,
        {
            let (edge_io, manager_io) = tokio::io::duplex(1 << 20);
            let edge_ws = WebSocketStream::from_raw_socket(edge_io, Role::Client, None).await;
            let manager_ws = answer(manager_io).await;
            let session = run_session(edge_ws, creds, &self.deps, &mut self.event_rx, None);
            tokio::time::timeout(secs(30), async { tokio::join!(session, manager(manager_ws)) })
                .await
                .expect("the session did not end")
        }

        /// Run the real reconnect loop. Each attempt gets a fresh in-memory
        /// connection, whose manager end comes out of the returned channel.
        /// The config directory is handed back so it outlives the loop.
        fn reconnect_loop(
            self,
        ) -> (impl std::future::Future<Output = ()>, mpsc::UnboundedReceiver<DuplexStream>, tempfile::TempDir) {
            let (manager_end, accepted) = mpsc::unbounded_channel();
            let connect = move |_url: String, _config: ManagerConfig| {
                let (edge_io, manager_io) = tokio::io::duplex(1 << 20);
                let _ = manager_end.send(manager_io);
                async move { Ok(WebSocketStream::from_raw_socket(edge_io, Role::Client, None).await) }
            };
            let Edge { dir, deps, event_rx, manager } = self;
            (manager_client_loop(manager, deps, event_rx, connect), accepted, dir)
        }
    }

    /// The manager's end of a connection the edge opened.
    async fn answer(io: DuplexStream) -> Ws {
        WebSocketStream::from_raw_socket(io, Role::Server, None).await
    }

    /// The next text frame from the edge, skipping anything else.
    async fn recv(ws: &mut Ws) -> serde_json::Value {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                Some(Ok(_)) => continue,
                other => panic!("the edge's connection ended: {other:?}"),
            }
        }
    }

    async fn send(ws: &mut Ws, value: serde_json::Value) {
        ws.send(Message::Text(value.to_string().into())).await.unwrap();
    }

    fn auth_ok() -> serde_json::Value {
        serde_json::json!({ "type": "auth_ok" })
    }

    /// What the manager answers a secret it does not hold.
    fn auth_error() -> serde_json::Value {
        serde_json::json!({ "type": "auth_error", "message": "Invalid node secret" })
    }

    fn register_ack() -> serde_json::Value {
        serde_json::json!({
            "type": "register_ack",
            "payload": { "node_id": "node-9", "node_secret": "issued-secret" }
        })
    }

    /// The manager's half of an authentication: answer `reply`, and return
    /// what the edge presented.
    async fn authenticate(ws: &mut Ws, reply: serde_json::Value) -> serde_json::Value {
        let auth = recv(ws).await;
        assert_eq!(auth["type"], "auth", "{auth}");
        send(ws, reply).await;
        auth["payload"].clone()
    }

    fn rotate_command(new_secret: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "command",
            "payload": {
                "command_id": "rotate-1",
                "action": { "type": "rotate_secret", "new_secret": new_secret }
            }
        })
    }

    /// Send `rotate_secret`, as `POST /api/v1/nodes/{id}/rotate-secret` does,
    /// and return the edge's acknowledgement.
    async fn rotate(ws: &mut Ws, new_secret: &str) -> serde_json::Value {
        send(ws, rotate_command(new_secret)).await;
        loop {
            let msg = recv(ws).await;
            if msg["type"] == "command_ack" && msg["payload"]["command_id"] == "rotate-1" {
                return msg["payload"].clone();
            }
        }
    }

    /// End the connection the way a reset does: the edge's read fails, so
    /// the session returns `Err`, not `Ok`. Then wait for the edge to hang up.
    async fn break_connection(mut ws: Ws) {
        use tokio::io::AsyncWriteExt;
        // A frame with every reserved bit set, which no peer may send.
        ws.get_mut().write_all(&[0xF1, 0x00]).await.unwrap();
        while let Some(Ok(_)) = ws.next().await {}
    }

    /// Wait until the edge would present `secret` at its next attempt. The
    /// rotation handler adopts a new secret once its acknowledgement has been
    /// written, which is a moment after the manager reads it.
    async fn presents(creds: &SharedCredentials, secret: &str) {
        tokio::time::timeout(secs(5), async {
            while lock_credentials(creds).config.node_secret.as_deref() != Some(secret) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the edge never came to present {secret}"));
    }

    // ── Credentials across reconnects ──────────────────────────────

    /// The edge used to save the rotated secret and acknowledge it — so the
    /// manager stored it — and go on presenting the old one, refused at every
    /// reconnect until a restart read the file. The connection is broken
    /// rather than closed, because a session that ends in `Err` is the path
    /// on which credentials handed back in the result were lost.
    #[tokio::test]
    async fn a_rotated_secret_is_presented_at_the_next_reconnect() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();

        let (ended, ack) = edge
            .session(&creds, |mut ws| async move {
                let shown = authenticate(&mut ws, auth_ok()).await;
                assert_eq!(shown["node_secret"], OLD);
                let ack = rotate(&mut ws, NEW).await;
                break_connection(ws).await;
                ack
            })
            .await;
        assert_eq!(ack["success"], true, "{ack}");
        assert_eq!(ended.unwrap_err().loss, LinkLoss::ConnectionError);
        assert_eq!(edge.secret_on_disk().as_deref(), Some(NEW));
        presents(&creds, NEW).await;

        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_ok()).await })
            .await;
        assert_eq!(shown["node_id"], "node-1");
        assert_eq!(shown["node_secret"], NEW, "the reconnect presented the secret the manager replaced");
        assert_eq!(edge.secret_on_disk().as_deref(), Some(NEW));
    }

    /// An acknowledgement the manager wrote off — read after its 10 s wait,
    /// or followed by a failed database write — leaves the manager on the old
    /// secret. The edge is refused once with the new one, falls back to the
    /// old one, and saves it, so a restart presents it too.
    #[tokio::test]
    async fn a_rotation_the_manager_did_not_store_falls_back_to_the_previous_secret() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();

        let (_, ack) = edge
            .session(&creds, |mut ws| async move {
                authenticate(&mut ws, auth_ok()).await;
                rotate(&mut ws, NEW).await
            })
            .await;
        assert_eq!(ack["success"], true, "{ack}");
        presents(&creds, NEW).await;

        let (ended, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_error()).await })
            .await;
        assert_eq!(shown["node_secret"], NEW, "the likelier secret goes first");
        assert_eq!(ended.unwrap_err().loss, LinkLoss::AuthRejected);

        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_ok()).await })
            .await;
        assert_eq!(shown["node_secret"], OLD, "the refused secret was presented again");
        assert_eq!(
            edge.secret_on_disk().as_deref(),
            Some(OLD),
            "a restart would present the secret the manager refused"
        );
        assert_eq!(
            edge.deps.app_config.read().await.manager.as_ref().unwrap().node_secret.as_deref(),
            Some(OLD)
        );

        // Settled: the next connection presents the accepted secret at once.
        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_ok()).await })
            .await;
        assert_eq!(shown["node_secret"], OLD);
    }

    /// When the acknowledgement could not even be written, the manager cannot
    /// have read it: the old secret stays first, the new one a fallback, and
    /// the files go straight back to the old one. The connection that failed
    /// may stay down — a manager outage, say — and a restart in that time
    /// must not present the new one.
    #[tokio::test]
    async fn an_acknowledgement_that_never_left_puts_the_previous_secret_back() {
        let edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();
        // A session that has already ended: nothing will write the answer.
        let (out_tx, out_rx) = mpsc::channel(1);
        drop(out_rx);
        rotate_node_secret(
            "rotate-1",
            &rotate_command(NEW)["payload"]["action"],
            &creds,
            &edge.deps.app_config,
            &edge.deps.config_path,
            &edge.deps.secrets_path,
            edge.deps.tunnel_manager.event_sender(),
            &out_tx,
        )
        .await;

        assert_eq!(edge.secret_on_disk().as_deref(), Some(OLD), "a restart would present a secret the manager never read");
        let mut held = lock_credentials(&creds);
        assert_eq!(held.config.node_secret.as_deref(), Some(OLD));
        held.rejected();
        assert_eq!(held.config.node_secret.as_deref(), Some(NEW), "the new secret is still a candidate");
    }

    /// A secret the edge cannot save is refused, and nothing changes:
    /// acknowledging it would have the manager store a secret the files do
    /// not hold, and the node would be locked out at its next restart.
    #[tokio::test]
    async fn a_secret_that_cannot_be_saved_is_refused_and_the_old_one_kept() {
        let edge = Edge::in_dir(tempfile::tempdir().unwrap(), "missing", manager_config(Some(OLD), None));
        let creds = edge.credentials();
        let (out_tx, mut out_rx) = mpsc::channel(1);
        rotate_node_secret(
            "rotate-1",
            &rotate_command(NEW)["payload"]["action"],
            &creds,
            &edge.deps.app_config,
            &edge.deps.config_path,
            &edge.deps.secrets_path,
            edge.deps.tunnel_manager.event_sender(),
            &out_tx,
        )
        .await;

        let ack: serde_json::Value = serde_json::from_str(&out_rx.recv().await.unwrap().json).unwrap();
        assert_eq!(ack["payload"]["success"], false, "{ack}");
        assert_eq!(ack["payload"]["error_code"], "config_persist_failed", "{ack}");
        // Saved before committed: the running config never took the secret.
        let running = edge.deps.app_config.read().await;
        assert_eq!(running.manager.as_ref().unwrap().node_secret.as_deref(), Some(OLD));
        let mut held = lock_credentials(&creds);
        assert_eq!(held.config.node_secret.as_deref(), Some(OLD));
        assert!(!held.accepted(), "a refused secret is not a candidate");
    }

    /// `secrets.json` alone decides what a restart presents, so a secret it
    /// took is acknowledged though `config.json` could not be rewritten. The
    /// two-file save used to call that a failure: the rotation was refused,
    /// the manager kept the old secret, and `secrets.json` held the new one,
    /// which the next restart presented and the manager refused for good.
    #[tokio::test]
    async fn a_secret_saved_beside_an_unwritable_config_json_is_acknowledged() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        edge.save().await;
        Edge::block_writes_to(&edge.deps.config_path);
        let creds = edge.credentials();

        let (_, ack) = edge
            .session(&creds, |mut ws| async move {
                authenticate(&mut ws, auth_ok()).await;
                rotate(&mut ws, NEW).await
            })
            .await;
        assert_eq!(ack["success"], true, "{ack}");
        assert_eq!(edge.secret_on_disk().as_deref(), Some(NEW));
        assert_eq!(
            edge.deps.app_config.read().await.manager.as_ref().unwrap().node_secret.as_deref(),
            Some(NEW),
            "the running config must hold what secrets.json holds"
        );
        presents(&creds, NEW).await;
        let mut held = lock_credentials(&creds);
        held.rejected();
        assert_eq!(held.config.node_secret.as_deref(), Some(OLD), "the previous secret is the fallback");
    }

    /// The other way round: `secrets.json` cannot take the secret while
    /// `config.json` could. Nothing a restart reads has changed, so the
    /// rotation is refused, and the running config and the credentials stay
    /// where the file is.
    #[tokio::test]
    async fn a_secret_secrets_json_cannot_take_is_refused_though_config_json_is_writable() {
        let edge = Edge::new(manager_config(Some(OLD), None));
        edge.save().await;
        Edge::block_writes_to(&edge.deps.secrets_path);
        let creds = edge.credentials();
        let (out_tx, mut out_rx) = mpsc::channel(1);
        rotate_node_secret(
            "rotate-1",
            &rotate_command(NEW)["payload"]["action"],
            &creds,
            &edge.deps.app_config,
            &edge.deps.config_path,
            &edge.deps.secrets_path,
            edge.deps.tunnel_manager.event_sender(),
            &out_tx,
        )
        .await;

        let ack: serde_json::Value = serde_json::from_str(&out_rx.recv().await.unwrap().json).unwrap();
        assert_eq!(ack["payload"]["success"], false, "{ack}");
        assert_eq!(ack["payload"]["error_code"], "config_persist_failed", "{ack}");
        assert_eq!(edge.secret_on_disk().as_deref(), Some(OLD));
        let running = edge.deps.app_config.read().await;
        assert_eq!(running.manager.as_ref().unwrap().node_secret.as_deref(), Some(OLD));
        let mut held = lock_credentials(&creds);
        assert_eq!(held.config.node_secret.as_deref(), Some(OLD));
        assert!(!held.accepted(), "a refused secret is not a candidate");
    }

    /// An acknowledgement that never left puts the previous secret back in
    /// `secrets.json` with `config.json` unwritable too, and the running
    /// config follows the file: a partial write used to leave the running
    /// config on the new secret and the file on the old, for the next
    /// unrelated config save to write the new one back.
    #[tokio::test]
    async fn a_rollback_beside_an_unwritable_config_json_leaves_the_running_config_on_the_file() {
        let edge = Edge::new(manager_config(Some(OLD), None));
        edge.save().await;
        Edge::block_writes_to(&edge.deps.config_path);
        let creds = edge.credentials();
        let (out_tx, out_rx) = mpsc::channel(1);
        drop(out_rx);
        rotate_node_secret(
            "rotate-1",
            &rotate_command(NEW)["payload"]["action"],
            &creds,
            &edge.deps.app_config,
            &edge.deps.config_path,
            &edge.deps.secrets_path,
            edge.deps.tunnel_manager.event_sender(),
            &out_tx,
        )
        .await;

        assert_eq!(edge.secret_on_disk().as_deref(), Some(OLD));
        assert_eq!(
            edge.deps.app_config.read().await.manager.as_ref().unwrap().node_secret.as_deref(),
            Some(OLD)
        );
    }

    /// A manager — or a proxy in front of one — that answers the auth frame
    /// with a close frame has closed the connection, as the end of the
    /// stream does. It used to be reported as a reply the edge could not
    /// read.
    #[tokio::test]
    async fn a_close_frame_during_auth_is_a_connection_error() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();
        let (ended, ()) = edge
            .session(&creds, |mut ws| async move {
                recv(&mut ws).await;
                ws.send(Message::Close(None)).await.unwrap();
                while let Some(Ok(_)) = ws.next().await {}
            })
            .await;
        let ended = ended.unwrap_err();
        assert_eq!(ended.loss, LinkLoss::ConnectionError, "{}", ended.reason);
    }

    /// Registration handed its credentials back in the session's `Ok` value:
    /// a reset after `register_ack` dropped them, and the edge presented its
    /// spent registration token until a restart.
    #[tokio::test]
    async fn a_registration_survives_an_errored_session() {
        let mut edge = Edge::new(manager_config(None, Some("one-time-token")));
        let creds = edge.credentials();

        let (ended, shown) = edge
            .session(&creds, |mut ws| async move {
                let shown = authenticate(&mut ws, register_ack()).await;
                break_connection(ws).await;
                shown
            })
            .await;
        assert_eq!(shown["registration_token"], "one-time-token");
        assert_eq!(ended.unwrap_err().loss, LinkLoss::ConnectionError);

        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_ok()).await })
            .await;
        assert_eq!(shown["node_id"], "node-9");
        assert_eq!(shown["node_secret"], "issued-secret");
        assert!(shown.get("registration_token").is_none(), "{shown}");
        assert_eq!(edge.secret_on_disk().as_deref(), Some("issued-secret"));
    }

    /// `secrets.json` alone decides what a restart presents after a
    /// registration, and that the registration closed the setup wizard. The
    /// node ID lived only in `config.json`, so one that could not be written
    /// left a restart with the issued secret and no node ID to present it with
    /// — and the registration token was spent. With the ID in `secrets.json`
    /// the node authenticated, but `config.json` still had the wizard open:
    /// the start minted a fresh token and, on the full disk that failed the
    /// registration's write, exited when it could not save it; with the disk
    /// freed, it served `/setup` on a registered node for good.
    #[tokio::test]
    async fn a_registration_beside_an_unwritable_config_json_authenticates_after_a_restart() {
        /// What `main` does at start before the manager link: load the
        /// files, then mint a setup token if the wizard is open without one.
        fn start(edge: &Edge) -> (AppConfig, Option<String>) {
            let mut config =
                crate::config::persistence::load_config_split(&edge.deps.config_path, &edge.deps.secrets_path)
                    .expect("the start reads its files");
            let minted = crate::setup::mint_setup_token(&edge.deps.config_path, &edge.deps.secrets_path, &mut config);
            (config, minted)
        }

        let mut edge = Edge::new(manager_config(None, Some("one-time-token")));
        // A fresh install: the wizard open, its first-boot token minted.
        edge.deps.app_config.write().await.setup_token = Some("first-boot-token".into());
        edge.save().await;
        Edge::block_writes_to(&edge.deps.config_path);
        let creds = edge.credentials();

        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, register_ack()).await })
            .await;
        assert_eq!(shown["registration_token"], "one-time-token");

        for disk in ["still full", "freed"] {
            if disk == "freed" {
                std::fs::remove_dir(edge.deps.config_path.with_extension("json.tmp")).unwrap();
            }
            let (restarted, minted) = start(&edge);
            assert_eq!(minted, None, "{disk}: the start minted a setup token");
            assert!(!restarted.setup_enabled, "{disk}: the wizard the registration closed is open");
            assert!(restarted.setup_token.is_none(), "{disk}");
            let shown = build_auth_message(restarted.manager.as_ref().unwrap())["payload"].clone();
            assert_eq!(shown["node_id"], "node-9", "{disk}: {shown}");
            assert_eq!(shown["node_secret"], "issued-secret", "{disk}: {shown}");
        }

        // Once `config.json` has been written since the registration, it
        // decides again: an operator re-opens the wizard by editing it.
        edge.save().await;
        let mut on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&edge.deps.config_path).unwrap()).unwrap();
        assert_eq!(on_disk["setup_enabled"], false);
        on_disk["setup_enabled"] = true.into();
        std::fs::write(&edge.deps.config_path, on_disk.to_string()).unwrap();
        let (reopened, minted) = start(&edge);
        assert!(reopened.setup_enabled, "the wizard an operator re-opened is closed");
        assert!(minted.is_some());
    }

    /// A `secrets.json` that cannot take the issued credentials is reported,
    /// and the running config keeps them, so the next save that succeeds
    /// writes them. There is no refusing them, as a rotation is refused: the
    /// manager has already spent the token.
    #[tokio::test]
    async fn a_registration_secrets_json_cannot_take_is_reported_and_kept_running() {
        let mut edge = Edge::new(manager_config(None, Some("one-time-token")));
        edge.save().await;
        Edge::block_writes_to(&edge.deps.secrets_path);

        persist_credentials(
            &edge.deps.app_config,
            &edge.deps.config_path,
            &edge.deps.secrets_path,
            "node-9",
            "issued-secret",
            edge.deps.tunnel_manager.event_sender(),
        )
        .await;

        let reported = std::iter::from_fn(|| edge.event_rx.try_recv().ok()).any(|e| {
            e.details.as_ref().is_some_and(|d| {
                d["error_code"] == "manager_credentials_not_saved" && d["during"] == "registration"
            })
        });
        assert!(reported, "a registration secrets.json could not take must be reported");
        let running = edge.deps.app_config.read().await.manager.clone().unwrap();
        assert_eq!(running.node_id.as_deref(), Some("node-9"));
        assert_eq!(running.node_secret.as_deref(), Some("issued-secret"));
        assert!(running.registration_token.is_none());

        std::fs::remove_dir(edge.deps.secrets_path.with_extension("json.tmp")).unwrap();
        edge.save().await;
        assert_eq!(edge.secret_on_disk().as_deref(), Some("issued-secret"));
    }

    /// A running config without a secret — what a `PUT /api/v1/config` of
    /// the masked `GET` body used to leave — does not change what the edge
    /// presents, which does not come from there: the next reconnect is
    /// unaffected. Read back from the running config, it would have presented
    /// no secret at all.
    #[tokio::test]
    async fn a_masked_config_does_not_change_what_the_edge_presents() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();
        edge.deps.app_config.write().await.mask_secrets();

        let (_, shown) = edge
            .session(&creds, |mut ws| async move { authenticate(&mut ws, auth_ok()).await })
            .await;
        assert_eq!(shown["node_secret"], OLD);
    }

    /// The reconnect loop itself, not only one session, carries what a
    /// session learned: the credentials outlive each attempt.
    #[tokio::test(start_paused = true)]
    async fn the_reconnect_loop_presents_a_rotated_secret_at_its_next_attempt() {
        let (client, mut accepted, _dir) = Edge::new(manager_config(Some(OLD), None)).reconnect_loop();
        let fake_manager = async {
            let mut ws = answer(accepted.recv().await.unwrap()).await;
            let shown = authenticate(&mut ws, auth_ok()).await;
            assert_eq!(shown["node_secret"], OLD);
            let ack = rotate(&mut ws, NEW).await;
            assert_eq!(ack["success"], true, "{ack}");
            break_connection(ws).await;

            // The loop waits out its backoff (on the paused clock) and dials again.
            let mut ws = answer(accepted.recv().await.unwrap()).await;
            authenticate(&mut ws, auth_ok()).await
        };
        let shown = tokio::time::timeout(secs(120), async {
            tokio::select! {
                () = client => panic!("the reconnect loop never returns"),
                shown = fake_manager => shown,
            }
        })
        .await
        .expect("the edge never dialled again");
        assert_eq!(shown["node_secret"], NEW, "the reconnect presented the secret the manager replaced");
    }

    // ── Liveness ───────────────────────────────────────────────────

    /// A manager that pings and then goes quiet — its task wedged, the
    /// connection still up — is dropped once the silence passes the limit
    /// its pings set, and the loop dials again. The silence ends a session
    /// that registered, so this also pins that the watchdog keeps what the
    /// session obtained: the redial presents the issued credentials.
    #[tokio::test(start_paused = true)]
    async fn a_manager_that_pings_then_goes_silent_is_dropped_and_redialled() {
        let (client, mut accepted, _dir) = Edge::new(manager_config(None, Some("one-time-token"))).reconnect_loop();
        let fake_manager = async {
            let ws = answer(accepted.recv().await.unwrap()).await;
            let (mut tx, mut rx) = ws.split();
            let auth = loop {
                if let Some(Ok(Message::Text(text))) = rx.next().await {
                    break serde_json::from_str::<serde_json::Value>(&text).unwrap();
                }
            };
            assert_eq!(auth["payload"]["registration_token"], "one-time-token");
            tx.send(Message::Text(register_ack().to_string().into())).await.unwrap();

            // Read everything the edge sends, so its writes never stall:
            // only the silence can end this session.
            let drain = async { while let Some(Ok(_)) = rx.next().await {} };
            // Two pings 15 s apart, then nothing: the manager goes quiet 30 s
            // from now, holding the connection open.
            let went_quiet = tokio::time::Instant::now() + secs(30);
            let pinging = async {
                for _ in 0..2 {
                    tokio::time::sleep(secs(15)).await;
                    tx.send(Message::Ping(Bytes::new())).await.unwrap();
                }
                std::future::pending::<()>().await
            };
            tokio::select! {
                () = drain => {}
                () = pinging => unreachable!(),
            }
            let hung_up_after = tokio::time::Instant::now() - went_quiet;
            assert!(
                hung_up_after > secs(90) && hung_up_after <= secs(90) + secs(5) + secs(1),
                "the edge hung up {hung_up_after:?} after the manager went quiet"
            );

            let mut ws = answer(accepted.recv().await.unwrap()).await;
            let shown = authenticate(&mut ws, auth_ok()).await;
            // The loss reaches the manager on the next session, named.
            let lost = loop {
                let msg = recv(&mut ws).await;
                if msg["type"] == "event" && msg["payload"]["details"]["error_code"] == "manager_silent" {
                    break msg["payload"].clone();
                }
            };
            (shown, lost)
        };
        let (shown, lost) = tokio::time::timeout(secs(600), async {
            tokio::select! {
                () = client => panic!("the reconnect loop never returns"),
                got = fake_manager => got,
            }
        })
        .await
        .expect("the edge never dropped the silent session");
        assert_eq!(shown["node_id"], "node-9");
        assert_eq!(shown["node_secret"], "issued-secret");
        assert_eq!(lost["message"], "Manager connection lost: manager went silent", "{lost}");
        assert_eq!(lost["details"]["url"], "wss://manager.test/ws/node", "{lost}");
        assert!(lost["details"]["reason"].as_str().unwrap().contains("Nothing heard"), "{lost}");
    }

    /// A manager that keeps pinging while the edge's own writes crawl — a
    /// starved uplink, the manager draining only now and then — is alive,
    /// and the session must stay up. With the reads in one of the session
    /// loop's branches, a loop parked in a slow write left the pings unread
    /// and the watchdog took the manager for dead: the session flapped.
    #[tokio::test(start_paused = true)]
    async fn a_session_whose_writes_are_slow_stays_up_while_the_manager_pings() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();
        // Small enough that the first health frame alone fills it.
        let (edge_io, manager_io) = tokio::io::duplex(1024);
        let edge_ws = WebSocketStream::from_raw_socket(edge_io, Role::Client, None).await;
        let mut ws = answer(manager_io).await;
        let session = run_session(edge_ws, &creds, &edge.deps, &mut edge.event_rx, None);

        let fake_manager = async {
            authenticate(&mut ws, auth_ok()).await;
            let mut drained = 0usize;
            // Eleven minutes: pings every 15 s throughout, the edge's frames
            // read for five seconds every 200 s and not at all in between —
            // each write waits up to 200 s, under the 300 s write bound.
            for minute_mark in 1..=44u32 {
                tokio::time::sleep(secs(15)).await;
                ws.send(Message::Ping(Bytes::new())).await.unwrap();
                if minute_mark % 13 == 0 {
                    let window = tokio::time::sleep(secs(5));
                    tokio::pin!(window);
                    loop {
                        tokio::select! {
                            () = &mut window => break,
                            frame = ws.next() => match frame {
                                Some(Ok(_)) => drained += 1,
                                other => panic!("the edge's connection ended: {other:?}"),
                            },
                        }
                    }
                }
            }
            drained
        };
        let drained = tokio::select! {
            ended = session => panic!("the session ended on a live manager: {ended:?}"),
            drained = fake_manager => drained,
        };
        assert!(drained > 0, "the edge never got a frame out");
    }

    /// A manager that never reads and never pings — its task wedged before
    /// its keepalive started, or one that predates the keepalive — leaves the
    /// silence watchdog unarmed for good. The write bound ends the session
    /// anyway; before it, the first write the socket could not take parked
    /// the session for ever.
    #[tokio::test(start_paused = true)]
    async fn a_manager_that_stops_reading_is_dropped_after_the_write_bound() {
        let mut edge = Edge::new(manager_config(Some(OLD), None));
        let creds = edge.credentials();
        let (edge_io, manager_io) = tokio::io::duplex(1024);
        let edge_ws = WebSocketStream::from_raw_socket(edge_io, Role::Client, None).await;
        let mut ws = answer(manager_io).await;
        let session = run_session(edge_ws, &creds, &edge.deps, &mut edge.event_rx, None);

        let fake_manager = async {
            authenticate(&mut ws, auth_ok()).await;
            // Hold the connection and read nothing more.
            std::future::pending::<()>().await
        };
        let started = tokio::time::Instant::now();
        let ended = tokio::time::timeout(secs(400), async {
            tokio::select! {
                ended = session => ended,
                () = fake_manager => unreachable!(),
            }
        })
        .await
        .expect("a manager that stopped reading parked the session");
        assert_eq!(ended.unwrap_err().loss, LinkLoss::WriteStalled);
        assert!(started.elapsed() >= link::WRITE_STALL_LIMIT);
    }

    /// The handshake backstop must never cancel the work that keeps what the
    /// manager issued. By the time a `register_ack` arrives the manager has
    /// spent the token; a registration cancelled while it waited on the
    /// config lock left the node with neither its token nor a secret —
    /// locked out even across a restart.
    #[tokio::test(start_paused = true)]
    async fn the_backstop_does_not_cancel_a_registration_waiting_on_the_config() {
        let edge = Edge::new(manager_config(None, Some("one-time-token")));
        let app_config = edge.deps.app_config.clone();
        let (config_path, secrets_path) = (edge.deps.config_path.clone(), edge.deps.secrets_path.clone());
        let (client, mut accepted, _dir) = edge.reconnect_loop();

        let fake_manager = async {
            let mut ws = answer(accepted.recv().await.unwrap()).await;
            let auth = recv(&mut ws).await;
            assert_eq!(auth["payload"]["registration_token"], "one-time-token");
            // Something else holds the config — a slow save on an SD card,
            // say — past the backstop's deadline.
            let held = app_config.write().await;
            send(&mut ws, register_ack()).await;
            tokio::time::sleep(link::HANDSHAKE_TIMEOUT * 2).await;
            assert!(accepted.try_recv().is_err(), "the backstop dropped the session and the edge redialled");
            drop(held);

            tokio::time::timeout(secs(10), async {
                while app_config.read().await.manager.as_ref().unwrap().node_secret.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the issued credentials never reached the running config");
            ws
        };
        let _ws = tokio::time::timeout(secs(600), async {
            tokio::select! {
                () = client => panic!("the reconnect loop never returns"),
                ws = fake_manager => ws,
            }
        })
        .await
        .expect("the registration never completed");
        let on_disk = crate::config::persistence::load_config_split(&config_path, &secrets_path)
            .unwrap()
            .manager
            .unwrap();
        assert_eq!(on_disk.node_id.as_deref(), Some("node-9"));
        assert_eq!(on_disk.node_secret.as_deref(), Some("issued-secret"));
        assert!(on_disk.registration_token.is_none());
    }

    // ── Thumbnails ─────────────────────────────────────────────────

    /// A thumbnail write the manager is not reading holds no lock on the
    /// stats maps. The scan used to iterate them across its writes, so a
    /// write waiting on the manager — up to `WRITE_STALL_LIMIT` — held a read
    /// guard on its flow's shard of both maps, and a flow starting or
    /// stopping on that shard blocked its thread until the write gave up.
    #[tokio::test]
    async fn a_stalled_thumbnail_write_holds_no_lock_on_the_stats() {
        use dashmap::try_result::TryResult;

        let edge = Edge::new(manager_config(Some(OLD), None));
        let stats = edge.deps.flow_manager.stats();
        let flow = stats.register_flow("flow-1".into(), "flow-1".into(), "rtp".into());
        let thumbnail = Arc::new(crate::stats::collector::ThumbnailAccumulator::new());
        thumbnail.store(bytes::Bytes::from(vec![0u8; 8192]));
        flow.per_input_thumbnails.insert("input-1".into(), thumbnail);

        // The manager's end is held open and never read, so the first frame,
        // far bigger than the pipe, cannot finish.
        let (edge_io, _manager_io) = tokio::io::duplex(1024);
        let (mut sink, _stream) = WebSocketStream::from_raw_socket(edge_io, Role::Client, None).await.split();
        let mut sent = HashMap::new();
        let send = send_pending_thumbnails(&edge.deps.flow_manager, &mut sent, &mut sink);
        tokio::pin!(send);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut send).await.is_err(),
            "the thumbnail write must be waiting on the manager"
        );

        assert!(
            matches!(stats.flow_stats.try_get_mut("flow-1"), TryResult::Present(_)),
            "the write holds the flows' map locked"
        );
        assert!(
            matches!(flow.per_input_thumbnails.try_get_mut("input-1"), TryResult::Present(_)),
            "the write holds the flow's per-input thumbnails locked"
        );
    }
}

#[cfg(test)]
mod psi_limit_tests {
    //! An assembly whose PAT or PMT would not fit the one TS packet the
    //! assembler sends each in, or with a shape the engine cannot play
    //! (`config::validation::AssemblyRefusal`), on the manager's commands
    //! that write one.
    use super::*;
    use crate::stats::collector::StatsCollector;

    /// An MPTS of `programs` programs of `streams` streams each from `input`.
    fn assembly(input: &str, programs: u16, streams: u16) -> FlowAssembly {
        serde_json::from_value(serde_json::json!({
            "kind": "mpts",
            "pcr_source": { "input_id": input, "pid": 256 },
            "programs": (0..programs).map(|p| serde_json::json!({
                "program_number": p + 1,
                "pmt_pid": 0x1000 + p,
                "streams": (0..streams).map(|i| serde_json::json!({
                    "source": { "type": "pid", "input_id": input, "source_pid": 256 + i },
                    "out_pid": 0x100 + 0x40 * p + i,
                    "stream_type": 27,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }))
        .expect("assembly fixture")
    }

    fn flow(id: &str, assembly: FlowAssembly) -> serde_json::Value {
        let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "enabled": false, "input_ids": ["a"], "output_ids": []
        }))
        .expect("flow fixture");
        flow.assembly = Some(assembly);
        serde_json::to_value(flow).expect("serialise")
    }

    /// `create_flow`, `update_flow`, `update_flow_assembly` and
    /// `update_config` refuse a PMT of 34 streams or a PAT of 43 programs
    /// with `command_ack.error_code` `pid_bus_psi_too_large`, nothing saved
    /// or started. They took it, and a swap was acked and saved while the
    /// assembler thread it reached panicked. A whole config that keeps such
    /// a flow the node already holds unchanged is taken, as the load takes
    /// it, and so is an `update_flow` of that flow that leaves its assembly
    /// alone: the flow is refused at its start.
    #[tokio::test]
    async fn the_commands_refuse_an_assembly_past_one_psi_packet_with_its_code() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let mut config = AppConfig {
            inputs: vec![serde_json::from_value(serde_json::json!({
                "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29923"
            }))
            .expect("input fixture")],
            ..Default::default()
        };
        // Held from before the limit, as a `config.json` loaded at boot.
        config.flows = vec![serde_json::from_value(flow("held", assembly("a", 1, 34))).expect("flow")];
        let current = config.clone();
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action_type: &str, action: serde_json::Value| {
            execute_command(
                action_type,
                &action,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let refused = |result: Result<Option<serde_json::Value>, CommandError>, what: &str| {
            let err = result.expect_err("refused");
            assert_eq!(err.code.as_deref(), Some("pid_bus_psi_too_large"), "{}", err.message);
            assert!(err.message.contains(what), "{}", err.message);
        };
        // The node's config, renamed, with `change` made to it.
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = current.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::json!({ "config": config })
        };

        let new_flow = flow("new", assembly("a", 1, 34));
        refused(run("create_flow", serde_json::json!({ "flow": new_flow })).await, "program 1 has 34 streams");
        let new_flow = flow("new", assembly("a", 43, 1));
        refused(run("create_flow", serde_json::json!({ "flow": new_flow })).await, "43 programs");
        let held = flow("held", assembly("a", 1, 35));
        refused(
            run("update_flow", serde_json::json!({ "flow_id": "held", "flow": held })).await,
            "program 1 has 35 streams",
        );
        refused(
            run("update_flow_assembly", serde_json::json!({ "flow_id": "held", "assembly": assembly("a", 2, 34) }))
                .await,
            "program 1 has 34 streams",
        );

        run("update_config", whole(&|_| {})).await.expect("a held flow left as it was is taken");
        assert_eq!(cfg.read().await.device_name.as_deref(), Some("renamed"));
        refused(
            run("update_config", whole(&|c| c.flows[0].assembly = Some(assembly("a", 1, 36)))).await,
            "program 1 has 36 streams",
        );
        let added: FlowConfig = serde_json::from_value(flow("new", assembly("a", 43, 1))).expect("flow");
        refused(run("update_config", whole(&|c| c.flows.push(added.clone()))).await, "43 programs");

        // An edit of the held flow that leaves its assembly as it is — a
        // rename here — is taken, as `update_config` takes it. It was
        // refused, so the flow could be neither renamed nor disabled through
        // `update_flow` without its assembly being fixed first.
        let mut renamed = flow("held", assembly("a", 1, 34));
        renamed["name"] = serde_json::json!("Held, renamed");
        run("update_flow", serde_json::json!({ "flow_id": "held", "flow": renamed }))
            .await
            .expect("an edit leaving the held assembly alone");

        let config = cfg.read().await;
        assert_eq!(config.flows.len(), 1, "nothing added");
        assert_eq!(config.flows[0].name, "Held, renamed");
        assert_eq!(config.flows[0].assembly, Some(assembly("a", 1, 34)), "the held flow as it was");
        assert!(fm.get_runtime("new").is_none() && fm.get_runtime("held").is_none());
    }

    /// One program whose slots read `sources` (JSON), out PIDs 0x200 up, the
    /// PCR source on PID 0x100 of `a`.
    fn unplayable(sources: serde_json::Value) -> FlowAssembly {
        let streams: Vec<_> = sources
            .as_array()
            .expect("slots")
            .iter()
            .enumerate()
            .map(|(i, source)| serde_json::json!({ "source": source, "out_pid": 0x200 + i, "stream_type": 27 }))
            .collect();
        serde_json::from_value(serde_json::json!({
            "kind": "spts",
            "pcr_source": { "input_id": "a", "pid": 0x100 },
            "programs": [{ "program_number": 1, "pmt_pid": 0x1000, "streams": streams }]
        }))
        .expect("assembly fixture")
    }

    /// A Hitless slot with an essence leg, a Switch slot with two legs on one
    /// input, and a PCR source only a Hitless slot's leg reads, which the
    /// engine refuses at the flow's start (or, the second, starts, and up to
    /// v0.119.0 played both legs of at once), are refused by `create_flow`,
    /// `update_flow`, `update_flow_assembly` and `update_config` with the
    /// engine's code on `command_ack.error_code`, nothing saved. They were
    /// acked and saved, and the flow went off air at its start. A held flow
    /// left as it was is taken, as the load takes it, and so is a swap or an
    /// edit that leaves its Switch slot of two legs on one input as it is.
    #[tokio::test]
    async fn the_commands_refuse_an_assembly_the_engine_cannot_play_with_its_code() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let pid = |input: &str, pid: u16| serde_json::json!({ "type": "pid", "input_id": input, "source_pid": pid });
        let essence = serde_json::json!({ "type": "essence", "input_id": "b", "kind": "video" });
        let shared = unplayable(serde_json::json!([{
            "type": "switch", "initial_input_id": "a", "legs": [pid("a", 0x100), pid("a", 0x101)]
        }]));
        let essence_leg = unplayable(serde_json::json!([{
            "type": "hitless", "primary": pid("a", 0x100), "backup": essence
        }]));
        let pcr_on_a_leg = unplayable(serde_json::json!([
            { "type": "hitless", "primary": pid("a", 0x100), "backup": pid("b", 0x100) },
            pid("b", 0x101)
        ]));
        let mut config = AppConfig {
            inputs: serde_json::from_value(serde_json::json!([
                { "id": "a", "name": "a", "type": "udp", "bind_addr": "127.0.0.1:29924" },
                { "id": "b", "name": "b", "type": "udp", "bind_addr": "127.0.0.1:29925" }
            ]))
            .expect("inputs fixture"),
            ..Default::default()
        };
        let flow = |id: &str, assembly: &FlowAssembly| {
            let mut flow: FlowConfig = serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "enabled": false, "input_ids": ["a", "b"], "output_ids": []
            }))
            .expect("flow fixture");
            flow.assembly = Some(assembly.clone());
            flow
        };
        // Held from before the refusal, as a `config.json` loaded at boot.
        config.flows = vec![flow("held", &shared)];
        let current = config.clone();
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action_type: &str, action: serde_json::Value| {
            execute_command(
                action_type,
                &action,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let refused = |result: Result<Option<serde_json::Value>, CommandError>, code: &str| {
            let err = result.expect_err("refused");
            assert_eq!(err.code.as_deref(), Some(code), "{}", err.message);
            assert!(err.message.ends_with(&format!("({code})")), "{}", err.message);
        };

        let new_flow = flow("new", &essence_leg);
        refused(run("create_flow", serde_json::json!({ "flow": new_flow })).await, "pid_bus_hitless_leg_not_pid");
        let held = flow("held", &pcr_on_a_leg);
        refused(
            run("update_flow", serde_json::json!({ "flow_id": "held", "flow": held })).await,
            "pid_bus_pcr_source_unresolved",
        );
        refused(
            run("update_flow_assembly", serde_json::json!({ "flow_id": "held", "assembly": essence_leg })).await,
            "pid_bus_hitless_leg_not_pid",
        );
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = current.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::json!({ "config": config })
        };
        refused(
            run("update_config", whole(&|c| c.flows[0].assembly = Some(pcr_on_a_leg.clone()))).await,
            "pid_bus_pcr_source_unresolved",
        );
        refused(
            run("update_config", whole(&|c| c.flows.push(flow("new", &shared)))).await,
            "pid_bus_switch_legs_share_input",
        );
        assert_eq!(cfg.read().await.device_name, None, "nothing saved");

        run("update_config", whole(&|_| {})).await.expect("a held flow left as it was is taken");
        let mut renamed = flow("held", &shared);
        renamed.name = "Held, renamed".into();
        run("update_flow", serde_json::json!({ "flow_id": "held", "flow": renamed }))
            .await
            .expect("an edit leaving the held assembly alone");
        {
            let config = cfg.read().await;
            assert_eq!(config.device_name.as_deref(), Some("renamed"));
            assert_eq!(config.flows.len(), 1, "nothing added");
            assert_eq!(config.flows[0].name, "Held, renamed");
            assert_eq!(config.flows[0].assembly, Some(shared.clone()), "the held flow as it was");
        }

        // A swap that keeps the held Switch slot as it is and adds another
        // passes the check, and reaches the running flow, which this one is
        // not; one that changes the held slot is refused for it.
        let beside = unplayable(serde_json::json!([
            { "type": "switch", "initial_input_id": "a", "legs": [pid("a", 0x100), pid("a", 0x101)] },
            pid("b", 0x102)
        ]));
        let err = run("update_flow_assembly", serde_json::json!({ "flow_id": "held", "assembly": beside }))
            .await
            .expect_err("not running");
        assert_eq!(err.code.as_deref(), Some("flow_not_running"), "{}", err.message);
        let reordered = unplayable(serde_json::json!([
            { "type": "switch", "initial_input_id": "a", "legs": [pid("a", 0x101), pid("a", 0x100)] }
        ]));
        refused(
            run("update_flow_assembly", serde_json::json!({ "flow_id": "held", "assembly": reordered })).await,
            "pid_bus_switch_legs_share_input",
        );
        // The same of an edit of the flow, and of a whole config.
        refused(
            run("update_flow", serde_json::json!({ "flow_id": "held", "flow": flow("held", &reordered) })).await,
            "pid_bus_switch_legs_share_input",
        );
        let mut pushed = cfg.read().await.clone();
        pushed.flows[0].assembly = Some(beside.clone());
        run("update_config", serde_json::json!({ "config": pushed })).await.expect("another slot added");
        assert_eq!(cfg.read().await.flows[0].assembly, Some(beside.clone()));
        let mut edited = cfg.read().await.flows[0].clone();
        edited.assembly = Some(shared.clone());
        run("update_flow", serde_json::json!({ "flow_id": "held", "flow": edited }))
            .await
            .expect("the slot beside it taken off");
        assert_eq!(cfg.read().await.flows[0].assembly, Some(shared));
    }
}

#[cfg(test)]
mod output_delay_range_tests {
    //! edge#235 on the WS commands that write an output: a `delay` outside
    //! its documented range is refused where the command brings or changes
    //! it, and one a stored output already holds is taken.
    use super::output_diff_live_flow_tests::fm;
    use super::*;
    use crate::config::models::OutputConfig;

    fn output(id: &str, name: &str, delay: serde_json::Value) -> OutputConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "type": "udp", "dest_addr": "127.0.0.1:29942", "delay": delay
        }))
        .expect("output fixture")
    }

    #[tokio::test]
    async fn the_commands_refuse_a_new_or_changed_delay_out_of_range() {
        let fm = fm();
        let tm = Arc::new(TunnelManager::new(fm.event_sender().clone()));
        let sixty_s = serde_json::json!({ "mode": "fixed", "ms": 60_000 });
        // Held from before the check, as a `config.json` loaded at boot.
        let cfg = Arc::new(RwLock::new(AppConfig {
            outputs: vec![output("held", "held", sixty_s.clone())],
            ..Default::default()
        }));
        let dir = tempfile::tempdir().expect("tempdir");
        let (config_path, secrets_path) = (dir.path().join("config.json"), dir.path().join("secrets.json"));
        let webrtc = WebrtcRegistry::default();
        let command = async |action_type: &str, action: serde_json::Value| {
            execute_command(action_type, &action, &fm, &tm, &cfg, &config_path, &secrets_path, &webrtc).await
        };
        let refused = |result: Result<Option<serde_json::Value>, CommandError>, what: &str| {
            let e = result.expect_err("refused");
            assert_eq!(e.code.as_deref(), Some("validation_error"));
            assert!(e.message.contains(what), "{}", e.message);
        };

        let new = serde_json::to_value(output("new", "new", sixty_s.clone())).expect("serialise");
        refused(command("create_output", serde_json::json!({ "output": new })).await, "0-10000 ms");
        let changed = output("held", "held", serde_json::json!({ "mode": "target_frames", "frames": 400.0 }));
        refused(
            command("update_output", serde_json::json!({ "output_id": "held", "output": changed })).await,
            "0.01-300",
        );
        let renamed = output("held", "renamed", sixty_s.clone());
        let taken = command("update_output", serde_json::json!({ "output_id": "held", "output": renamed })).await;
        assert!(taken.is_ok(), "an edit that leaves the delay alone: {:?}", taken.err().map(|e| e.message));

        let mut push = serde_json::to_value(&*cfg.read().await).expect("serialise");
        push["device_name"] = "renamed".into();
        let taken = command("update_config", serde_json::json!({ "config": push.clone() })).await;
        assert!(taken.is_ok(), "a held delay left as it was: {:?}", taken.err().map(|e| e.message));
        push["outputs"]
            .as_array_mut()
            .expect("outputs")
            .push(serde_json::to_value(output("new", "new", serde_json::json!({ "mode": "fixed", "ms": 10_001 }))).expect("serialise"));
        refused(command("update_config", serde_json::json!({ "config": push })).await, "Output 'new'");
        assert_eq!(cfg.read().await.outputs, vec![output("held", "renamed", sixty_s)], "nothing else saved");
    }
}

#[cfg(test)]
mod bond_rist_leg_tests {
    //! A bonded input or output whose `encryption_key` is set and that has a
    //! RIST leg, on the commands that write one.
    use super::*;
    use crate::config::validation::tests::{bonded_input, bonded_output};
    use crate::stats::collector::StatsCollector;

    /// `create_input`, `update_input`, `add_input`, `create_output`,
    /// `update_output` and `add_output` refuse such a bond with a
    /// `validation_error` naming the leg and `bond_rist_leg_unencrypted`,
    /// and `update_config` refuses one it adds or whose key or legs it
    /// changes, nothing saved. A whole config that keeps one the node
    /// already holds as it was is taken, as the load takes it: the bond is
    /// refused at its start.
    #[tokio::test]
    async fn the_commands_refuse_a_keyed_bond_with_a_rist_leg() {
        let (event_sender, _events) = crate::manager::events::event_channel();
        let fm = Arc::new(FlowManager::new(
            Arc::new(StatsCollector::new()),
            false,
            event_sender.clone(),
            Arc::new(SystemResourceState::new()),
            None,
            None,
            #[cfg(all(feature = "display", target_os = "linux"))]
            crate::display::claim_registry::DisplayClaimRegistry::new(),
            #[cfg(feature = "webrtc")]
            None,
        ));
        let tm = Arc::new(TunnelManager::new(event_sender));
        let mut config = AppConfig {
            // Held from before the rule, as a `config.json` loaded at boot.
            inputs: vec![bonded_input("in", true, true)],
            outputs: vec![bonded_output("out", true, true)],
            ..Default::default()
        };
        config.flows = vec![serde_json::from_value(serde_json::json!({
            "id": "f", "name": "f", "enabled": false, "input_ids": [], "output_ids": []
        }))
        .expect("flow fixture")];
        let held = config.clone();
        let cfg = Arc::new(RwLock::new(config));
        let dir = tempfile::tempdir().expect("tempdir");
        let run = async |action_type: &str, action: serde_json::Value| {
            execute_command(
                action_type,
                &action,
                &fm,
                &tm,
                &cfg,
                &dir.path().join("config.json"),
                &dir.path().join("secrets.json"),
                &WebrtcRegistry::default(),
            )
            .await
        };
        let refused = |result: Result<Option<serde_json::Value>, CommandError>, what: &str| {
            let err = result.expect_err("refused");
            assert_eq!(err.code.as_deref(), Some("validation_error"), "{}", err.message);
            assert!(err.message.contains("bond_rist_leg_unencrypted"), "{}", err.message);
            assert!(err.message.contains(what), "{}", err.message);
        };
        let as_json = |config: &AppConfig| serde_json::to_value(config).expect("serialise");

        let input = |id: &str| bonded_input(id, true, true);
        refused(run("create_input", serde_json::json!({ "input": input("new-in") })).await, "'new-in' RIST path");
        refused(
            run("update_input", serde_json::json!({ "input_id": "in", "input": input("in") })).await,
            "'in' RIST path",
        );
        refused(
            run("add_input", serde_json::json!({ "flow_id": "f", "input": input("new-in") })).await,
            "'new-in' RIST path",
        );
        let output = |id: &str| bonded_output(id, true, true);
        refused(run("create_output", serde_json::json!({ "output": output("new-out") })).await, "'new-out' RIST path");
        refused(
            run("update_output", serde_json::json!({ "output_id": "out", "output": output("out") })).await,
            "'out' RIST path",
        );
        refused(
            run("add_output", serde_json::json!({ "flow_id": "f", "output": output("new-out") })).await,
            "'new-out' RIST path",
        );
        assert_eq!(as_json(&*cfg.read().await), as_json(&held), "nothing saved");

        // The node's config, renamed, with `change` made to it.
        let whole = |change: &dyn Fn(&mut AppConfig)| {
            let mut config = held.clone();
            config.device_name = Some("renamed".into());
            change(&mut config);
            serde_json::json!({ "config": config })
        };
        refused(
            run("update_config", whole(&|c| c.outputs.push(output("new-out")))).await,
            "'new-out' RIST path",
        );
        let leg_renamed = |c: &mut AppConfig| {
            if let crate::config::models::InputConfig::Bonded(b) = &mut c.inputs[0].config {
                b.paths[1].name = "renamed".into();
            }
        };
        refused(run("update_config", whole(&leg_renamed)).await, "'in' RIST path 'renamed'");
        assert_eq!(as_json(&*cfg.read().await), as_json(&held), "nothing saved");

        run("update_config", whole(&|_| {})).await.expect("a held bond left as it was is taken");
        let config = cfg.read().await.clone();
        assert_eq!(config.device_name.as_deref(), Some("renamed"));
        assert_eq!(
            serde_json::to_value((&config.inputs, &config.outputs)).expect("serialise"),
            serde_json::to_value((&held.inputs, &held.outputs)).expect("serialise"),
            "the held bonds as they were"
        );
    }
}

#[cfg(test)]
mod take_refusal_tests {
    //! `activate_input` on an assembled flow whose assembler refuses the
    //! Take: the ack carries the refusal's code, and the active flags are
    //! neither changed nor written.
    use super::*;
    use crate::engine::ts_assembler::TakeRefused;

    /// Seed `catalogue` as if the input's PMT listed PID 256 as H.264 and PID
    /// 257 as `second`.
    fn seed(catalogue: &crate::engine::ts_psi_catalog::PsiCatalogStore, second: u8) {
        use crate::engine::ts_psi_catalog::*;
        let stream = |pid: u16, stream_type: u8| CatalogStream {
            pid,
            stream_type,
            codec: "test".to_string(),
            kind: CatalogStreamKind::Video,
            descriptors_hex: String::new(),
        };
        let program = CatalogProgram {
            program_number: 1,
            pmt_pid: 4096,
            pcr_pid: Some(256),
            streams: vec![stream(256, 27), stream(257, second)],
        };
        PsiCatalogStore::seed_for_test(catalogue, PsiCatalog { programs: vec![program], last_updated_us: 1 });
    }

    /// Flow `f1` over UDP inputs a and b on `port` and the one after it,
    /// `a` active, one program of two Switch slots with a leg on each,
    /// declared H.264.
    fn switched(port: u16) -> AppConfig {
        let legs = |pid: u16| {
            serde_json::json!({
                "type": "switch", "initial_input_id": "a",
                "legs": [
                    { "type": "pid", "input_id": "a", "source_pid": pid },
                    { "type": "pid", "input_id": "b", "source_pid": pid }
                ]
            })
        };
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "server": {"listen_addr": "127.0.0.1", "listen_port": 8080},
            "inputs": [
                { "id": "a", "name": "a", "active": true, "type": "udp",
                  "bind_addr": format!("127.0.0.1:{port}") },
                { "id": "b", "name": "b", "active": false, "type": "udp",
                  "bind_addr": format!("127.0.0.1:{}", port + 1) }
            ],
            "outputs": [],
            "flows": [{
                "id": "f1", "name": "f1", "input_ids": ["a", "b"], "output_ids": [],
                "assembly": {
                    "kind": "spts",
                    "pcr_source": { "input_id": "a", "pid": 256 },
                    "programs": [{ "program_number": 1, "pmt_pid": 4096, "streams": [
                        { "source": legs(256), "out_pid": 512, "stream_type": 27 },
                        { "source": legs(257), "out_pid": 513, "stream_type": 27 }
                    ] }]
                }
            }]
        }))
        .expect("config fixture")
    }

    #[tokio::test]
    async fn a_refused_take_acks_its_code_and_records_nothing() {
        let fm = super::output_diff_live_flow_tests::fm();
        let cfg = switched(42170);
        let runtime = fm.create_flow(cfg.resolve_flow(&cfg.flows[0]).expect("resolve")).await.expect("f1");
        let tm = Arc::new(TunnelManager::new(fm.event_sender().clone()));
        let cfg = Arc::new(RwLock::new(cfg));
        let dir = tempfile::tempdir().expect("tempdir");
        let checks = tokio::spawn({
            let fm = fm.clone();
            async move {
                for _ in 0..300 {
                    if runtime.stats.on_air.contains("a") {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let b = runtime.stats.per_input_counters.get("b").expect("b's counters").psi_catalog.clone();
                seed(&b, 0x24);
                let take = async || {
                    let action = serde_json::json!({ "flow_id": "f1", "input_id": "b" });
                    execute_command(
                        "activate_input",
                        &action,
                        &fm,
                        &tm,
                        &cfg,
                        &dir.path().join("config.json"),
                        &dir.path().join("secrets.json"),
                        &WebrtcRegistry::default(),
                    )
                    .await
                };
                let err = take().await.expect_err("refused");
                assert_eq!(err.code.as_deref(), Some(TakeRefused::STREAM_TYPE_MISMATCH), "{}", err.message);
                let active = |cfg: &AppConfig| -> Vec<bool> { cfg.inputs.iter().map(|i| i.active).collect() };
                assert_eq!(active(&*cfg.read().await), [true, false], "the flags as they were");
                assert!(!dir.path().join("config.json").exists(), "nothing written");
                assert_eq!(runtime.active_input_tx.borrow().as_str(), "a");

                seed(&b, 27);
                take().await.expect("the same Take, matched");
                assert_eq!(active(&*cfg.read().await), [false, true]);
                assert!(dir.path().join("config.json").exists());
            }
        });
        let outcome = checks.await;
        let _ = fm.destroy_flow("f1").await;
        if let Err(failed) = outcome {
            std::panic::resume_unwind(failed.into_panic());
        }
    }
}
