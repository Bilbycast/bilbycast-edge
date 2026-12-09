// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! REST API handlers for IP tunnel management.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;

use crate::config::persistence::save_config_split_async;
use crate::tunnel::TunnelConfig;

use super::auth::RequireAdmin;
use super::server::AppState;

/// GET /api/v1/tunnels — list all active tunnels.
pub async fn list_tunnels(State(state): State<AppState>) -> impl IntoResponse {
    let tunnels = state.tunnel_manager.list_tunnels();
    Json(serde_json::json!({ "tunnels": tunnels }))
}

/// GET /api/v1/tunnels/:id — get tunnel status.
pub async fn get_tunnel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.tunnel_manager.tunnel_status(&id) {
        Some(status) => Json(serde_json::json!(status)).into_response(),
        None => (StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": "Tunnel not found" }))).into_response(),
    }
}

/// POST /api/v1/tunnels — create a new tunnel.
///
/// On success the tunnel is also written into the in-memory `AppConfig` and
/// persisted to `config.json` (and any secrets to `secrets.json`) so it
/// survives an edge restart — mirroring the manager WS `create_tunnel` path
/// and the inputs/outputs REST handlers. Without this the local REST create
/// is non-durable: the tunnel would vanish on the next restart.
///
/// **Auth:** admin. An upsert by id re-points a running tunnel, so a `monitor`
/// token is refused 403 before the body is parsed.
///
/// Each tunnel secret the body leaves out (`GET /api/v1/config` shows none)
/// or sends `null` keeps the one the tunnel of that id holds
/// ([`TunnelConfig::keep_held_secrets`]). The result is then validated, a
/// direct tunnel's `tunnel_psk` included
/// ([`validate_tunnel_write`](crate::config::validation::validate_tunnel_write)),
/// and refused 400 before the running tunnel is touched.
pub async fn create_tunnel(
    State(state): State<AppState>,
    _admin: RequireAdmin,
    Json(mut config): Json<TunnelConfig>,
) -> impl IntoResponse {
    // Cheap pre-check so an obviously-clashing tunnel never reaches the runtime
    // at all (NOT authoritative — see the re-check below), plus a snapshot of
    // the definition this upsert may be replacing, so a losing race can put the
    // previous tunnel back.
    let replaced_tunnel = {
        let cfg = state.config.read().await;
        let held = cfg.tunnels.iter().find(|t| t.id == config.id).cloned();
        config.keep_held_secrets(held.as_ref());
        if let Err(e) = crate::config::validation::validate_tunnel_write(&config) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        if let Err(e) =
            crate::config::validation::validate_port_conflicts_with_tunnel(&cfg, &config)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
        held
    };
    let persisted = config.clone();
    match state.tunnel_manager.create_tunnel(config).await {
        Ok(()) => {
            let mut cfg = state.config.write().await;
            // Authoritative check, atomic with the upsert below because it runs
            // under the same write guard. The pre-check released its read guard
            // before `create_tunnel().await`, so on its own it cannot stop this
            // request and a concurrent one from both passing and both persisting
            // the config.json that refuses to boot.
            if let Err(e) = crate::config::validation::validate_port_conflicts_with_tunnel(
                &cfg, &persisted,
            ) {
                drop(cfg);
                if let Err(rollback) = state.tunnel_manager.destroy_tunnel(&persisted.id).await {
                    tracing::warn!(
                        "Failed to tear down tunnel '{}' after a losing port-conflict \
                         race: {rollback}",
                        persisted.id
                    );
                }
                if let Some(prev) = replaced_tunnel
                    && let Err(restore) = state.tunnel_manager.create_tunnel(prev).await
                {
                    tracing::error!(
                        "Rolled back tunnel '{}' but could not restore its previous \
                         definition — runtime and config.json now disagree until \
                         restart: {restore}",
                        persisted.id
                    );
                }
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": e.to_string() })),
                )
                    .into_response();
            }
            // Upsert by id (replace an existing entry, else append).
            cfg.tunnels.retain(|t| t.id != persisted.id);
            cfg.tunnels.push(persisted);
            if let Err(e) = save_config_split_async(
                state.config_path.clone(),
                state.secrets_path.clone(),
                cfg.clone(),
            )
            .await
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("tunnel created but config persist failed: {e}") })),
                )
                    .into_response();
            }
            (StatusCode::CREATED, Json(serde_json::json!({ "status": "created" }))).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": e.to_string() }))).into_response(),
    }
}

/// DELETE /api/v1/tunnels/:id — destroy a tunnel.
///
/// On success the tunnel is also removed from the in-memory `AppConfig` and the
/// change persisted to `config.json`, so the removal is not resurrected on the
/// next restart (mirrors the manager WS `delete_tunnel` path).
///
/// **Auth:** admin. A `monitor` token is refused 403 before the tunnel is
/// touched.
pub async fn delete_tunnel(
    State(state): State<AppState>,
    _admin: RequireAdmin,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Idempotent: a tunnel that already self-evicted from the runtime registry
    // (e.g. a connect failure) returns Ok(false) from destroy_tunnel rather than
    // erroring, so we still reconcile it out of config.json and persist. Without
    // this an orphaned config entry could never be deleted via REST and would
    // resurrect on the next restart.
    let was_live = match state.tunnel_manager.destroy_tunnel(&id).await {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };
    let mut cfg = state.config.write().await;
    let before = cfg.tunnels.len();
    cfg.tunnels.retain(|t| t.id != id);
    let removed_from_config = cfg.tunnels.len() != before;
    if (was_live || removed_from_config)
        && let Err(e) = save_config_split_async(
            state.config_path.clone(),
            state.secrets_path.clone(),
            cfg.clone(),
        )
        .await
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("tunnel destroyed but config persist failed: {e}") })),
            )
                .into_response();
        }
    Json(serde_json::json!({
        "status": "deleted",
        "was_live": was_live,
        "removed_from_config": removed_from_config
    }))
    .into_response()
}

