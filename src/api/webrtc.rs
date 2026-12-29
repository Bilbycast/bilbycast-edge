// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! WHIP/WHEP HTTP endpoint handlers for WebRTC signaling.
//!
//! Provides Axum route handlers for:
//! - `POST /api/v1/flows/{flow_id}/whip` — Accept WHIP publisher (SDP offer → answer)
//! - `DELETE /api/v1/flows/{flow_id}/whip/{session_id}` — Disconnect WHIP publisher
//! - `POST /api/v1/flows/{flow_id}/whep` — Accept WHEP viewer (SDP offer → answer)
//! - `DELETE /api/v1/flows/{flow_id}/whep/{session_id}` — Disconnect WHEP viewer
//!
//! All endpoints follow RFC 9725 (WHIP) and draft-ietf-wish-whep (WHEP)
//! signaling conventions: Content-Type: application/sdp, 201 Created with
//! Location header, Bearer token auth.
//!
//! Who may use a route is decided by [`handlers::whip_whep_auth`], one rule
//! for the offer and the session `DELETE` alike: a flow whose WHIP input (on
//! the `/whip` routes) or WHEP output (on `/whep`) carries a `bearer_token`
//! admits a request whose Bearer value is that token, and nothing else; one
//! without is held to the node's own API auth.

#[cfg(feature = "webrtc")]
pub mod handlers {
    use std::collections::HashMap;

