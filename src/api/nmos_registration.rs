// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! AMWA IS-04 v1.3 registration client.
//!
//! When `nmos_registration.enabled = true`, a background task POSTs the
//! node's IS-04 resource set (node, device, sources, flows, senders,
//! receivers) to the configured registry's
//! `<base>/x-nmos/registration/v1.3/resource` endpoint, and heartbeats the
//! node every `heartbeat_interval_secs` against
//! `<base>/x-nmos/registration/v1.3/health/nodes/{id}`. On shutdown the
//! node resource is DELETEd best-effort so the registry stops listing it.
//!
//! Resource UUIDs are deterministic UUID v5 values rooted at the persisted
//! `node_id` (see [`crate::api::nmos`]) — re-POSTing the same set updates the
//! registry record in place, with `version` advanced only when the live
//! `AppConfig` actually changes. A change to the node resource alone — an
//! address the API listens on coming or going — re-POSTs the node alone, so
//! the registry's senders and receivers keep their versions and a
//! controller watching them sees no change.
//!
//! The task is the single registration-driven contact with the registry; the
//! IS-04 GET endpoints on this node continue to serve directly via Axum and
//! are unaffected.
//!
//! See `docs/nmos.md` ("Registration Client") for the operator-facing config
//! reference and `docs/events-and-alarms.md` ("nmos_registry") for the
//! lifecycle events this task emits.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::api::listen::AdvertisedApi;
use crate::api::nmos;
use crate::config::models::{AppConfig, NmosRegistrationConfig};
use crate::manager::events::EventSender;

/// Process-wide HTTP client shared across registration ticks.
fn client(timeout: Duration) -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    // The first caller wins the timeout — this is fine because validation
    // bounds it to 1..=30 s and the field is rarely retuned at runtime.
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(5))
                .user_agent(format!("bilbycast-edge/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("build reqwest client")
        })
        .clone()
}

/// Resource snapshot used for change detection. Hashed once per heartbeat tick
/// and compared with what the registry last accepted
/// ([`Snapshot::changed_since`]): a changed node alone is re-POSTed alone,
/// any other change re-POSTs every resource, each with a fresh `version`
/// stamp.
struct Snapshot {
    node_id: String,
    node: serde_json::Value,
    device: serde_json::Value,
    sources: Vec<serde_json::Value>,
    flows: Vec<serde_json::Value>,
    senders: Vec<serde_json::Value>,
    receivers: Vec<serde_json::Value>,
    /// Hashes of the (versionless) JSON content. Stable across calls when
    /// the underlying config and the API's addresses have not changed.
    hashes: Hashes,
}

/// Hashes of a snapshot's versionless content: the node resource, which
/// names the API's addresses, and every other resource, which do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hashes {
    node: u64,
    rest: u64,
}

/// What a tick has to POST to the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Changed {
    /// Nothing: the registry holds this set.
    Nothing,
    /// The node resource alone: an address the API listens on came or went.
    Node,
    /// Every resource: the first registration, a re-registration after the
    /// registry dropped the node, or a change to anything but the node.
    All,
}

impl Snapshot {
    /// Build a snapshot from the live config. `api` is what the node resource
    /// gives out for the API (`href`, `api.endpoints`): the addresses it
    /// listens on, as `ApiListen::advertised` finds them at this tick.
    fn build(config: &AppConfig, api: &AdvertisedApi) -> Self {
        // Build content first with a stable placeholder version so the hash is
        // independent of timestamps. Then re-stamp with a fresh version once we
        // know the snapshot needs to be sent.
        const PLACEHOLDER: &str = "0:0";
        let node_id = nmos::node_uuid_from_config(config).to_string();
        let node = nmos::build_node_value(config, PLACEHOLDER, api);
        let device = nmos::build_device_value(config, PLACEHOLDER);
        let sources = nmos::build_source_values(config, PLACEHOLDER);
        let flows = nmos::build_flow_values(config, PLACEHOLDER);
        let senders = nmos::build_sender_values(config, PLACEHOLDER);
        let receivers = nmos::build_receiver_values(config, PLACEHOLDER);

        let mut hasher = DefaultHasher::new();
        node.to_string().hash(&mut hasher);
        let node_hash = hasher.finish();

        let mut hasher = DefaultHasher::new();
        device.to_string().hash(&mut hasher);
        for v in &sources {
            v.to_string().hash(&mut hasher);
        }
        for v in &flows {
            v.to_string().hash(&mut hasher);
        }
        for v in &senders {
            v.to_string().hash(&mut hasher);
        }
        for v in &receivers {
            v.to_string().hash(&mut hasher);
        }
        let rest_hash = hasher.finish();

        Snapshot {
            node_id,
            node,
            device,
            sources,
            flows,
            senders,
            receivers,
            hashes: Hashes {
                node: node_hash,
                rest: rest_hash,
            },
        }
    }

