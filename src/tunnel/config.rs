// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Tunnel configuration models.

use serde::{Deserialize, Serialize};

/// Configuration for a single IP tunnel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelConfig {
    /// Unique tunnel identifier (UUID).
    pub id: String,
    /// Human-readable tunnel name.
    pub name: String,
    /// Whether this tunnel is active.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Transport protocol for tunneled data.
    pub protocol: TunnelProtocol,
    /// Outer transport carrying the tunnel.
    ///
    /// - [`TunnelTransport::Quic`] (default, back-compat): the legacy QUIC carrier —
    ///   TCP rides QUIC streams, UDP rides QUIC datagrams. Unchanged behaviour.
    /// - [`TunnelTransport::Udp`]: a plain-UDP carrier (no QUIC) for native SRT/RIST,
    ///   avoiding QUIC's per-packet overhead and its congestion control fighting
    ///   SRT/RIST's own ARQ. Only valid with `protocol = udp`.
    #[serde(default)]
    pub transport: TunnelTransport,
    /// Tunnel connectivity mode.
    pub mode: TunnelMode,
    /// This edge's role in the tunnel.
    pub direction: TunnelDirection,

    /// Local address.
    /// - For **egress** (sending side): the address to listen on for incoming
    ///   local traffic that will be tunneled. E.g. `"0.0.0.0:9000"`.
    /// - For **ingress** (receiving side): the address to forward received
    ///   tunnel traffic to. E.g. `"127.0.0.1:9000"`.
    pub local_addr: String,

    // ── Relay mode fields ──
    /// Ordered list of relay server QUIC addresses. Index 0 is the primary;
    /// a second entry (if present) is a backup used for automatic failover.
    /// Required when `mode` is `relay`. At most 2 entries are accepted.
    ///
    /// The legacy single-field `relay_addr` is still accepted on input and is
    /// migrated into `relay_addrs[0]` at config load. Always read via
    /// [`TunnelConfig::effective_relays`] / [`TunnelConfig::primary_relay_addr`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_addrs: Vec<String>,

    /// Legacy single-relay address. Accepted on read for backward compatibility;
    /// migrated into `relay_addrs[0]` at load time. New configs should use
    /// `relay_addrs` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_addr: Option<String>,

    /// Maximum acceptable RTT increase (in milliseconds) when failing back from
    /// the backup relay to the primary. If the primary's measured RTT exceeds
    /// the active backup's RTT by more than this value, failback is refused and
    /// retried later. A tunnel that waits for its peer goes to such a primary only
    /// if the peer is there and does not come to the backup. Only meaningful when a
    /// backup relay is configured. Default: 50ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rtt_failback_increase_ms: Option<u32>,

    // ── End-to-end encryption ──
    /// Symmetric encryption key for end-to-end tunnel encryption (hex-encoded, 64 chars = 32 bytes).
    /// Both edges must have the same key. Distributed by the manager.
    /// Required for relay mode (relay sees only ciphertext).
    /// Optional for direct mode (QUIC already encrypts, this adds defense-in-depth).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_encryption_key: Option<String>,

    /// Shared secret for relay tunnel bind authentication (hex-encoded, 64 chars = 32 bytes).
    /// Used to compute HMAC-SHA256 bind tokens that prove this edge is authorized to bind
    /// a specific tunnel on the relay. Distributed by the manager alongside the encryption key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_bind_secret: Option<String>,

    // ── Direct mode fields ──
    /// Remote peer QUIC address for direct mode, e.g. `"203.0.113.50:4433"`.
    /// Required when `mode` is `direct` and `direction` is `egress` (connecting side).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,

    /// QUIC listen address for direct mode, e.g. `"0.0.0.0:4433"`.
    /// Required when `mode` is `direct` and `direction` is `ingress` (listening side).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_listen_addr: Option<String>,

    /// Pre-shared key for direct mode HMAC-SHA256 authentication.
    /// Both edges must have the same PSK (distributed by the manager).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_psk: Option<String>,

    /// TLS certificate PEM for direct mode listener (auto-generated if absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_cert_pem: Option<String>,

    /// TLS key PEM for direct mode listener (auto-generated if absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_key_pem: Option<String>,

    // ── Per-tunnel uplink (NIC) pinning ──
    //
    // Only honoured on the native plain-UDP carrier (`transport = udp`).
    // Same semantics as a bonded UDP leg (`BondPathTransportConfig::Udp`),
    // so a path-aggregation bond carried over per-leg tunnels can send each
    // tunnel out its own uplink (5G vs Starlink vs ISP). On the QUIC carrier
    // these fields are ignored (validation only accepts them on udp).
    /// Optional NIC pin (e.g. `"eth0"`, `"wwan0"`). Applies
    /// `setsockopt(SO_BINDTODEVICE, name)` before bind so this tunnel's UDP
    /// socket egresses on a specific interface regardless of the routing
    /// table. Without it, multiple tunnels sharing a destination typically
    /// collapse onto the kernel default route (useless for bonding). Strict
    /// kernel pin — requires `CAP_NET_RAW`.
    ///
    /// This is **interface-mode** path selection. For the dumb-switch /
    /// single-NIC topology use `gateway` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// Source address (`ip` or `ip/prefix`, e.g. `192.168.10.2/24`) this
    /// tunnel's UDP socket binds to. On its own it pins the egress source
    /// IP; in `gateway` mode it also keys the policy rule. Parsed by
    /// `engine::bond_routing::SourceNet::parse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// **Gateway-mode** path selection. The router / next-hop this tunnel
    /// egresses through. The edge programs a dedicated policy route
    /// (`ip rule from <source> → table → default via <gateway>`) via
    /// netlink, so several tunnels on one NIC each go out their own router.
    /// Requires `source` (and `interface`). Best-effort: if the host
    /// already has policy routing the program step logs a warning and
    /// continues. See `docs/bonding-gateway-routing.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Default RTT gate (ms) used when failing back to the primary relay.