    use axum::extract::{Extension, Path, Request, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::middleware::Next;
    use axum::response::{IntoResponse, Response};
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    use subtle::ConstantTimeEq;

    use super::registry::{AdmissionChanged, Signalling};
    use crate::api::server::AppState;

    /// The longest reason a refused offer's 400 carries in its body.
    const REFUSAL_BODY_MAX: usize = 256;

    /// The `201 Created` of an accepted offer. The flow id is percent-encoded
    /// into `Location`: it may hold any character, and a header value takes
    /// ASCII only.
    pub(crate) fn session_created(surface: &str, flow_id: &str, session_id: &str, answer_sdp: String) -> Response {
        const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
        let flow_id = utf8_percent_encode(flow_id, SEGMENT);
        (
            StatusCode::CREATED,
            [
                (header::CONTENT_TYPE, "application/sdp".to_string()),
                (header::LOCATION, format!("/api/v1/flows/{flow_id}/{surface}/{session_id}")),
            ],
            answer_sdp,
        )
            .into_response()
    }

    /// The response to a WHIP / WHEP offer that could not be answered. An
    /// offer at fault (`session::offer_was_at_fault`: it did not parse, str0m
    /// refused it or panicked on it, or it carries nothing to send) gets 400
    /// and a short text reason, as the relay answers; anything else is this
    /// end's fault and stays a bare 500. Every failure used to be the bare
    /// 500, so a client could not tell its own bad offer from an edge fault.
    /// The `webrtc_negotiation_panic` Warning is raised where the offer was
    /// negotiated, either way.
    ///
    /// Only this end's failure is logged at ERROR. An offer at fault is the
    /// client's doing — a browser offering VP8, say — and is a WARN; it was
    /// logged at ERROR too, so every such offer reached error-level alerting.
    pub(crate) fn offer_failed(kind: &str, flow_id: &str, err: &anyhow::Error) -> Response {
        if !crate::engine::webrtc::session::offer_was_at_fault(err) {
            tracing::error!("{kind} offer error for flow '{flow_id}': {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        tracing::warn!("{kind} offer refused for flow '{flow_id}': {err}");
        let mut reason = format!("{kind} offer refused: {err}");
        if reason.len() > REFUSAL_BODY_MAX {
            let mut end = REFUSAL_BODY_MAX;
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            reason.truncate(end);
        }
        reason.push('\n');
        (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            reason,
        )
            .into_response()
    }

    /// What [`whip_whep_auth`] admitted a request against: the flow's token,
    /// or `None` when the node's rule admitted it. An offer handler hands it
    /// to the registry, which forwards the offer only while the flow still
    /// carries that token ([`super::registry::AdmissionChanged`]).
    #[derive(Clone)]
    pub struct Admitted(Option<String>);

    /// Admission to one signalling surface's routes, the offer and the
    /// session `DELETE` alike, mounted per surface by `api::server`.
    ///
    /// A flow whose WHIP input (`surface` [`Signalling::Whip`]) or WHEP
    /// output ([`Signalling::Whep`]) carries a `bearer_token` admits a
    /// request whose Bearer value equals that token, compared in constant
    /// time, and no other: a node JWT is not that token and is refused, and
    /// the token needs no JWT beside it. A flow without one is held to the
    /// node's own API auth ([`crate::api::auth::auth_middleware`]: a valid JWT
    /// of any role when `server.auth` is on, open when it is off).
    ///
    /// This runs when the request's headers arrive, before an offer's body
    /// has been read, so the token it judged by goes with the request
    /// ([`Admitted`]) and is held against the flow again when the offer is
    /// forwarded: one whose flow was registered again meanwhile, with another
    /// token or none, is answered 401. A `DELETE` has no body to wait for.
    pub async fn whip_whep_auth(
        State((state, surface)): State<(AppState, Signalling)>,
        Path(params): Path<HashMap<String, String>>,
        mut req: Request,
        next: Next,
    ) -> Response {
        let flow_token = params
            .get("flow_id")
            .zip(state.webrtc_sessions.as_ref())
            .and_then(|(flow_id, registry)| registry.bearer_token(surface, flow_id));
        let Some(expected) = flow_token else {
            req.extensions_mut().insert(Admitted(None));
            return crate::api::auth::auth_middleware(State(state.auth_state.clone()), req, next)
                .await;
        };
        let presents_it = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(expected.as_bytes())));
        if !presents_it {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        req.extensions_mut().insert(Admitted(Some(expected)));
        next.run(req).await
    }

    /// POST /api/v1/flows/{flow_id}/whip — WHIP ingest endpoint.
    ///
    /// Accepts an SDP offer from a WHIP publisher (OBS, browser, etc.),
    /// creates a WebRTC session, and returns the SDP answer.
    pub async fn whip_offer(
        State(state): State<AppState>,
        Path(flow_id): Path<String>,
        Extension(admitted): Extension<Admitted>,
        headers: HeaderMap,
        body: String,
    ) -> Result<Response, StatusCode> {
        // Validate flow exists and is running
        if !state.flow_manager.is_running(&flow_id) {
            return Err(StatusCode::NOT_FOUND);
        }

        // Validate Content-Type
        if let Some(ct) = headers.get(header::CONTENT_TYPE)
            && ct.to_str().unwrap_or("") != "application/sdp" {
                return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }

        // The caller was admitted by `whip_whep_auth`; the offer is
        // forwarded only while the flow still carries the token it was
        // admitted against.
        // Create WebRTC session and process SDP offer
        let registry = state.webrtc_sessions.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let (answer_sdp, session_id) = match registry.handle_whip_offer(&flow_id, &body, admitted.0.as_deref()).await {
            Ok(answered) => answered,
            Err(e) if e.is::<AdmissionChanged>() => return Err(StatusCode::UNAUTHORIZED),
            // 400 with the reason for an offer at fault, else 500.
            Err(e) => return Ok(offer_failed("WHIP", &flow_id, &e)),
        };

        Ok(session_created("whip", &flow_id, &session_id, answer_sdp))
    }

    /// DELETE /api/v1/flows/{flow_id}/whip/{session_id} — Teardown WHIP session.
    ///
    /// Ends a WHIP session only: the caller was admitted on the flow's WHIP
    /// token, which says nothing about its WHEP viewers.
    pub async fn whip_delete(
        State(state): State<AppState>,
        Path((flow_id, session_id)): Path<(String, String)>,
    ) -> StatusCode {
        if let Some(ref registry) = state.webrtc_sessions {
            registry.remove_session(Signalling::Whip, &flow_id, &session_id);
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    }

    /// POST /api/v1/flows/{flow_id}/whep — WHEP playback endpoint.
    ///
    /// Accepts an SDP offer from a WHEP viewer (browser), creates a
    /// WebRTC session subscribed to the flow, and returns the SDP answer.
    pub async fn whep_offer(
        State(state): State<AppState>,
        Path(flow_id): Path<String>,
        Extension(admitted): Extension<Admitted>,
        headers: HeaderMap,
        body: String,
    ) -> Result<Response, StatusCode> {
        if !state.flow_manager.is_running(&flow_id) {
            return Err(StatusCode::NOT_FOUND);
        }

        if let Some(ct) = headers.get(header::CONTENT_TYPE)
            && ct.to_str().unwrap_or("") != "application/sdp" {
                return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }

        // Admitted and forwarded as a WHIP offer is.
        let registry = state.webrtc_sessions.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let (answer_sdp, session_id) = match registry.handle_whep_offer(&flow_id, &body, admitted.0.as_deref()).await {
            Ok(answered) => answered,
            Err(e) if e.is::<AdmissionChanged>() => return Err(StatusCode::UNAUTHORIZED),
            // 400 with the reason for an offer at fault, else 500.
            Err(e) => return Ok(offer_failed("WHEP", &flow_id, &e)),
        };

        Ok(session_created("whep", &flow_id, &session_id, answer_sdp))
    }

    /// DELETE /api/v1/flows/{flow_id}/whep/{session_id} — Teardown WHEP session.
    ///
    /// Ends a WHEP session only, as [`whip_delete`] a WHIP one.
    pub async fn whep_delete(
        State(state): State<AppState>,
        Path((flow_id, session_id)): Path<(String, String)>,
    ) -> StatusCode {
        if let Some(ref registry) = state.webrtc_sessions {
            registry.remove_session(Signalling::Whep, &flow_id, &session_id);
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        }
    }
}

// ── Session Registry ─────────────────────────────────────────────────────

#[cfg(feature = "webrtc")]
pub mod registry {
    use std::sync::Arc;

    use anyhow::Result;
    use dashmap::DashMap;
    use subtle::ConstantTimeEq;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    /// The two signalling surfaces: a flow's WHIP input and its WHEP output.
    /// Each has its own per-flow token and its own sessions.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Signalling {
        Whip,
        Whep,
    }

    impl Signalling {
        fn as_str(self) -> &'static str {
            match self {
                Signalling::Whip => "whip",
                Signalling::Whep => "whep",
            }
        }
    }

    /// Handle to a single WebRTC session (WHIP or WHEP).
    pub struct WebrtcSessionHandle {
        /// Cancellation token to stop this session's task.
        pub cancel: CancellationToken,
        /// The surface the session was opened on.
        pub session_type: Signalling,
    }

    /// Message sent from API handler to input/output task when a new session is created.
    pub struct NewSessionMsg {
        /// The SDP offer from the remote peer.
        pub offer_sdp: String,
        /// Channel to send back the SDP answer, session ID, and a
        /// per-session `CancellationToken` the session task listens to.
        /// The API layer holds that token and cancels it from
        /// [`WebrtcSessionRegistry::remove_session`] so DELETE /whip/... or
        /// DELETE /whep/... tears down the exact session rather than
        /// orphaning it.
        pub reply: tokio::sync::oneshot::Sender<Result<(String, String, CancellationToken)>>,
    }

    /// A flow's WHIP input or WHEP output as registered: the channel its
    /// offers go to and the `bearer_token` they must carry. The two are one
    /// entry, so an offer is forwarded only to the endpoint whose token it
    /// was checked against ([`WebrtcSessionRegistry::sender`]).
    struct Endpoint {
        tx: mpsc::Sender<NewSessionMsg>,
        bearer_token: Option<String>,
    }

    /// An offer whose flow's token is no longer the one it was admitted
    /// against: the flow's WHIP input or WHEP output was registered again,
    /// with another token or none, while the offer's body was on its way.
    /// The handler answers it 401, and the client offers again under the
    /// token now in force.
    #[derive(Debug)]
    pub struct AdmissionChanged;

    impl std::fmt::Display for AdmissionChanged {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("the flow's token changed after the request was admitted")
        }
    }

