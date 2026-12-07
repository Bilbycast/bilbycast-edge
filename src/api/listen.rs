// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where the API server listens, and the addresses the node gives out for it.
//!
//! The API server binds one listener per entry of its bind list
//! (`server.listen_addrs`, else `server.listen_addr`, after any `--bind` /
//! `--bind-addrs` override) on `server.listen_port`, and serves HTTPS when
//! `server.tls` is set on a build with the `tls` feature. [`ApiListen`] is
//! that, as bound at start. It is deliberately not read from the live
//! config: the listeners are never rebound, so a change to the `server`
//! block lands on the next restart, and until then the live config names
//! addresses the API is not listening on.
//!
//! ## Advertised addresses
//!
//! What the node tells NMOS controllers about its API — the IS-04 node
//! resource's `href` and `api.endpoints`, on `/self` and in its registration
//! with a registry, both built by `api::nmos::build_node_value` — comes from
//! [`ApiListen::advertised`], looked up on the host's interfaces each time it
//! is asked, so it follows addresses as they come and go:
//!
//! - a `0.0.0.0` bind gives every IPv4 address of every interface that is
//!   up, and a `[::]` bind every IPv6 one but link-local (`fe80::/10`), the
//!   addresses the mDNS record names for the same bind (`api::nmos_mdns`).
//!   Unlike the record it takes in point-to-point links too: a controller
//!   can reach the API across a VPN, where multicast does not go. Should the
//!   lookup find none (the host's interfaces cannot be listed, say), the
//!   source address of the family's default route stands in, and without
//!   one the family's loopback address, both of which the bind serves;
//! - any other bind address gives itself, loopback included;
//! - a loopback address is left out when any other address is left, since
//!   a controller on another host cannot use it, so only a bind to loopback
//!   alone — the default, `127.0.0.1` and `[::1]` — advertises loopback;
//! - the source address of the host's IPv4 default route, then of its IPv6
//!   one, comes first when it is among them, so the one `href` names the
//!   address the host reaches the rest of the network from.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};

use super::nmos_mdns::{AnnouncedAddr, announced_addrs, wildcard_v6_names};
use crate::config::models::ServerConfig;

/// The API server's listeners as bound at start (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiListen {
    /// The bind list, parsed by `config::validation::parse_listen_addrs`:
    /// never empty, no address twice.
    pub ips: Vec<IpAddr>,
    /// The port every listener binds.
    pub port: u16,
    /// Whether the listeners serve HTTPS: `server.tls` is set and the build
    /// has the `tls` feature (without it the server warns and serves HTTP).
    pub https: bool,
}

impl ApiListen {
    /// The listeners `server` binds: its effective bind list
    /// (`ServerConfig::effective_listen_addrs`), its port and its TLS state.
    pub fn from_server(server: &ServerConfig) -> anyhow::Result<Self> {
        let ips = crate::config::validation::parse_listen_addrs(
            &server.effective_listen_addrs(),
            "server",
        )?;
        Ok(Self {
            ips,
            port: server.listen_port,
            https: cfg!(feature = "tls") && server.tls.is_some(),
        })
    }

    /// One socket address per listener.
    pub fn socket_addrs(&self) -> Vec<SocketAddr> {
        self.ips.iter().map(|ip| SocketAddr::new(*ip, self.port)).collect()
    }

    /// The addresses to give out for the API now, looked up on the host's
    /// interfaces and routes (module docs).
    pub fn advertised(&self) -> AdvertisedApi {
        let preferred: Vec<IpAddr> = [default_route_source_v4(), default_route_source_v6()]
            .into_iter()
            .flatten()
            .collect();
        self.advertise_on(&interface_addrs(), &preferred)
    }