/// If the primary's RTT exceeds the active backup's RTT by more than this,
/// failback is refused.
pub const DEFAULT_FAILBACK_RTT_GATE_MS: u32 = 50;

/// Maximum number of relay addresses supported per tunnel (primary + 1 backup).
pub const MAX_RELAY_ADDRS: usize = 2;

#[allow(dead_code)] // public helpers consumed by status/API code added incrementally
impl TunnelConfig {
    /// Returns the canonical ordered relay address list.
    ///
    /// If `relay_addrs` is non-empty it wins; otherwise the legacy single
    /// `relay_addr` field is returned as a one-element slice. The result is
    /// empty only when neither is set (a validation error for relay mode).
    pub fn effective_relays(&self) -> Vec<&str> {
        if !self.relay_addrs.is_empty() {
            self.relay_addrs.iter().map(String::as_str).collect()
        } else {
            self.relay_addr.iter().map(String::as_str).collect()
        }
    }

    /// Convenience accessor for the primary relay address (index 0).
    pub fn primary_relay_addr(&self) -> Option<&str> {
        self.effective_relays().into_iter().next()
    }

    /// Number of relays configured (0, 1, or 2).
    pub fn relay_count(&self) -> usize {
        self.effective_relays().len()
    }

    /// Migrate the legacy `relay_addr` field into `relay_addrs[0]` when
    /// `relay_addrs` is empty. Idempotent. Call once after deserialization.
    pub fn normalize_relay_addrs(&mut self) {
        if self.relay_addrs.is_empty()
            && let Some(addr) = self.relay_addr.take()
        {
            self.relay_addrs.push(addr);
        }
    }

    /// Returns the failback RTT gate in milliseconds, defaulting to
    /// [`DEFAULT_FAILBACK_RTT_GATE_MS`].
    pub fn failback_rtt_gate_ms(&self) -> u32 {
        self.max_rtt_failback_increase_ms
            .unwrap_or(DEFAULT_FAILBACK_RTT_GATE_MS)
    }

    /// Refuse a direct tunnel without a `tunnel_psk`: both direct start paths
    /// authenticate the peer with it and will not start without one.
    ///
    /// A write-route rule only (`config::validation::validate_tunnel_write`).
    /// The load-time validator does not apply it, so a node whose config
    /// holds such a tunnel still boots.
    pub fn require_direct_psk(&self) -> anyhow::Result<()> {
        if self.mode == TunnelMode::Direct && self.tunnel_psk.is_none() {
            anyhow::bail!("Tunnel '{}': tunnel_psk is required for direct mode", self.id);
        }
        Ok(())
    }