    impl std::error::Error for AdmissionChanged {}

    /// Registry of active WebRTC sessions, keyed by (flow_id, session_id).
    ///
    /// Stored in `AppState` and shared between API handlers and engine tasks.
    pub struct WebrtcSessionRegistry {
        /// Active sessions: key = "flow_id/session_id". Shared with the task
        /// that removes a WHEP viewer's entry when the viewer ends.
        sessions: Arc<DashMap<String, WebrtcSessionHandle>>,
        /// WHIP inputs: API handler → input task, with each one's token.
        /// Key = flow_id. Input tasks register here on startup.
        whip_inputs: DashMap<String, Endpoint>,
        /// WHEP outputs: API handler → output task, with each one's token.
        /// Key = flow_id. Output tasks register here on startup.
        whep_outputs: DashMap<String, Endpoint>,
    }

    impl WebrtcSessionRegistry {
        pub fn new() -> Self {
            Self {
                sessions: Arc::new(DashMap::new()),
                whip_inputs: DashMap::new(),
                whep_outputs: DashMap::new(),
            }
        }

        fn endpoints(&self, surface: Signalling) -> &DashMap<String, Endpoint> {
            match surface {
                Signalling::Whip => &self.whip_inputs,
                Signalling::Whep => &self.whep_outputs,
            }
        }

