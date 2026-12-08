// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! QUIC connection utilities for tunnel clients.
//!
//! Provides helpers to create QUIC client endpoints with self-signed certs
//! (relay mode trusts the relay's cert) and QUIC server endpoints for direct mode.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use quinn::{ClientConfig, Connection, Endpoint, TransportConfig, VarInt};

use super::protocol::{CLOSE_SHUTTING_DOWN, EDGE_SHUTTING_DOWN};

/// The QUIC connections the edge's tunnels are on, relayed and direct, each
/// with its endpoint, so that a stopping edge can close them saying why
/// ([`close`]).
#[derive(Clone, Default)]
pub struct Connections {
    held: Arc<DashMap<u64, (Endpoint, Connection)>>,
    next: Arc<AtomicU64>,
}

/// A connection's place in [`Connections`], given up when this is dropped:
/// held for as long as the tunnel uses the connection.
pub struct Held {
    id: u64,
    held: Arc<DashMap<u64, (Endpoint, Connection)>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.held.remove(&self.id);
    }
}

impl Connections {
    /// Hold `conn`, on `endpoint`, for as long as the answer is kept.
    pub fn hold(&self, endpoint: &Endpoint, conn: &Connection) -> Held {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.held.insert(id, (endpoint.clone(), conn.clone()));
        Held { id, held: self.held.clone() }
    }

    /// Every connection held now, with its endpoint. What is taken keeps each
    /// connection open after its tunnel has let go of it: a connection whose
    /// last handle is dropped is closed with code 0, which says nothing.
    pub fn taken(&self) -> Vec<(Endpoint, Connection)> {
        self.held.iter().map(|held| held.value().clone()).collect()
    }
}

/// Close each of `connections` with [`CLOSE_SHUTTING_DOWN`], refuse new ones on
/// their endpoints, and wait up to `within` for quinn to be done with them.
///
/// Nothing is waited for when there is nothing to close. The CONNECTION_CLOSE
/// goes out with the endpoint's next transmit; what is waited for is quinn
/// holding each closed connection for three probe timeouts, to send the close
/// again to a peer that did not hear it — and before anything, for the endpoint
/// to send it at all, which it would not do in a process that exits at once.
pub async fn close(connections: Vec<(Endpoint, Connection)>, within: Duration) {
    if connections.is_empty() {
        return;
    }
    let code = VarInt::from_u32(CLOSE_SHUTTING_DOWN);
    for (endpoint, _) in &connections {
        endpoint.close(code, EDGE_SHUTTING_DOWN);
    }
    let idle = futures_util::future::join_all(connections.iter().map(|(endpoint, _)| endpoint.wait_idle()));
    if tokio::time::timeout(within, idle).await.is_err() {
        tracing::info!("tunnel connections still closing after {within:?}, stopping anyway");
    }
}

/// Whether `conn` was closed by its peer because the peer is stopping, with
/// [`CLOSE_SHUTTING_DOWN`]: a relay after v0.21.0 does, on SIGTERM or SIGINT.
pub fn closed_by_stopping_peer(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(quinn::ConnectionError::ApplicationClosed(close))
            if close.error_code == VarInt::from_u32(CLOSE_SHUTTING_DOWN)
    )
}

/// Whether `e` is a connection its peer refused (`CONNECTION_REFUSED`), as the
/// endpoint of a relay that is stopping does: quinn refuses every new connection
/// once [`Endpoint::close`] has been called.
pub fn refused(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref(),
        Some(quinn::ConnectionError::ConnectionClosed(close))
            if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
    )
}

/// Create a QUIC client endpoint suitable for connecting to a relay or direct peer.
///
/// Uses a permissive TLS verifier since relay servers typically use self-signed
/// certificates. The ALPN protocol is set based on the connection mode.
pub fn make_client_endpoint(alpn: &[u8]) -> anyhow::Result<Endpoint> {
    let crypto = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification))
        .with_no_client_auth();

    let mut crypto = crypto;
    crypto.alpn_protocols = vec![alpn.to_vec()];

    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(1024u32.into());
    transport.max_concurrent_uni_streams(256u32.into());
    // 2 MB datagram buffers for SRT traffic (~1500 packets in-flight).
    transport.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
    transport.datagram_send_buffer_size(2 * 1024 * 1024);
    // Failover tuning: 5 missed keep-alives before declaring dead, tolerates
    // typical Starlink handovers / mobile cell-handoffs without flapping.
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(25).try_into()?));

    let mut client_config = ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
    ));
    client_config.transport_config(Arc::new(transport));

    // What `Endpoint::client("0.0.0.0:0")` builds, with the tunnel's socket
    // buffers: quinn leaves the UDP socket at the kernel default, which the
    // datagram carrier overruns at contribution bitrates (edge#165).
    let socket = sized_udp_socket("0.0.0.0:0".parse()?)?;
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow::anyhow!("no async runtime for quinn"))?;
    let mut endpoint = Endpoint::new(quinn::EndpointConfig::default(), None, socket, runtime)?;
    endpoint.set_default_client_config(client_config);

    Ok(endpoint)
}

/// Connect to a QUIC server at the given address.
pub async fn connect(
    endpoint: &Endpoint,
    addr: SocketAddr,
    server_name: &str,
) -> anyhow::Result<quinn::Connection> {
    let conn = endpoint.connect(addr, server_name)?.await?;
    Ok(conn)
}