    /// The addresses to give out for the API on a host whose interfaces
    /// that are up hold `interface` and whose default routes leave from
    /// `preferred`, in order of preference (module docs).
    pub(super) fn advertise_on(&self, interface: &[IpAddr], preferred: &[IpAddr]) -> AdvertisedApi {
        let mut hosts: Vec<IpAddr> = Vec::with_capacity(self.ips.len());
        for announced in announced_addrs(&self.ips) {
            let (in_family, loopback): (fn(IpAddr) -> bool, IpAddr) = match announced {
                AnnouncedAddr::One(ip) => {
                    add_once(&mut hosts, ip);
                    continue;
                }
                AnnouncedAddr::AllV4 => (|ip: IpAddr| ip.is_ipv4(), Ipv4Addr::LOCALHOST.into()),
                AnnouncedAddr::AllV6 => (wildcard_v6_names, Ipv6Addr::LOCALHOST.into()),
            };
            let mut found = false;
            for ip in interface.iter().copied().filter(|ip| in_family(*ip)) {
                add_once(&mut hosts, ip);
                found = true;
            }
            if !found {
                // Nothing listed: the default route's source address is one
                // the wildcard serves, and a better stand-in than loopback,
                // which a controller on another host cannot use.
                for ip in preferred.iter().copied().filter(|ip| in_family(*ip)) {
                    add_once(&mut hosts, ip);
                    found = true;
                }
            }
            if !found {
                add_once(&mut hosts, loopback);
            }
        }
        if hosts.iter().any(|ip| !ip.is_loopback()) {
            hosts.retain(|ip| !ip.is_loopback());
        }
        for first in preferred.iter().rev() {
            if let Some(at) = hosts.iter().position(|ip| ip == first) {
                let ip = hosts.remove(at);
                hosts.insert(0, ip);
            }
        }
        AdvertisedApi {
            hosts,
            port: self.port,
            https: self.https,
        }
    }
}

/// Push `ip` onto `hosts` unless it is there already.
fn add_once(hosts: &mut Vec<IpAddr>, ip: IpAddr) {
    if !hosts.contains(&ip) {
        hosts.push(ip);
    }
}

/// The API's addresses as the node gives them out: from
/// [`ApiListen::advertised`], never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisedApi {
    hosts: Vec<IpAddr>,
    port: u16,
    https: bool,
}

impl AdvertisedApi {
    /// The addresses, the preferred one first.
    pub fn hosts(&self) -> &[IpAddr] {
        &self.hosts
    }

    /// The port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `https` or `http`, as IS-04 spells an endpoint's `protocol`.
    pub fn protocol(&self) -> &'static str {
        if self.https { "https" } else { "http" }
    }

    /// The URL of the IS-04 Node API at the first address, an IPv6 one in
    /// brackets.
    pub fn node_api_href(&self) -> String {
        format!(
            "{}://{}/x-nmos/node/v1.3/",
            self.protocol(),
            SocketAddr::new(self.hosts[0], self.port)
        )
    }
}

/// The addresses of the host's interfaces that are up, in the order the
/// host lists them; none when they cannot be listed.
fn interface_addrs() -> Vec<IpAddr> {
    // Every `GET /self` and every registration tick lists them, so a failure
    // that lasts is warned of once, not at each of those.
    static LISTING: FailureLatch = FailureLatch::new();
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            if LISTING.succeeded() {
                tracing::info!("the host's interface addresses can be listed again");
            }
            interfaces
                .into_iter()
                .filter(|interface| interface.is_oper_up())
                .map(|interface| interface.ip())
                .collect()
        }
        Err(e) => {
            if LISTING.failed() {
                tracing::warn!(
                    "cannot list the host's interface addresses ({e}); a wildcard API \
                     bind advertises the source address of its family's default route, \
                     else its loopback address, until they can be"
                );
            } else {
                tracing::debug!("cannot list the host's interface addresses ({e})");
            }
            Vec::new()
        }
    }
}

/// Whether the last attempt at something failed, so that a failure that
/// lasts is reported once rather than at every attempt.
struct FailureLatch(AtomicBool);

impl FailureLatch {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Record a failure: true when it is the first since the last success.
    fn failed(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }

    /// Record a success: true when it ends a run of failures.
    fn succeeded(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

/// The source address of the host's IPv4 default route: the address it
/// sends from to reach a public address (`8.8.8.8`), if it has a route
/// there.
pub fn default_route_source_v4() -> Option<IpAddr> {
    route_source(SocketAddr::from((Ipv4Addr::new(8, 8, 8, 8), 80)))
}

/// The source address of the host's IPv6 default route, as
/// [`default_route_source_v4`] (`2001:4860:4860::8888`).
fn default_route_source_v6() -> Option<IpAddr> {
    route_source(SocketAddr::from((
        Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
        80,
    )))
}

/// The address the host would send from to `probe`. Connecting a UDP
/// socket only looks the route up: nothing is sent.
fn route_source(probe: SocketAddr) -> Option<IpAddr> {
    let local: SocketAddr = match probe {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(local).ok()?;
    socket.connect(probe).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    fn listen(bind: &[&str]) -> ApiListen {
        ApiListen {
            ips: ips(bind),
            port: 8080,
            https: false,
        }
    }

    /// A host with loopback, two LAN addresses, a ULA, a global and a
    /// link-local IPv6 address, as `getifaddrs` lists them.
    const HOST: &[&str] = &[
        "127.0.0.1",
        "192.168.1.10",
        "10.20.0.5",
        "::1",
        "fd00::5",
        "2001:db8::5",
        "fe80::1c2b:3cff:fe4d:5e6f",
    ];

    fn hosts_on(bind: &[&str], preferred: &[&str]) -> Vec<IpAddr> {
        listen(bind)
            .advertise_on(&ips(HOST), &ips(preferred))
            .hosts()
            .to_vec()
    }

    #[test]
    fn the_default_loopback_bind_advertises_loopback() {
        let server = ServerConfig::default();
        let api = ApiListen::from_server(&server).unwrap();
        assert_eq!(api.ips, ips(&["127.0.0.1", "::1"]));
        assert_eq!(
            api.advertise_on(&ips(HOST), &ips(&["192.168.1.10"])).hosts(),
            ips(&["127.0.0.1", "::1"])
        );
    }

    #[test]
    fn a_wildcard_bind_advertises_the_host_addresses_of_its_family() {
        assert_eq!(hosts_on(&["0.0.0.0"], &[]), ips(&["192.168.1.10", "10.20.0.5"]));
        assert_eq!(hosts_on(&["::"], &[]), ips(&["fd00::5", "2001:db8::5"]));
        assert_eq!(
            hosts_on(&["0.0.0.0", "::"], &[]),
            ips(&["192.168.1.10", "10.20.0.5", "fd00::5", "2001:db8::5"])
        );
    }

    /// A wildcard that finds no address of its family on the host falls
    /// back to the family's loopback, which it serves, and that loopback is
    /// then left out like any other once a LAN address is advertised.
    #[test]
    fn a_wildcard_with_nothing_found_stands_in_its_loopback() {
        let api = listen(&["0.0.0.0", "::"]);
        assert_eq!(api.advertise_on(&[], &[]).hosts(), ips(&["127.0.0.1", "::1"]));
        assert_eq!(
            api.advertise_on(&ips(&["127.0.0.1", "192.168.1.10", "fe80::1"]), &[])
                .hosts(),
            ips(&["192.168.1.10"])
        );
    }

    /// With the interfaces not listed (a failed `getifaddrs`), a wildcard
    /// names the source address of its family's default route, which it
    /// serves, rather than loopback: a host bound to `0.0.0.0` must not tell
    /// a registry its API is at `127.0.0.1` for want of a listing.
    #[test]
    fn a_wildcard_with_nothing_listed_names_its_default_route_source() {
        assert_eq!(
            listen(&["0.0.0.0"]).advertise_on(&[], &ips(&["192.168.1.10"])).hosts(),
            ips(&["192.168.1.10"])
        );
        let both = listen(&["0.0.0.0", "::"]);
        assert_eq!(
            both.advertise_on(&[], &ips(&["192.168.1.10", "2001:db8::5"])).hosts(),
            ips(&["192.168.1.10", "2001:db8::5"])
        );
        // Each family takes its own route's source: a host with no IPv6
        // default route keeps `::1` for `[::]`, which is then left out beside
        // the IPv4 address.
        assert_eq!(
            both.advertise_on(&[], &ips(&["192.168.1.10"])).hosts(),
            ips(&["192.168.1.10"])
        );
        assert_eq!(
            listen(&["::"]).advertise_on(&[], &ips(&["192.168.1.10"])).hosts(),
            ips(&["::1"])
        );
        // A listing that holds the family wins over the route.
        assert_eq!(
            listen(&["0.0.0.0"])
                .advertise_on(&ips(&["10.20.0.5"]), &ips(&["192.168.1.10"]))
                .hosts(),
            ips(&["10.20.0.5"])
        );
    }

    /// A lasting failure is reported at its first attempt and again only
    /// after a success has ended it.
    #[test]
    fn a_failure_latch_reports_each_run_of_failures_once() {
        let latch = FailureLatch::new();
        assert!(!latch.succeeded());
        assert!(latch.failed());
        assert!(!latch.failed());
        assert!(!latch.failed());
        assert!(latch.succeeded());
        assert!(!latch.succeeded());
        assert!(latch.failed());
    }

    #[test]
    fn a_specific_bind_advertises_exactly_its_addresses() {
        assert_eq!(
            hosts_on(&["192.168.1.10", "fd00::5"], &[]),
            ips(&["192.168.1.10", "fd00::5"])
        );
        // An address the host has not listed (another network namespace's
        // view, say) still names itself: the listener is bound there.
        assert_eq!(hosts_on(&["203.0.113.7"], &[]), ips(&["203.0.113.7"]));
    }

    /// Loopback beside a LAN address is never advertised: a controller on
    /// another host would take it for the node's own address.
    #[test]
    fn loopback_is_left_out_beside_a_lan_address() {
        assert_eq!(hosts_on(&["127.0.0.1", "192.168.1.10"], &[]), ips(&["192.168.1.10"]));
        assert_eq!(hosts_on(&["127.0.0.1", "::"], &[]), ips(&["fd00::5", "2001:db8::5"]));
        assert_eq!(hosts_on(&["::1", "10.20.0.5"], &[]), ips(&["10.20.0.5"]));
    }

    /// The default-route source comes first, IPv4 before IPv6, so `href`
    /// names it, and a preference that is not advertised changes nothing.
    #[test]
    fn the_default_route_source_comes_first() {
        assert_eq!(
            hosts_on(&["0.0.0.0", "::"], &["10.20.0.5", "2001:db8::5"]),
            ips(&["10.20.0.5", "2001:db8::5", "192.168.1.10", "fd00::5"])
        );
        assert_eq!(
            hosts_on(&["192.168.1.10"], &["10.20.0.5"]),
            ips(&["192.168.1.10"])
        );
    }

    #[test]
    fn the_bind_list_wins_over_the_legacy_address() {
        let mut server = ServerConfig {
            listen_addr: "127.0.0.1".into(),
            listen_addrs: Some(vec!["0.0.0.0".into(), "[::]".into()]),
            listen_port: 8443,
            ..ServerConfig::default()
        };
        let api = ApiListen::from_server(&server).unwrap();
        assert_eq!(api.ips, ips(&["0.0.0.0", "::"]));
        assert_eq!(api.port, 8443);
        assert_eq!(
            api.socket_addrs(),
            ["0.0.0.0:8443".parse().unwrap(), "[::]:8443".parse().unwrap()]
        );

        // With no list the legacy address is the bind.
        server.listen_addrs = None;
        server.listen_addr = "192.168.1.10".into();
        assert_eq!(ApiListen::from_server(&server).unwrap().ips, ips(&["192.168.1.10"]));
    }

    #[test]
    fn https_follows_the_servers_tls() {
        let mut server = ServerConfig::default();
        assert!(!ApiListen::from_server(&server).unwrap().https);
        server.tls = Some(crate::config::models::TlsConfig {
            cert_path: "/etc/bilbycast/cert.pem".into(),
            key_path: "/etc/bilbycast/key.pem".into(),
        });
        let api = ApiListen::from_server(&server).unwrap();
        assert_eq!(api.https, cfg!(feature = "tls"));
        let advertised = api.advertise_on(&[], &[]);
        assert_eq!(advertised.protocol(), if cfg!(feature = "tls") { "https" } else { "http" });
    }

    #[test]
    fn the_href_names_the_first_address_with_its_scheme() {
        let mut api = listen(&["fd00::5", "192.168.1.10"]);
        assert_eq!(
            api.advertise_on(&[], &[]).node_api_href(),
            "http://[fd00::5]:8080/x-nmos/node/v1.3/"
        );
        api.https = true;
        api.port = 8443;
        let advertised = api.advertise_on(&[], &ips(&["192.168.1.10"]));
        assert_eq!(advertised.node_api_href(), "https://192.168.1.10:8443/x-nmos/node/v1.3/");
        assert_eq!(advertised.protocol(), "https");
        assert_eq!(advertised.port(), 8443);
    }

    /// The live lookup on this host never advertises an unspecified
    /// address, and never loopback beside another address.
    #[test]
    fn the_live_lookup_names_real_addresses() {
        let advertised = listen(&["0.0.0.0", "::"]).advertised();
        let hosts = advertised.hosts();
        assert!(!hosts.is_empty());
        assert!(hosts.iter().all(|ip| !ip.is_unspecified()), "{hosts:?}");
        if hosts.iter().any(|ip| !ip.is_loopback()) {
            assert!(hosts.iter().all(|ip| !ip.is_loopback()), "{hosts:?}");
        }
    }
}