        /// Register a WHIP input channel for a flow.
        /// Called by `spawn_webrtc_input` when the flow starts.
        ///
        /// The flow's token is the one given, or none: the registration
        /// replaces the channel and the token together.
        pub fn register_whip_input(&self, flow_id: &str, tx: mpsc::Sender<NewSessionMsg>, bearer_token: Option<String>) {
            self.whip_inputs.insert(flow_id.to_string(), Endpoint { tx, bearer_token });
        }

        /// Register a WHEP output channel for a flow.
        /// Called by `spawn_webrtc_output` (WHEP server mode) when the output starts.
        /// The flow's token is replaced as [`Self::register_whip_input`]'s is.
        pub fn register_whep_output(&self, flow_id: &str, tx: mpsc::Sender<NewSessionMsg>, bearer_token: Option<String>) {
            self.whep_outputs.insert(flow_id.to_string(), Endpoint { tx, bearer_token });
        }

        /// Unregister all channels + sessions for a flow.
        ///
        /// Called on flow stop / destroy (via `FlowManager::destroy_flow`)
        /// so the registry doesn't hold dead `mpsc::Sender`s for flows
        /// that no longer exist. Without this, a browser pairing against
        /// the stale flow id would race on a closed channel — clean
        /// removal returns a 404-style "no WHIP input registered for
        /// flow" instead.
        pub fn unregister_flow(&self, flow_id: &str) {
            self.whip_inputs.remove(flow_id);
            self.whep_outputs.remove(flow_id);
            // Remove all sessions for this flow
            let prefix = format!("{}/", flow_id);
            self.sessions.retain(|k, _| !k.starts_with(&prefix));
        }

        /// Unregister only the WHIP-input entry for a flow. Used by
        /// `FlowRuntime::remove_input` when the input being hot-removed
        /// is the flow's WHIP-server input — leaves the flow's WHEP
        /// outputs (and their tokens) untouched.
        pub fn unregister_whip_input(&self, flow_id: &str) {
            self.whip_inputs.remove(flow_id);
        }

        /// The per-flow Bearer token a request on `surface` of a flow must
        /// present, if that flow's WHIP input or WHEP output carries one.
        pub fn bearer_token(&self, surface: Signalling, flow_id: &str) -> Option<String> {
            self.endpoints(surface).get(flow_id).and_then(|e| e.bearer_token.clone())
        }