    /// What has to be POSTed for the registry, which last accepted
    /// `registered` (`None`: nothing yet, or it has dropped the node), to
    /// hold this snapshot.
    fn changed_since(&self, registered: Option<Hashes>) -> Changed {
        match registered {
            None => Changed::All,
            Some(was) if was.rest != self.hashes.rest => Changed::All,
            Some(was) if was.node != self.hashes.node => Changed::Node,
            Some(_) => Changed::Nothing,
        }
    }

    /// Replace the placeholder version on every resource with a fresh one.
    fn stamp_version(&mut self, version: &str) {
        Self::set_version(&mut self.node, version);
        Self::set_version(&mut self.device, version);
        for v in &mut self.sources {
            Self::set_version(v, version);
        }
        for v in &mut self.flows {
            Self::set_version(v, version);
        }
        for v in &mut self.senders {
            Self::set_version(v, version);
        }
        for v in &mut self.receivers {
            Self::set_version(v, version);
        }
    }

    fn set_version(value: &mut serde_json::Value, version: &str) {
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "version".into(),
                serde_json::Value::String(version.to_string()),
            );
        }
    }
}

/// Public entry point — spawned once from `main.rs` after the manager-client
/// setup. `advertise` gives the addresses the node resource names for the
/// API, and is called at every tick, so that a change of address re-POSTs
/// the node: `main.rs` passes the API server's listeners' own
/// [`ApiListen::advertised`](crate::api::listen::ApiListen::advertised),
/// which looks them up on the host's interfaces.
/// Returns when `cancel` fires.
pub async fn run(
    config: Arc<RwLock<AppConfig>>,
    reg_cfg: NmosRegistrationConfig,
    advertise: impl Fn() -> AdvertisedApi + Send,
    events: EventSender,
    cancel: CancellationToken,
) {
    let registry_base = reg_cfg.registry_url.trim_end_matches('/').to_string();
    let api_version = reg_cfg.api_version.clone();
    let timeout = Duration::from_secs(reg_cfg.request_timeout_secs.max(1) as u64);
    let heartbeat = Duration::from_secs(reg_cfg.heartbeat_interval_secs.max(1) as u64);
    let bearer = reg_cfg.bearer_token.clone();
    let http = client(timeout);

    tracing::info!(
        "NMOS registration client starting — registry={registry_base} \
         api_version={api_version} heartbeat={}s",
        heartbeat.as_secs()
    );

    // State: the hashes of the set the registry last accepted, and the node
    // id of that registration (so we know which id to DELETE on shutdown).
    let mut registered: Option<Hashes> = None;
    let mut last_node_id: Option<String> = None;
    let mut backoff = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(30);

    loop {
        // Build a snapshot of the current config and of the API's addresses
        // as they are now.
        let advertised = advertise();
        let mut snapshot = {
            let cfg = config.read().await;
            Snapshot::build(&cfg, &advertised)
        };

        let changed = snapshot.changed_since(registered);
        if changed != Changed::Nothing {
            let version = nmos::fresh_version();
            let posted = if changed == Changed::Node {
                Snapshot::set_version(&mut snapshot.node, &version);
                post_resource(
                    &http,
                    &registry_base,
                    &api_version,
                    bearer.as_deref(),
                    "node",
                    &snapshot.node,
                )
                .await
            } else {
                snapshot.stamp_version(&version);
                post_all(&http, &registry_base, &api_version, bearer.as_deref(), &snapshot).await
            };
            match posted {
                Ok(()) => {
                    let first_time = registered.is_none();
                    registered = Some(snapshot.hashes);
                    last_node_id = Some(snapshot.node_id.clone());
                    backoff = Duration::from_secs(1);
                    if first_time {
                        events.emit_nmos_registered(&registry_base, &snapshot.node_id);
                        tracing::info!(
                            "NMOS registration: posted node {} to {registry_base}",
                            snapshot.node_id
                        );
                    } else if changed == Changed::Node {
                        tracing::debug!(
                            "NMOS registration: refreshed the node resource of node {} \
                             (its API addresses changed)",
                            snapshot.node_id
                        );
                    } else {
                        tracing::debug!(
                            "NMOS registration: refreshed resources for node {}",
                            snapshot.node_id
                        );
                    }
                }
                Err(e) => {
                    match e {
                        PostError::Http { resource, status, body } => {
                            events.emit_nmos_registration_failed(
                                &registry_base,
                                &resource,
                                status,
                                &body,
                            );
                            tracing::warn!(
                                "NMOS registration: POST {resource} returned HTTP {status}: {body}"
                            );
                        }
                        PostError::Network(err) => {
                            events.emit_nmos_registry_unreachable(&registry_base, &err);
                            tracing::warn!("NMOS registration: registry unreachable: {err}");
                        }
                    }
                    if sleep_or_cancel(&cancel, backoff).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            }
        }

        // Heartbeat phase — only fires when we have a successful registration
        // to refresh.
        if registered.is_some() {
            match heartbeat_once(
                &http,
                &registry_base,
                &api_version,
                bearer.as_deref(),
                &snapshot.node_id,
            )
            .await
            {
                Ok(()) => {
                    backoff = Duration::from_secs(1);
                }
                Err(HeartbeatError::Expired { status }) => {
                    events.emit_nmos_heartbeat_lost(&registry_base, status);
                    tracing::info!(
                        "NMOS heartbeat: registry returned HTTP {status} — re-registering on next tick"
                    );
                    registered = None;
                }
                Err(HeartbeatError::Network(err)) => {
                    events.emit_nmos_registry_unreachable(&registry_base, &err);
                    tracing::warn!("NMOS heartbeat: registry unreachable: {err}");
                    if sleep_or_cancel(&cancel, backoff).await {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            }
        }

        if sleep_or_cancel(&cancel, heartbeat).await {
            break;
        }
    }

    // Best-effort DELETE on shutdown so the registry stops listing the node
    // immediately. 1 s timeout — we're already on the shutdown path.
    if let Some(nid) = last_node_id {
        let url = format!(
            "{registry_base}/x-nmos/registration/{api_version}/resource/nodes/{nid}"
        );
        let mut req = http.delete(&url).timeout(Duration::from_secs(1));
        if let Some(ref tok) = bearer {
            req = req.bearer_auth(tok);
        }
        match req.send().await {
            Ok(r) => tracing::info!(
                "NMOS registration: DELETE {} on shutdown returned {}",
                url,
                r.status()
            ),
            Err(e) => {
                tracing::debug!("NMOS registration: DELETE {url} on shutdown failed: {e}")
            }
        }
    }

    tracing::info!("NMOS registration client stopped");
}

/// Returns true when `cancel` fires before the deadline.
async fn sleep_or_cancel(cancel: &CancellationToken, dur: Duration) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(dur) => false,
    }
}

#[derive(Debug)]
enum PostError {
    Http {
        resource: String,
        status: u16,
        body: String,
    },
    Network(String),
}

#[derive(Debug)]
enum HeartbeatError {
    Expired { status: u16 },
    Network(String),
}

/// Post the entire resource set in dependency order. Returns the first error;
/// later resources in the set are not posted.
async fn post_all(
    http: &reqwest::Client,
    registry_base: &str,
    api_version: &str,
    bearer: Option<&str>,
    snap: &Snapshot,
) -> Result<(), PostError> {
    // Order matters: parents (node, device, source, flow) must exist before
    // their children (sender, receiver).
    post_resource(http, registry_base, api_version, bearer, "node", &snap.node).await?;
    post_resource(http, registry_base, api_version, bearer, "device", &snap.device).await?;
    for src in &snap.sources {
        post_resource(http, registry_base, api_version, bearer, "source", src).await?;
    }
    for f in &snap.flows {
        post_resource(http, registry_base, api_version, bearer, "flow", f).await?;
    }
    for s in &snap.senders {
        post_resource(http, registry_base, api_version, bearer, "sender", s).await?;
    }
    for r in &snap.receivers {
        post_resource(http, registry_base, api_version, bearer, "receiver", r).await?;
    }
    Ok(())
}

async fn post_resource(
    http: &reqwest::Client,
    registry_base: &str,
    api_version: &str,
    bearer: Option<&str>,
    resource_type: &str,
    data: &serde_json::Value,
) -> Result<(), PostError> {
    let url = format!("{registry_base}/x-nmos/registration/{api_version}/resource");
    let body = serde_json::to_string(&serde_json::json!({
        "type": resource_type,
        "data": data,
    }))
    .map_err(|e| PostError::Network(format!("serialize body: {e}")))?;
    let mut req = http
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body);
    if let Some(tok) = bearer {
        req = req.bearer_auth(tok);
    }
    let resp: reqwest::Response = req
        .send()
        .await
        .map_err(|e| PostError::Network(e.to_string()))?;
    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        let status_u16 = status.as_u16();
        let body: String = resp.text().await.unwrap_or_default();
        Err(PostError::Http {
            resource: resource_type.to_string(),
            status: status_u16,
            body: body.chars().take(500).collect(),
        })
    }
}