    /// Settle an upsert of this tunnel (`POST /api/v1/tunnels`, WS
    /// `create_tunnel`) against `held`, the definition the node holds under
    /// its id, before it is validated and reaches the running tunnel.
    ///
    /// Each secret the request leaves out (`GET /api/v1/config` shows none)
    /// or sends `null` — `tunnel_encryption_key`, `tunnel_bind_secret`,
    /// `tunnel_psk`, `tls_cert_pem`, `tls_key_pem` — is kept from `held`, as
    /// a whole-config push keeps the node's tunnel secrets
    /// (`SecretsConfig::merge_into`, through the same
    /// [`TunnelSecrets::fill_missing`](crate::config::secrets::TunnelSecrets::fill_missing)).
    pub fn keep_held_secrets(&mut self, held: Option<&TunnelConfig>) {
        if let Some(held) = held {
            crate::config::secrets::TunnelSecrets::of(held).fill_missing(self);
        }
    }
}

/// Transport protocol for tunneled data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TunnelProtocol {
    /// Reliable, ordered (QUIC streams). Good for camera control, signaling.
    #[serde(rename = "tcp")]
    Tcp,
    /// Unreliable, unordered (QUIC datagrams). Good for SRT, media.
    #[serde(rename = "udp")]
    Udp,
}

/// Outer transport carrying the tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TunnelTransport {
    /// QUIC carrier (legacy default). TCP → QUIC streams, UDP → QUIC datagrams.
    #[default]
    #[serde(rename = "quic")]
    Quic,
    /// Plain-UDP carrier (no QUIC). For native SRT/RIST over relay / direct — avoids
    /// QUIC overhead + double congestion control. Only valid with `protocol = udp`.
    #[serde(rename = "udp")]
    Udp,
}

/// Tunnel connectivity mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TunnelMode {
    /// Both edges behind NAT — traffic flows through a bilbycast-relay server.
    #[serde(rename = "relay")]
    Relay,
    /// One edge has a public IP — direct QUIC connection between edges.
    #[serde(rename = "direct")]
    Direct,
}

/// This edge's role in the tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TunnelDirection {
    /// Ingress: receives traffic from relay/peer and forwards to a local address.
    #[serde(rename = "ingress")]
    Ingress,
    /// Egress: captures local traffic and sends through relay/peer.
    #[serde(rename = "egress")]
    Egress,
}

impl std::fmt::Display for TunnelProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp => write!(f, "tcp"),
            Self::Udp => write!(f, "udp"),
        }
    }
}

impl std::fmt::Display for TunnelTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quic => write!(f, "quic"),
            Self::Udp => write!(f, "udp"),
        }
    }
}

impl std::fmt::Display for TunnelMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Relay => write!(f, "relay"),
            Self::Direct => write!(f, "direct"),
        }
    }
}