        /// The channel to `flow_id`'s endpoint on `surface`, for an offer
        /// admitted against `admitted`: the flow token
        /// [`super::handlers::whip_whep_auth`] compared it with, `None` when
        /// the node's rule admitted it. The endpoint must still carry that
        /// token, else [`AdmissionChanged`]. The check and the channel come
        /// from one read of one entry, after the offer's body has arrived.
        fn sender(
            &self,
            surface: Signalling,
            flow_id: &str,
            admitted: Option<&str>,
        ) -> Result<mpsc::Sender<NewSessionMsg>> {
            let endpoint = self.endpoints(surface).get(flow_id).ok_or_else(|| match surface {
                Signalling::Whip => anyhow::anyhow!("No WHIP input registered for flow '{}'", flow_id),
                Signalling::Whep => anyhow::anyhow!("No WHEP output registered for flow '{}'", flow_id),
            })?;
            let unchanged = match (endpoint.bearer_token.as_deref(), admitted) {
                (None, None) => true,
                (Some(held), Some(admitted)) => bool::from(held.as_bytes().ct_eq(admitted.as_bytes())),
                _ => false,
            };
            if !unchanged {
                return Err(AdmissionChanged.into());
            }
            Ok(endpoint.tx.clone())
        }

        /// Handle a WHIP offer: forward to the input task and wait for the answer.
        /// `admitted` is the token the offer was admitted against
        /// ([`Self::sender`]).
        pub async fn handle_whip_offer(
            &self,
            flow_id: &str,
            offer_sdp: &str,
            admitted: Option<&str>,
        ) -> Result<(String, String)> {
            let tx = self.sender(Signalling::Whip, flow_id, admitted)?;

            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(NewSessionMsg {
                offer_sdp: offer_sdp.to_string(),
                reply: reply_tx,
            }).await.map_err(|_| anyhow::anyhow!("WHIP input task not responding"))?;

            let (answer, session_id, session_cancel) = reply_rx.await
                .map_err(|_| anyhow::anyhow!("WHIP input task dropped reply"))??;

            // Track session. `session_cancel` is the token the engine session
            // task is listening on, so cancelling it from remove_session()
            // actually terminates the RTCPeerConnection instead of leaking it.
            let key = format!("{}/{}", flow_id, session_id);
            self.sessions.insert(key, WebrtcSessionHandle {
                cancel: session_cancel,
                session_type: Signalling::Whip,
            });

            Ok((answer, session_id))
        }

        /// Handle a WHEP offer: forward to the output task and wait for the answer.
        /// `admitted` as for [`Self::handle_whip_offer`].
        pub async fn handle_whep_offer(
            &self,
            flow_id: &str,
            offer_sdp: &str,
            admitted: Option<&str>,
        ) -> Result<(String, String)> {
            let tx = self.sender(Signalling::Whep, flow_id, admitted)?;

            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(NewSessionMsg {
                offer_sdp: offer_sdp.to_string(),
                reply: reply_tx,
            }).await.map_err(|_| anyhow::anyhow!("WHEP output task not responding"))?;

            let (answer, session_id, session_cancel) = reply_rx.await
                .map_err(|_| anyhow::anyhow!("WHEP output task dropped reply"))??;

            let key = format!("{}/{}", flow_id, session_id);
            self.sessions.insert(key.clone(), WebrtcSessionHandle {
                cancel: session_cancel.clone(),
                session_type: Signalling::Whep,
            });
            // The viewer's task cancels this token however it ends — the
            // setup deadline, ICE giving up, a DTLS close — so its entry
            // goes with it. Only a DELETE removed one before, and departed
            // viewers are the ones that send none: each was held until the
            // flow stopped. (Cancelled already, the entry goes at once.)
            let sessions = self.sessions.clone();
            tokio::spawn(async move {
                session_cancel.cancelled().await;
                if sessions.remove(&key).is_some() {
                    tracing::debug!("WHEP session {key} ended; removed");
                }
            });

            Ok((answer, session_id))
        }

        /// End and remove a session of `surface`. A session of the other
        /// surface under that id is left alone: a caller admitted on one
        /// surface's token may not end the other's sessions.
        pub fn remove_session(&self, surface: Signalling, flow_id: &str, session_id: &str) {
            let key = format!("{}/{}", flow_id, session_id);
            if let Some((_, handle)) = self.sessions.remove_if(&key, |_, h| h.session_type == surface) {
                handle.cancel.cancel();
                tracing::info!(
                    "Removed {} session {}/{}",
                    handle.session_type.as_str(),
                    flow_id,
                    session_id
                );
            }
        }