async fn heartbeat_once(
    http: &reqwest::Client,
    registry_base: &str,
    api_version: &str,
    bearer: Option<&str>,
    node_id: &str,
) -> Result<(), HeartbeatError> {
    let url =
        format!("{registry_base}/x-nmos/registration/{api_version}/health/nodes/{node_id}");
    let mut req = http.post(&url);
    if let Some(tok) = bearer {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| HeartbeatError::Network(e.to_string()))?;
    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        // 404 = registry expired the node; 409 = node id collision; both mean
        // re-register.
        Err(HeartbeatError::Expired {
            status: status.as_u16(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::listen::ApiListen;
    use crate::config::models::AppConfig;

    fn min_config_with_one_flow() -> AppConfig {
        // Build via JSON so we don't have to enumerate every field on the
        // protocol-specific config structs (which lack Default impls and have
        // dozens of optional fields).
        let json = serde_json::json!({
            "version": 2,
            "node_id": "11111111-1111-1111-1111-111111111111",
            "server": { "listen_addr": "0.0.0.0", "listen_port": 8080 },
            "inputs": [{
                "id": "in1",
                "name": "in1",
                "type": "rtp",
                "bind_addr": "0.0.0.0:5000"
            }],
            "outputs": [{
                "type": "rtp",
                "id": "out1",
                "name": "out1",
                "dest_addr": "127.0.0.1:5004"
            }],
            "flows": [{
                "id": "f1",
                "name": "f1",
                "input_ids": ["in1"],
                "output_ids": ["out1"]
            }]
        });
        serde_json::from_value(json).expect("min config must deserialize")
    }

    #[test]
    fn snapshot_hash_is_stable_across_rebuilds() {
        let cfg = min_config_with_one_flow();
        let s1 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        let s2 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        assert_eq!(s1.hashes, s2.hashes);
        assert_eq!(s2.changed_since(Some(s1.hashes)), Changed::Nothing);
    }

    #[test]
    fn snapshot_hash_changes_when_a_flow_is_added() {
        let cfg = min_config_with_one_flow();
        let s1 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));

        // Add a second flow + output via JSON re-build so we don't depend on
        // any per-protocol struct shape.
        let mut bigger: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        bigger["outputs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "type": "rtp",
                "id": "out2",
                "name": "out2",
                "dest_addr": "127.0.0.1:5006"
            }));
        bigger["flows"].as_array_mut().unwrap().push(serde_json::json!({
            "id": "f2",
            "name": "f2",
            "input_ids": ["in1"],
            "output_ids": ["out2"]
        }));
        let cfg2: AppConfig = serde_json::from_value(bigger).unwrap();
        let s2 = Snapshot::build(&cfg2, &api(&["10.0.0.1"], 8080, false));
        assert_ne!(s1.hashes.rest, s2.hashes.rest);
        assert_eq!(s2.changed_since(Some(s1.hashes)), Changed::All);
    }

    #[test]
    fn snapshot_hash_excludes_version_so_it_is_stable_under_stamping() {
        let cfg = min_config_with_one_flow();
        let mut s1 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        let mut s2 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        s1.stamp_version("100:0");
        s2.stamp_version("999:42");
        // The recorded hashes were taken before stamping and must not be
        // perturbed by version differences.
        assert_eq!(s1.hashes, s2.hashes);
        assert_eq!(s1.node["version"], "100:0");
        assert_eq!(s2.node["version"], "999:42");
    }

    #[test]
    fn snapshot_orders_resources_for_dependency_safety() {
        let cfg = min_config_with_one_flow();
        let s = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        // Node and device are singletons per node.
        assert!(s.node["id"].is_string());
        assert_eq!(s.device["node_id"], s.node["id"]);
        // The flow points back to the source we publish.
        assert_eq!(s.sources.len(), 1);
        assert_eq!(s.flows.len(), 1);
        assert_eq!(s.flows[0]["source_id"], s.sources[0]["id"]);
        // Sender's flow_id matches the flow we built.
        assert_eq!(s.senders.len(), 1);
        assert_eq!(s.senders[0]["flow_id"], s.flows[0]["id"]);
        // Receiver belongs to the flow's device.
        assert_eq!(s.receivers.len(), 1);
        assert_eq!(s.receivers[0]["device_id"], s.device["id"]);
    }

    #[test]
    fn snapshot_node_advertises_listen_host_and_https_flag() {
        let cfg = min_config_with_one_flow();
        let s_http = Snapshot::build(&cfg, &api(&["10.1.2.3"], 8080, false));
        assert!(s_http.node["href"]
            .as_str()
            .unwrap()
            .starts_with("http://10.1.2.3:8080/"));

        let s_https = Snapshot::build(&cfg, &api(&["10.1.2.3"], 8443, true));
        assert!(s_https.node["href"]
            .as_str()
            .unwrap()
            .starts_with("https://10.1.2.3:8443/"));
        assert_eq!(s_https.node["api"]["endpoints"][0]["protocol"], "https");
    }

    /// The registration names every address the API listens on, one
    /// endpoint each with its scheme, an IPv6 one bare in `host` and in
    /// brackets in `href` — never the default route's address when the
    /// bind does not hold it (it used to name that whatever the bind).
    #[test]
    fn snapshot_node_names_every_bound_address() {
        let cfg = min_config_with_one_flow();
        let s = Snapshot::build(&cfg, &api(&["fd00::5", "192.168.1.10"], 8443, true));
        assert_eq!(s.node["href"], "https://[fd00::5]:8443/x-nmos/node/v1.3/");
        assert_eq!(
            s.node["api"]["endpoints"],
            serde_json::json!([
                { "host": "fd00::5", "port": 8443, "protocol": "https" },
                { "host": "192.168.1.10", "port": 8443, "protocol": "https" },
            ])
        );
    }

    /// A change of the advertised addresses is a change of the node
    /// resource alone, so the next tick re-POSTs the node and nothing else.
    #[test]
    fn snapshot_hash_changes_when_an_address_does() {
        let cfg = min_config_with_one_flow();
        let s1 = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        let s2 = Snapshot::build(&cfg, &api(&["10.0.0.2"], 8080, false));
        assert_ne!(s1.hashes.node, s2.hashes.node);
        assert_eq!(s1.hashes.rest, s2.hashes.rest);
        assert_eq!(s2.changed_since(Some(s1.hashes)), Changed::Node);
    }

    /// Nothing registered yet (or a registry that dropped the node) takes
    /// the whole set, as does any change past the node, the node's own
    /// included.
    #[test]
    fn changed_since_posts_the_node_alone_only_when_it_alone_changed() {
        let cfg = min_config_with_one_flow();
        let s = Snapshot::build(&cfg, &api(&["10.0.0.1"], 8080, false));
        let Hashes { node, rest } = s.hashes;
        assert_eq!(s.changed_since(None), Changed::All);
        assert_eq!(s.changed_since(Some(s.hashes)), Changed::Nothing);
        let other_node = Hashes { node: node ^ 1, rest };
        assert_eq!(s.changed_since(Some(other_node)), Changed::Node);
        let other_rest = Hashes { node, rest: rest ^ 1 };
        assert_eq!(s.changed_since(Some(other_rest)), Changed::All);
        let both = Hashes { node: node ^ 1, rest: rest ^ 1 };
        assert_eq!(s.changed_since(Some(both)), Changed::All);
    }

    /// What a fake registry has been sent: `{"post": body}` per resource
    /// POST, `{"heartbeat": node_id}` per heartbeat and `{"delete": node_id}`
    /// per DELETE, in order.
    type RegistryLog = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

    /// A registry answering the registration API on 127.0.0.1, recording
    /// what it is sent; its base URL and its server task.
    async fn fake_registry(log: RegistryLog) -> (String, tokio::task::JoinHandle<()>) {
        use axum::extract::Path;
        use axum::http::StatusCode;
        use axum::routing::{delete, post};

        let record = |log: &RegistryLog, entry: serde_json::Value| {
            log.lock().unwrap().push(entry);
        };
        let app = axum::Router::new()
            .route(
                "/x-nmos/registration/v1.3/resource",
                post({
                    let log = log.clone();
                    move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                        record(&log, serde_json::json!({ "post": body }));
                        StatusCode::CREATED
                    }
                }),
            )
            .route(
                "/x-nmos/registration/v1.3/health/nodes/{id}",
                post({
                    let log = log.clone();
                    move |Path(id): Path<String>| async move {
                        record(&log, serde_json::json!({ "heartbeat": id }));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/x-nmos/registration/v1.3/resource/nodes/{id}",
                delete(move |Path(id): Path<String>| async move {
                    record(&log, serde_json::json!({ "delete": id }));
                    StatusCode::NO_CONTENT
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, server)
    }

    /// The log once `done` holds of it, within 10 s.
    async fn wait_for(
        log: &RegistryLog,
        what: &str,
        done: impl Fn(&[serde_json::Value]) -> bool,
    ) -> Vec<serde_json::Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let seen = log.lock().unwrap().clone();
            if done(&seen) {
                return seen;
            }
            assert!(tokio::time::Instant::now() < deadline, "no {what}: {seen:#?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The run loop looks the API's addresses up again at every tick, and
    /// an address that changes re-POSTs the node resource alone, with a new
    /// version: the registry's other resources keep theirs, so a controller
    /// watching its senders and receivers sees nothing change.
    #[tokio::test]
    async fn an_address_change_re_posts_the_node_alone() {
        let log = RegistryLog::default();
        let (registry_url, server) = fake_registry(log.clone()).await;
        let address = Arc::new(std::sync::Mutex::new("10.0.0.1"));
        let advertise = {
            let address = address.clone();
            move || api(&[*address.lock().unwrap()], 8080, false)
        };
        let reg_cfg = NmosRegistrationConfig {
            enabled: true,
            registry_url,
            api_version: "v1.3".into(),
            heartbeat_interval_secs: 1,
            request_timeout_secs: 5,
            bearer_token: None,
        };
        let (events, _events_rx) = crate::manager::events::event_channel();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(
            Arc::new(RwLock::new(min_config_with_one_flow())),
            reg_cfg,
            advertise,
            events,
            cancel.clone(),
        ));

        // The first tick registers the whole set, then heartbeats.
        let first = wait_for(&log, "first heartbeat", |log| {
            log.iter().any(|e| e.get("heartbeat").is_some())
        })
        .await;
        let types: Vec<&str> = first
            .iter()
            .filter_map(|e| e["post"]["type"].as_str())
            .collect();
        assert_eq!(types, ["node", "device", "source", "flow", "sender", "receiver"]);
        let node = &first[0]["post"]["data"];
        assert_eq!(node["href"], "http://10.0.0.1:8080/x-nmos/node/v1.3/");

        // The API's address changes: a later tick re-POSTs the node, and
        // its heartbeat follows whatever else that tick POSTed.
        *address.lock().unwrap() = "10.0.0.2";
        let later = wait_for(&log, "node re-POSTed with the new address", |log| {
            log.iter()
                .position(|e| {
                    e["post"]["data"]["href"] == "http://10.0.0.2:8080/x-nmos/node/v1.3/"
                })
                .is_some_and(|at| log[at..].iter().any(|e| e.get("heartbeat").is_some()))
        })
        .await;
        let first_heartbeat = later
            .iter()
            .position(|e| e.get("heartbeat").is_some())
            .unwrap();
        let reposted: Vec<&serde_json::Value> = later[first_heartbeat..]
            .iter()
            .filter_map(|e| e.get("post"))
            .collect();
        assert_eq!(reposted.len(), 1, "only the node is re-POSTed: {reposted:#?}");
        assert_eq!(reposted[0]["type"], "node");
        assert_eq!(reposted[0]["data"]["id"], node["id"]);
        assert_eq!(
            reposted[0]["data"]["api"]["endpoints"],
            serde_json::json!([{ "host": "10.0.0.2", "port": 8080, "protocol": "http" }])
        );
        assert_ne!(reposted[0]["data"]["version"], node["version"]);

        // On shutdown the node is DELETEd.
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(
            log.lock().unwrap().last().unwrap(),
            &serde_json::json!({ "delete": node["id"] })
        );
        server.abort();
    }

    /// What a node whose API is bound to `bind` on `port` advertises.
    fn api(bind: &[&str], port: u16, https: bool) -> AdvertisedApi {

        ApiListen {
            ips: bind.iter().map(|ip| ip.parse().unwrap()).collect(),
            port,
            https,
        }
        .advertise_on(&[], &[])
    }
}