impl std::fmt::Display for TunnelDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ingress => write!(f, "ingress"),
            Self::Egress => write!(f, "egress"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_relay_tunnel() -> TunnelConfig {
        TunnelConfig {
            id: "00000000-0000-0000-0000-000000000000".to_string(),
            name: "t".to_string(),
            enabled: true,
            protocol: TunnelProtocol::Udp,
            transport: TunnelTransport::Quic,
            mode: TunnelMode::Relay,
            direction: TunnelDirection::Ingress,
            local_addr: "127.0.0.1:9000".to_string(),
            relay_addrs: vec![],
            relay_addr: None,
            max_rtt_failback_increase_ms: None,
            tunnel_encryption_key: None,
            tunnel_bind_secret: None,
            peer_addr: None,
            direct_listen_addr: None,
            tunnel_psk: None,
            tls_cert_pem: None,
            tls_key_pem: None,
            interface: None,
            source: None,
            gateway: None,
        }
    }

    /// An upsert keeps each secret it leaves out from the tunnel the node
    /// holds, and takes each one it names. Nothing is kept with no tunnel
    /// held.
    #[test]
    fn an_upsert_keeps_the_held_secrets_it_leaves_out() {
        let mut held = make_relay_tunnel();
        held.mode = TunnelMode::Direct;
        held.tunnel_encryption_key = Some("e".repeat(64));
        held.tunnel_bind_secret = Some("b".repeat(64));
        held.tunnel_psk = Some("held-psk".to_string());
        held.tls_cert_pem = Some("cert-pem".to_string());
        held.tls_key_pem = Some("key-pem".to_string());

        let mut upsert = held.clone();
        upsert.tunnel_encryption_key = None;
        upsert.tunnel_bind_secret = None;
        upsert.tunnel_psk = None;
        upsert.tls_cert_pem = None;
        upsert.tls_key_pem = None;
        upsert.keep_held_secrets(Some(&held));
        assert_eq!(upsert, held);

        let mut named = held.clone();
        named.tunnel_psk = Some("new-psk".to_string());
        named.tunnel_encryption_key = None;
        named.keep_held_secrets(Some(&held));
        assert_eq!(named.tunnel_psk.as_deref(), Some("new-psk"));
        assert_eq!(named.tunnel_encryption_key, held.tunnel_encryption_key);

        let mut unheld = held.clone();
        unheld.tunnel_psk = None;
        unheld.keep_held_secrets(None);
        assert_eq!(unheld.tunnel_psk, None);
    }

    /// A direct tunnel without a PSK is refused; a relay tunnel needs none.
    #[test]
    fn a_direct_tunnel_needs_a_psk() {
        let mut direct = make_relay_tunnel();
        direct.mode = TunnelMode::Direct;
        let err = direct.require_direct_psk().unwrap_err().to_string();
        assert!(err.contains("tunnel_psk is required for direct mode"), "{err}");
        direct.tunnel_psk = Some("psk".to_string());
        direct.require_direct_psk().unwrap();
        make_relay_tunnel().require_direct_psk().unwrap();
    }

    #[test]
    fn nic_pin_fields_default_to_none_and_round_trip() {
        let t = make_relay_tunnel();
        assert!(t.interface.is_none());
        assert!(t.source.is_none());
        assert!(t.gateway.is_none());
        // Omitted on serialize (skip_serializing_if), accepted on deserialize.
        let json = serde_json::to_string(&t).unwrap();
        assert!(!json.contains("interface"), "json={json}");
        assert!(!json.contains("gateway"), "json={json}");
        let mut pinned = make_relay_tunnel();
        pinned.interface = Some("eth0".to_string());
        pinned.source = Some("192.168.10.2/24".to_string());
        pinned.gateway = Some("192.168.10.1".to_string());
        let back: TunnelConfig =
            serde_json::from_str(&serde_json::to_string(&pinned).unwrap()).unwrap();
        assert_eq!(back.interface.as_deref(), Some("eth0"));
        assert_eq!(back.source.as_deref(), Some("192.168.10.2/24"));
        assert_eq!(back.gateway.as_deref(), Some("192.168.10.1"));
    }

    #[test]
    fn effective_relays_prefers_relay_addrs_over_legacy_field() {
        let mut t = make_relay_tunnel();
        t.relay_addrs = vec!["a:1".to_string(), "b:2".to_string()];
        t.relay_addr = Some("c:3".to_string());
        assert_eq!(t.effective_relays(), vec!["a:1", "b:2"]);
        assert_eq!(t.primary_relay_addr(), Some("a:1"));
        assert_eq!(t.relay_count(), 2);
    }

    #[test]
    fn effective_relays_falls_back_to_legacy_field() {
        let mut t = make_relay_tunnel();
        t.relay_addr = Some("legacy:1".to_string());
        assert_eq!(t.effective_relays(), vec!["legacy:1"]);
        assert_eq!(t.primary_relay_addr(), Some("legacy:1"));
    }

    #[test]
    fn effective_relays_empty_when_nothing_set() {
        let t = make_relay_tunnel();
        assert!(t.effective_relays().is_empty());
        assert_eq!(t.primary_relay_addr(), None);
        assert_eq!(t.relay_count(), 0);
    }

    #[test]
    fn normalize_moves_legacy_field_into_list() {
        let mut t = make_relay_tunnel();
        t.relay_addr = Some("legacy:1".to_string());
        t.normalize_relay_addrs();
        assert_eq!(t.relay_addrs, vec!["legacy:1".to_string()]);
        assert!(t.relay_addr.is_none());
    }

    #[test]
    fn normalize_is_idempotent_when_list_already_populated() {
        let mut t = make_relay_tunnel();
        t.relay_addrs = vec!["a:1".to_string()];
        t.relay_addr = Some("legacy:1".to_string());
        t.normalize_relay_addrs();
        assert_eq!(t.relay_addrs, vec!["a:1".to_string()]);
        // legacy field is left alone; effective_relays prefers the list anyway
        assert_eq!(t.relay_addr.as_deref(), Some("legacy:1"));
    }

    #[test]
    fn failback_rtt_gate_defaults_when_unset() {
        let t = make_relay_tunnel();
        assert_eq!(t.failback_rtt_gate_ms(), DEFAULT_FAILBACK_RTT_GATE_MS);
    }

    #[test]
    fn failback_rtt_gate_respects_config() {
        let mut t = make_relay_tunnel();
        t.max_rtt_failback_increase_ms = Some(123);
        assert_eq!(t.failback_rtt_gate_ms(), 123);
    }
}