        /// Count active sessions for a flow.
        /// Retained for future monitoring/diagnostics use.
        #[allow(dead_code)]
        pub fn session_count(&self, flow_id: &str) -> usize {
            let prefix = format!("{}/", flow_id);
            self.sessions.iter().filter(|e| e.key().starts_with(&prefix)).count()
        }
    }
}

#[cfg(all(test, feature = "webrtc"))]
mod tests {
    use super::handlers::{offer_failed, session_created};
    use super::registry::WebrtcSessionRegistry;
    use axum::http::StatusCode;
    use std::sync::Arc;

    const CHROME_WHEP_OFFER: &str = include_str!("../engine/webrtc/testdata/chrome124-whep-recvonly.sdp");
    const RTX_REPAIRING_TWO_PTS: &str = include_str!("../engine/webrtc/testdata/rtx-repairing-two-pts.sdp");

    async fn body(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// A flow made over the edge's own REST API may be named in any script, and
    /// `http` refuses a header value that is not ASCII.
    #[tokio::test]
    async fn an_accepted_offer_names_its_session_whatever_the_flow_id_holds() {
        for (flow_id, segment) in [("flow-1_a.b", "flow-1_a.b"), ("studio-é 2", "studio-%C3%A9%202")] {
            let resp = session_created("whip", flow_id, "s1", "v=0\r\n".into());
            assert_eq!(resp.status(), StatusCode::CREATED);
            assert_eq!(
                resp.headers()[axum::http::header::LOCATION],
                format!("/api/v1/flows/{segment}/whip/s1").as_str()
            );
            assert_eq!(resp.headers()[axum::http::header::CONTENT_TYPE], "application/sdp");
            assert_eq!(body(resp).await, "v=0\r\n");
        }
    }

    /// An offer the WHEP output could not answer for its own fault — it does
    /// not parse (str0m's parser also refuses one whose RTX PT repairs two
    /// PTs; str0m up to 0.24 panicked on it instead) — comes back 400 with a
    /// short text reason, as the relay answers it; one this end failed is
    /// still a bare 500. Every failure used to be the bare 500, empty-bodied.
    #[tokio::test]
    async fn an_offer_at_fault_is_answered_400_with_its_reason() {
        let config: crate::config::models::WebrtcOutputConfig = serde_json::from_value(serde_json::json!({
            "id": "whep-out",
            "name": "WHEP",
            "mode": "whep_server",
            "public_ip": "127.0.0.1",
        }))
        .unwrap();
        let (broadcast_tx, _keep) = tokio::sync::broadcast::channel(16);
        let stats = Arc::new(crate::stats::collector::OutputStatsAccumulator::new(
            "whep-out".into(),
            "WHEP".into(),
            "webrtc".into(),
        ));
        let cancel = tokio_util::sync::CancellationToken::new();
        let (session_tx, session_rx) = tokio::sync::mpsc::channel(4);
        let (events, _raised) = crate::manager::events::event_channel();
        let task = crate::engine::output_webrtc::spawn_webrtc_output(
            config, &broadcast_tx, stats, cancel.clone(), Some(session_rx), events, "flow-a".into(), false,
        );
        let registry = WebrtcSessionRegistry::new();
        registry.register_whep_output("flow-a", session_tx, None);

        for (offer, reason) in [
            ("v=0\r\nnot an offer\r\n", "SDP parse error"),
            (RTX_REPAIRING_TWO_PTS, "SDP parse error: the offer is not valid SDP"),
        ] {
            let err = registry.handle_whep_offer("flow-a", offer, None).await.unwrap_err();
            let resp = offer_failed("WHEP", "flow-a", &err);
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{err}");
            assert_eq!(resp.headers()["content-type"], "text/plain; charset=utf-8");
            let text = body(resp).await;
            assert!(text.starts_with("WHEP offer refused: ") && text.contains(reason), "{text}");
            assert!(text.len() <= 257, "{} bytes", text.len());
            // str0m's parse error names a heap address of this process
            // (`PointerOffset(0x…)`) and spans several lines of parser
            // internals: it stays in the log, and the body says what it is.
            assert!(
                !text.contains("0x") && !text.contains("PointerOffset"),
                "{text}"
            );
            assert_eq!(text.lines().count(), 1, "{text}");
        }
        let err = registry
            .handle_whep_offer("flow-a", "v=0\r\nbogus\r\n", None)
            .await
            .unwrap_err();
        assert_eq!(
            body(offer_failed("WHEP", "flow-a", &err)).await,
            "WHEP offer refused: SDP parse error: the offer is not valid SDP\n"
        );
        assert!(registry.handle_whep_offer("flow-a", CHROME_WHEP_OFFER, None).await.is_ok());

        // Not the offer's fault: no WHEP output on this flow.
        let err = registry.handle_whep_offer("flow-b", CHROME_WHEP_OFFER, None).await.unwrap_err();
        let resp = offer_failed("WHEP", "flow-b", &err);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body(resp).await.is_empty());

        // A long reason is cut short, on a character boundary.
        let long = anyhow::Error::from(crate::engine::webrtc::session::OfferRefused("é".repeat(400)));
        let text = body(offer_failed("WHIP", "flow-a", &long)).await;
        assert!(text.len() <= 257 && text.ends_with('\n'), "{} bytes", text.len());
        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
    }