#[cfg(test)]
pub(crate) mod tests {
    //! `POST /api/v1/tunnels` upserting a tunnel that is running. The
    //! fixtures serve the manager's `create_tunnel` tests too.

    use super::*;
    use crate::api::server::browser_origin_tests::test_state;

    /// A loopback address no tunnel peer or relay answers on.
    const NOBODY: &str = "127.0.0.1:9";

    /// A loopback address no other test is using.
    pub(crate) fn free_addr() -> String {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        socket.local_addr().expect("local_addr").to_string()
    }

    /// A direct egress tunnel (QUIC) from `local_addr` towards [`NOBODY`],
    /// with `psk`.
    pub(crate) fn direct(id: &str, local_addr: &str, name: &str, psk: Option<&str>) -> TunnelConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "protocol": "udp", "mode": "direct",
            "direction": "egress", "local_addr": local_addr,
            "peer_addr": NOBODY, "tunnel_psk": psk,
        }))
        .expect("tunnel fixture")
    }

    /// `tunnel` carrying the end-to-end key `key`.
    pub(crate) fn keyed(mut tunnel: TunnelConfig, key: &str) -> TunnelConfig {
        tunnel.tunnel_encryption_key = Some(key.to_string());
        tunnel
    }

    /// A relay ingress tunnel (QUIC) to `local_addr` from the relay [`NOBODY`].
    pub(crate) fn relay(id: &str, local_addr: &str) -> TunnelConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": "relayed", "protocol": "udp", "mode": "relay",
            "direction": "ingress", "local_addr": local_addr,
            "relay_addrs": [NOBODY], "tunnel_encryption_key": "ab".repeat(32),
        }))
        .expect("tunnel fixture")
    }

    /// `tunnel` running, and held in the node's config.
    async fn running(state: &AppState, tunnel: TunnelConfig) {
        state.config.write().await.tunnels.push(tunnel.clone());
        state.tunnel_manager.create_tunnel(tunnel).await.expect("the tunnel starts");
    }

    async fn post(state: &AppState, tunnel: TunnelConfig) -> (StatusCode, String) {
        let resp = create_tunnel(State(state.clone()), RequireAdmin, Json(tunnel)).await.into_response();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// An upsert of a running direct tunnel built from `GET /api/v1/config`,
    /// which shows none of its secrets, keeps them all — the PSK and the
    /// end-to-end key alike — and the tunnel runs on the edit.
    #[tokio::test]
    async fn an_upsert_without_the_secrets_keeps_them() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_state(dir.path());
        let id = uuid::Uuid::new_v4().to_string();
        let local = free_addr();
        let key = "ab".repeat(32);
        running(&state, keyed(direct(&id, &local, "before", Some("held-psk")), &key)).await;

        let mut shown = crate::config::models::AppConfig {
            tunnels: vec![keyed(direct(&id, &local, "after", Some("held-psk")), &key)],
            ..Default::default()
        };
        shown.mask_secrets();
        let edit = shown.tunnels.remove(0);
        assert_eq!(
            (edit.tunnel_psk.as_deref(), edit.tunnel_encryption_key.as_deref()),
            (None, None),
            "GET shows no tunnel secret"
        );

        let (status, body) = post(&state, edit).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let status = state.tunnel_manager.tunnel_status(&id).expect("the tunnel runs");
        assert_eq!(status.name, "after");
        let cfg = state.config.read().await;
        assert_eq!(cfg.tunnels.len(), 1);
        assert_eq!(cfg.tunnels[0].name, "after");
        assert_eq!(cfg.tunnels[0].tunnel_psk.as_deref(), Some("held-psk"));
        assert_eq!(cfg.tunnels[0].tunnel_encryption_key.as_deref(), Some(key.as_str()));
        drop(cfg);
        state.tunnel_manager.stop_all().await;
    }

    /// An upsert that makes a running tunnel direct with no PSK to keep is
    /// refused 400 with the tunnel still running as it was.
    #[tokio::test]
    async fn a_direct_upsert_with_no_psk_to_keep_leaves_the_tunnel_running() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().expect("tempdir");
        let state = test_state(dir.path());
        let id = uuid::Uuid::new_v4().to_string();
        let local = free_addr();
        running(&state, relay(&id, &local)).await;

        let (status, body) = post(&state, direct(&id, &local, "after", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("tunnel_psk is required for direct mode"), "{body}");
        let status = state.tunnel_manager.tunnel_status(&id).expect("the tunnel still runs");
        assert_eq!((status.mode.as_str(), status.name.as_str()), ("relay", "relayed"));
        let cfg = state.config.read().await;
        assert_eq!(cfg.tunnels, vec![relay(&id, &local)]);
        drop(cfg);

        // A new tunnel with no PSK is refused before anything starts, too.
        let other = uuid::Uuid::new_v4().to_string();
        let (status, _) = post(&state, direct(&other, &free_addr(), "new", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(state.tunnel_manager.tunnel_status(&other).is_none());
        state.tunnel_manager.stop_all().await;
    }
}