/// Create a QUIC server endpoint for direct-mode listening.
///
/// Generates a self-signed certificate if no cert/key PEM is provided.
pub fn make_server_endpoint(
    bind_addr: SocketAddr,
    alpn: &[u8],
    cert_pem: Option<&str>,
    key_pem: Option<&str>,
) -> anyhow::Result<Endpoint> {
    let (cert_chain, key) = match (cert_pem, key_pem) {
        (Some(cert), Some(key)) => {
            let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
                rustls_pemfile::certs(&mut cert.as_bytes())
                    .collect::<Result<Vec<_>, _>>()?;
            let key = rustls_pemfile::private_key(&mut key.as_bytes())?
                .ok_or_else(|| anyhow::anyhow!("No private key found in PEM"))?;
            (certs, key)
        }
        _ => {
            // Generate self-signed cert
            let cert = rcgen::generate_simple_self_signed(vec!["bilbycast-edge".into()])?;
            let cert_der = rustls::pki_types::CertificateDer::from(cert.cert);
            let key_der = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der())
                .map_err(|e| anyhow::anyhow!("Invalid key DER: {e}"))?;
            (vec![cert_der], key_der)
        }
    };

    let mut server_crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)?;
    server_crypto.alpn_protocols = vec![alpn.to_vec()];

    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(1024u32.into());
    transport.max_concurrent_uni_streams(256u32.into());
    transport.datagram_receive_buffer_size(Some(2 * 1024 * 1024));
    transport.datagram_send_buffer_size(2 * 1024 * 1024);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(25).try_into()?));

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)?,
    ));
    server_config.transport_config(Arc::new(transport));

    // What `Endpoint::server` builds, with the tunnel's socket buffers (see
    // `make_client_endpoint`).
    let socket = sized_udp_socket(bind_addr)?;
    let runtime = quinn::default_runtime().ok_or_else(|| anyhow::anyhow!("no async runtime for quinn"))?;
    let endpoint = Endpoint::new(quinn::EndpointConfig::default(), Some(server_config), socket, runtime)?;
    Ok(endpoint)
}

/// A UDP socket bound to `addr` with the tunnel's socket buffers. Otherwise
/// the socket `std::net::UdpSocket::bind` makes, which is what quinn's own
/// `Endpoint::client` / `Endpoint::server` bind for an IPv4 or a fixed
/// address: no `SO_REUSEADDR`, the host's `IPV6_V6ONLY` default.
fn sized_udp_socket(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    crate::util::socket::set_socket_buffers(
        &socket,
        super::udp_forwarder::FORWARDER_SOCK_BUF_BYTES,
        super::udp_forwarder::FORWARDER_SOCK_BUF_BYTES,
    );
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// TLS certificate verifier that accepts any server certificate.
/// Used for relay connections where the relay uses self-signed certs.
#[derive(Debug)]
struct SkipServerVerification;

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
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
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
        ]
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;
    use crate::tunnel::protocol::ALPN_RELAY;

    /// A stopping edge's connection is sent its close before [`close`] returns,
    /// although nothing runs on the edge after it: the edge leaves through
    /// `_exit`. The peer hears it then, not at its 25 s idle timeout.
    #[test]
    fn the_close_is_sent_before_close_returns() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // The peer lives on: a runtime of its own.
        let peer = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let server = peer
            .block_on(async { make_server_endpoint("127.0.0.1:0".parse().unwrap(), ALPN_RELAY, None, None) })
            .unwrap();
        let addr = server.local_addr().unwrap();
        let (heard_tx, heard) = std::sync::mpsc::channel();
        peer.spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let _ = heard_tx.send(conn.closed().await);
        });

        // Nothing runs on the edge's runtime but what it is blocked on.
        let edge = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let connections = Connections::default();
        let held = edge.block_on(async {
            let endpoint = make_client_endpoint(ALPN_RELAY).unwrap();
            let conn = connect(&endpoint, addr, "relay").await.unwrap();
            connections.hold(&endpoint, &conn)
        });
        let since = std::time::Instant::now();
        edge.block_on(close(connections.taken(), Duration::from_secs(1)));
        assert!(since.elapsed() <= Duration::from_millis(1100), "{:?}", since.elapsed());
        drop(held);
        edge.shutdown_background();

        match heard.recv_timeout(Duration::from_secs(10)).expect("the peer was not told") {
            quinn::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.error_code, VarInt::from_u32(CLOSE_SHUTTING_DOWN));
                assert_eq!(&close.reason[..], EDGE_SHUTTING_DOWN);
            }
            other => panic!("{other:?}"),
        }
    }

    /// Nothing to close is no wait.
    #[tokio::test]
    async fn nothing_to_close_takes_no_time() {
        let since = tokio::time::Instant::now();
        close(Connections::default().taken(), Duration::from_secs(5)).await;
        assert!(since.elapsed() < Duration::from_millis(100));
    }

    /// A connection is held for as long as its tunnel keeps it.
    #[tokio::test]
    async fn a_connection_is_held_while_it_is_kept() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), ALPN_RELAY, None, None).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            conn.closed().await;
        });
        let endpoint = make_client_endpoint(ALPN_RELAY).unwrap();
        let conn = connect(&endpoint, addr, "relay").await.unwrap();
        let connections = Connections::default();
        let held = connections.hold(&endpoint, &conn);
        assert_eq!(connections.taken().len(), 1);
        drop(held);
        assert!(connections.taken().is_empty());
    }
}