    /// Registering a flow's WHIP input or WHEP output again replaces its
    /// token, a `None` included, and leaves the other surface's alone.
    #[test]
    fn registering_again_replaces_the_flows_token() {
        use super::registry::Signalling;
        let registry = WebrtcSessionRegistry::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        registry.register_whip_input("f1", tx.clone(), Some("old".into()));
        registry.register_whep_output("f1", tx.clone(), Some("viewers".into()));
        assert_eq!(registry.bearer_token(Signalling::Whip, "f1").as_deref(), Some("old"));

        registry.register_whip_input("f1", tx.clone(), Some("new".into()));
        assert_eq!(registry.bearer_token(Signalling::Whip, "f1").as_deref(), Some("new"));
        registry.register_whip_input("f1", tx.clone(), None);
        assert_eq!(registry.bearer_token(Signalling::Whip, "f1"), None);
        assert_eq!(
            registry.bearer_token(Signalling::Whep, "f1").as_deref(),
            Some("viewers"),
            "the WHEP output's token is its own"
        );
        registry.register_whep_output("f1", tx, None);
        assert_eq!(registry.bearer_token(Signalling::Whep, "f1"), None);
    }

    /// Formatted `tracing` output, collected for a test to read.
    #[derive(Clone)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// An offer refused for its own fault — the client's doing, a browser
    /// offering VP8 — is logged at WARN; a failure of this end's at ERROR.
    /// Both were logged at ERROR, so every refused offer reached
    /// error-level alerting.
    #[test]
    fn only_this_ends_failure_is_logged_as_an_error() {
        let captured = Capture(Arc::new(std::sync::Mutex::new(Vec::new())));
        let subscriber = || {
            let writer = captured.clone();
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_max_level(tracing::Level::TRACE)
                    .with_ansi(false)
                    .finish(),
            )
        };
        let refused = anyhow::Error::from(crate::engine::webrtc::session::OfferRefused(
            "it accepts no H.264 video".into(),
        ));
        let ours = anyhow::anyhow!("WHEP output task dropped reply");

        // A first pass registers both callsites against a subscriber: one
        // first hit by a parallel test with none installed can cache "never"
        // process-wide (see the RTMP server's stream-key log test).
        drop({
            let warm = subscriber();
            let _ = offer_failed("WHEP", "flow-a", &refused);
            let _ = offer_failed("WHEP", "flow-a", &ours);
            warm
        });
        let _guard = subscriber();
        let logged = |err: &anyhow::Error| {
            captured.0.lock().unwrap().clear();
            let _ = offer_failed("WHEP", "flow-a", err);
            String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned()
        };

        let text = logged(&refused);
        assert!(text.contains("WARN") && text.contains("it accepts no H.264 video"), "{text}");
        assert!(!text.contains("ERROR"), "{text}");
        let text = logged(&ours);
        assert!(text.contains("ERROR") && text.contains("dropped reply"), "{text}");
    }
}
