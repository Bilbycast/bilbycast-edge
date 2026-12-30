// Copyright (c) 2026 Softside Tech Pty Ltd. All rights reserved.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! RTMP client — connects to an RTMP server and publishes media.
//!
//! Performs the client-side RTMP handshake, `connect`, `createStream`,
//! and `publish` commands. Once publishing, provides methods to send
//! FLV-wrapped H.264 video and AAC audio tags.
//!
//! `rtmps://` is RTMP inside TLS from the first byte. Nothing of the session
//! is sent until the server has proved its certificate, and nothing falls back
//! to plain RTMP.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::{BufMut, BytesMut};
use rustls::RootCertStore;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::amf0::{self, Amf0Value};
use super::chunk::{ChunkReader, ChunkWriter, msg_type, DESIRED_CHUNK_SIZE};
use crate::manager::link::{connect_first, happy_eyeballs_order};

/// How long the server has to take the connection, then to set up the session
/// on it, then to take each message it is sent. One that falls silent would
/// hold the output for ever, with nothing to tell it from a slow one.
const SERVER_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`RtmpClient::close`] waits for the server to take its goodbye.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the server has to finish the TLS handshake of an `rtmps://` URL. A
/// plain RTMP server takes the opening for the start of its own handshake and
/// waits for the rest without a word.
#[cfg(feature = "tls")]
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What a session runs over: a TCP connection, or TLS on one.
trait Transport: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Transport for T {}

/// `step`, unless the server has kept it waiting for [`SERVER_TIMEOUT`].
async fn in_time<T>(step: impl Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(SERVER_TIMEOUT, step).await {
        Ok(done) => done,
        Err(_) => bail!("no answer in {} s", SERVER_TIMEOUT.as_secs()),
    }
}

/// An RTMP client session connected to a server in publish mode.
pub struct RtmpClient {
    writer: ChunkWriter,
    reader: ChunkReader,
    stream: Box<dyn Transport>,
    stream_id: u32,
}

/// Why an RTMP connect/publish attempt failed, when the *server actively
/// rejected* it or TLS could not be set up with it (as opposed to a
/// transport-level failure like an unreachable host, a reset, or a timeout —
/// those stay plain `anyhow` errors and the caller treats them as a generic
/// connect failure).
///
/// This is inserted into the `anyhow` error chain at the rejection sites
/// so the output task can tell an actionable config problem (a bad or
/// expired stream key, a wrong app path) apart from "the server is down"
/// and raise the right operator alarm. Recover it from a returned error
/// with `err.chain().find_map(|c| c.downcast_ref::<RtmpConnectError>())`.
#[derive(Debug, Clone)]
pub struct RtmpConnectError {
    pub kind: RtmpFailureKind,
    /// The server-supplied `onStatus` / `_error` code when present
    /// (e.g. `"NetStream.Publish.BadName"`). RTMP has no dedicated
    /// "expired key" code — servers signal a bad/expired/duplicate key
    /// via a generic publish rejection or by dropping the socket.
    pub server_code: Option<String>,
}

/// The failures [`RtmpConnectError`] distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Two are found by a TLS handshake. The library exports the enum, the binary does not.
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub enum RtmpFailureKind {
    /// The server rejected the `publish` command. Overwhelmingly this is a
    /// wrong / expired stream key, but it also covers a key already in use
    /// (a second concurrent session) or a publish otherwise denied.
    /// Retrying without fixing the key won't help.
    PublishRejected,
    /// The server rejected the `connect` command (app not found / denied) —
    /// typically a wrong destination URL or app path.
    ConnectRejected,
    /// `rtmps://`: the server's certificate did not stand up (expired, for
    /// another host, from no public authority). Nothing was sent to it.
    CertificateRefused,
    /// `rtmps://`: no TLS session came up for any other reason, most often a
    /// server that takes plain RTMP on that port.
    TlsFailed,
}

impl std::fmt::Display for RtmpConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            RtmpFailureKind::PublishRejected => write!(f, "stream key rejected")?,
            RtmpFailureKind::ConnectRejected => write!(f, "connect rejected")?,
            RtmpFailureKind::CertificateRefused => write!(f, "server certificate refused")?,
            RtmpFailureKind::TlsFailed => write!(f, "no TLS session")?,
        }
        if let Some(code) = &self.server_code {
            write!(f, ": {code}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RtmpConnectError {}

/// A TCP connection to `host`. Its addresses are raced, so one that never
/// answers leaves time for the others.
pub(crate) async fn dial(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let addrs: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
    Ok(connect_first(&happy_eyeballs_order(&addrs), TcpStream::connect).await?.1)
}

impl RtmpClient {
    /// Connect to an RTMP server, perform handshake, and enter publish mode.
    ///
    /// `url` should be the full RTMP URL including app path, e.g.
    /// `rtmp://live.twitch.tv/app/stream_key` or `rtmp://host:1935/live`.
    /// `stream_key` is sent in the `publish` command. An `rtmps://` server
    /// needs a certificate for the URL's host from a public authority.
    pub async fn connect(url: &str, stream_key: &str) -> Result<Self> {
        let public = || RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self::connect_trusting(url, stream_key, public).await
    }

    /// [`connect`](Self::connect), trusting the authorities `roots` gives.
    async fn connect_trusting(url: &str, stream_key: &str, roots: impl FnOnce() -> RootCertStore) -> Result<Self> {
        let (host, port, app, tc_url) = parse_rtmp_url(url)?;

        tracing::debug!("RTMP client connecting to {}:{} app='{}'", host, port, app);

        let tcp = in_time(async { Ok(dial(&host, port).await?) })
            .await
            .with_context(|| format!("RTMP: failed to connect to {host}:{port}"))?;
        tcp.set_nodelay(true).ok();
        let stream: Box<dyn Transport> = if url.starts_with(RTMPS) {
            start_tls(tcp, &host, roots())
                .await
                .with_context(|| format!("RTMPS: TLS with {host}:{port} failed"))?
        } else {
            Box::new(tcp)
        };

        let mut client = Self {
            writer: ChunkWriter::new(),
            reader: ChunkReader::new(),
            stream,
            stream_id: 0,
        };
        in_time(client.start_publish(app, tc_url, stream_key))
            .await
            .with_context(|| format!("RTMP: no session with {host}:{port}"))?;
        Ok(client)
    }

    /// Set the session up on a fresh connection, from the RTMP handshake to
    /// the server's word that the publish has started.
    async fn start_publish(&mut self, app: String, tc_url: String, stream_key: &str) -> Result<()> {
        // 1. Handshake
        client_handshake(&mut self.stream).await?;
        tracing::debug!("RTMP handshake complete");

        // 2. Set Chunk Size
        self.writer.write_set_chunk_size(&mut self.stream, DESIRED_CHUNK_SIZE).await?;

        // 3. Send Window Ack Size
        let mut buf = BytesMut::with_capacity(4);
        buf.put_u32(2_500_000);
        self.writer.write_message(&mut self.stream, 2, msg_type::WINDOW_ACK_SIZE, 0, 0, &buf).await?;
        self.stream.flush().await?;

        // 4. Send connect
        let connect_payload = amf0::encode_values(&[
            Amf0Value::String("connect".into()),
            Amf0Value::Number(1.0), // txId
            Amf0Value::Object(vec![
                ("app".into(), Amf0Value::String(app)),
                ("type".into(), Amf0Value::String("nonprivate".into())),
                ("flashVer".into(), Amf0Value::String("FMLE/3.0 (compatible; bilbycast-edge)".into())),
                ("tcUrl".into(), Amf0Value::String(tc_url)),
            ]),
        ]);
        self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, 0, 0, &connect_payload).await?;
        self.stream.flush().await?;

        // 5. Read until _result for connect
        self.wait_for_result(1.0).await
            .context("RTMP: connect rejected by server")?;
        tracing::debug!("RTMP connect accepted");

        // 6. releaseStream
        let payload = amf0::encode_values(&[
            Amf0Value::String("releaseStream".into()),
            Amf0Value::Number(2.0),
            Amf0Value::Null,
            Amf0Value::String(stream_key.into()),
        ]);
        self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, 0, 0, &payload).await?;

        // 7. FCPublish
        let payload = amf0::encode_values(&[
            Amf0Value::String("FCPublish".into()),
            Amf0Value::Number(3.0),
            Amf0Value::Null,
            Amf0Value::String(stream_key.into()),
        ]);
        self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, 0, 0, &payload).await?;

        // 8. createStream
        let payload = amf0::encode_values(&[
            Amf0Value::String("createStream".into()),
            Amf0Value::Number(4.0),
            Amf0Value::Null,
        ]);
        self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, 0, 0, &payload).await?;
        self.stream.flush().await?;

        // 9. Read _result for createStream to get stream_id
        let stream_id = self.wait_for_create_stream_result(4.0).await
            .context("RTMP: createStream failed")?;
        self.stream_id = stream_id;
        tracing::debug!("RTMP createStream: stream_id={}", stream_id);

        // 10. publish
        let payload = amf0::encode_values(&[
            Amf0Value::String("publish".into()),
            Amf0Value::Number(5.0),
            Amf0Value::Null,
            Amf0Value::String(stream_key.into()),
            Amf0Value::String("live".into()),
        ]);
        self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, stream_id, 0, &payload).await?;
        self.stream.flush().await?;

        // 11. Wait for onStatus NetStream.Publish.Start
        self.wait_for_publish_start().await
            .context("RTMP: publish rejected by server")?;
        tracing::info!("RTMP publish started on stream_id={}", stream_id);

        Ok(())
    }

    /// Send a video tag (FLV format) to the server. A send that fails, or is
    /// dropped before it ends, can leave half a message on the wire: the
    /// session is then over, and is dropped rather than closed.
    pub async fn send_video(&mut self, data: &[u8], timestamp_ms: u32) -> Result<()> {
        in_time(self.writer.write_message(
            &mut self.stream, 5, msg_type::VIDEO, self.stream_id, timestamp_ms, data,
        ))
        .await
        .context("RTMP: the server is not taking video")
    }

    /// Send an audio tag (FLV format) to the server, as [`send_video`](Self::send_video).
    pub async fn send_audio(&mut self, data: &[u8], timestamp_ms: u32) -> Result<()> {
        in_time(self.writer.write_message(
            &mut self.stream, 4, msg_type::AUDIO, self.stream_id, timestamp_ms, data,
        ))
        .await
        .context("RTMP: the server is not taking audio")
    }

    /// Flush the underlying stream: TLS may hold the end of a tag until then.
    pub async fn flush(&mut self) -> Result<()> {
        in_time(async { Ok(self.stream.flush().await?) }).await.context("RTMP flush failed")
    }

    /// Gracefully close the publish session, or give up on a server that does
    /// not take the goodbye.
    pub async fn close(&mut self) {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.end_publish()).await;
    }

    async fn end_publish(&mut self) {
        let payload = amf0::encode_values(&[
            Amf0Value::String("FCUnpublish".into()),
            Amf0Value::Number(6.0),
            Amf0Value::Null,
        ]);
        let _ = self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, self.stream_id, 0, &payload).await;

        let payload = amf0::encode_values(&[
            Amf0Value::String("deleteStream".into()),
            Amf0Value::Number(7.0),
            Amf0Value::Null,
            Amf0Value::Number(self.stream_id as f64),
        ]);
        let _ = self.writer.write_message(&mut self.stream, 3, msg_type::COMMAND_AMF0, 0, 0, &payload).await;
        let _ = self.stream.flush().await;
        let _ = self.stream.shutdown().await;
    }

    /// Read messages until we get a _result matching the given txId.
    async fn wait_for_result(&mut self, expected_tx_id: f64) -> Result<()> {
        for _ in 0..50 {
            let msg = self.reader.read_message(&mut self.stream).await?;
            if msg.msg_type == msg_type::COMMAND_AMF0
                && let Ok(values) = amf0::decode_all(&msg.payload) {
                    let cmd = values.first().and_then(|v| v.as_str()).unwrap_or("");
                    let tx_id = values.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
                    if cmd == "_result" && tx_id == expected_tx_id {
                        return Ok(());
                    }
                    if cmd == "_error" && tx_id == expected_tx_id {
                        return Err(RtmpConnectError {
                            kind: RtmpFailureKind::ConnectRejected,
                            server_code: None,
                        }
                        .into());
                    }
                }
            // Ignore other messages (Window Ack Size, Set Peer Bandwidth, etc.)
        }
        bail!("timed out waiting for _result (txId={})", expected_tx_id);
    }

    /// Read messages until we get a _result for createStream, returning the stream_id.
    async fn wait_for_create_stream_result(&mut self, expected_tx_id: f64) -> Result<u32> {
        for _ in 0..50 {
            let msg = self.reader.read_message(&mut self.stream).await?;
            if msg.msg_type == msg_type::COMMAND_AMF0
                && let Ok(values) = amf0::decode_all(&msg.payload) {
                    let cmd = values.first().and_then(|v| v.as_str()).unwrap_or("");
                    let tx_id = values.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
                    if cmd == "_result" && tx_id == expected_tx_id {
                        let sid = values.get(3).and_then(|v| v.as_f64()).unwrap_or(1.0);
                        return Ok(sid as u32);
                    }
                    if cmd == "_error" && tx_id == expected_tx_id {
                        bail!("server returned _error for createStream");
                    }
                }
        }
        bail!("timed out waiting for createStream result");
    }

    /// Wait for onStatus with NetStream.Publish.Start.
    async fn wait_for_publish_start(&mut self) -> Result<()> {
        for _ in 0..50 {
            let msg = self.reader.read_message(&mut self.stream).await?;
            if msg.msg_type == msg_type::COMMAND_AMF0
                && let Ok(values) = amf0::decode_all(&msg.payload) {
                    let cmd = values.first().and_then(|v| v.as_str()).unwrap_or("");
                    if cmd == "onStatus" {
                        // Check for success or error
                        if let Some(info) = values.get(3) {
                            let code = info.get_property("code")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if code == "NetStream.Publish.Start" {
                                return Ok(());
                            }
                            if code.contains("Error") || code.contains("Reject") || code.contains("BadName") {
                                return Err(RtmpConnectError {
                                    kind: RtmpFailureKind::PublishRejected,
                                    server_code: Some(code.to_string()),
                                }
                                .into());
                            }
                        }
                        // Some servers send onStatus without code, treat as success
                        return Ok(());
                    }
                    if cmd == "_error" {
                        return Err(RtmpConnectError {
                            kind: RtmpFailureKind::PublishRejected,
                            server_code: None,
                        }
                        .into());
                    }
                }
        }
        bail!("timed out waiting for publish start");
    }
}

/// Start TLS on `tcp` with a server that proves to be `host` under `roots`.
#[cfg(feature = "tls")]
async fn start_tls(tcp: TcpStream, host: &str, roots: RootCertStore) -> Result<Box<dyn Transport>> {
    let name = rustls::pki_types::ServerName::try_from(host.to_string())?;
    let config = crate::util::tls::client_config_builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let failed = |kind| RtmpConnectError { kind, server_code: None };
    match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, connector.connect(name, tcp)).await {
        Ok(Ok(tls)) => Ok(Box::new(tls)),
        Ok(Err(e)) => {
            let refused = e
                .get_ref()
                .and_then(|inner| inner.downcast_ref())
                .is_some_and(|e| matches!(e, rustls::Error::InvalidCertificate(_)));
            let kind = if refused { RtmpFailureKind::CertificateRefused } else { RtmpFailureKind::TlsFailed };
            Err(anyhow::Error::from(failed(kind)).context(e))
        }
        Err(_) => Err(anyhow::Error::from(failed(RtmpFailureKind::TlsFailed))
            .context(format!("no answer in {} s", TLS_HANDSHAKE_TIMEOUT.as_secs()))),
    }
}

/// A build without TLS sends nothing to an `rtmps://` server.
#[cfg(not(feature = "tls"))]
async fn start_tls(_tcp: TcpStream, _host: &str, _roots: RootCertStore) -> Result<Box<dyn Transport>> {
    bail!("this build has no TLS (cargo feature `tls`)")
}

/// The scheme of RTMP over TLS.
const RTMPS: &str = "rtmps://";

/// Parse an RTMP URL into (host, port, app, tcUrl).
///
/// Supports: `rtmp[s]://host[:port]/app[/extra]`, on port 1935, or 443 for
/// `rtmps`, where the URL names none. IPv6 hosts must be bracketed
/// per RFC 3986 (`rtmp://[::1]:1935/live`). The stream key is NOT extracted
/// from the URL here — it's a separate parameter.
pub(crate) fn parse_rtmp_url(url: &str) -> Result<(String, u16, String, String)> {
    if !url.starts_with("rtmp://") && !url.starts_with(RTMPS) {
        anyhow::bail!("RTMP URL must start with rtmp:// or rtmps://");
    }
    let parsed = ::url::Url::parse(url).context("invalid RTMP URL")?;
    let (host, is_ipv6) = match parsed
        .host()
        .ok_or_else(|| anyhow::anyhow!("RTMP URL has no host"))?
    {
        ::url::Host::Domain(d) => (d.to_string(), false),
        ::url::Host::Ipv4(ip) => (ip.to_string(), false),
        ::url::Host::Ipv6(ip) => (ip.to_string(), true),
    };
    let port = parsed.port().unwrap_or(if url.starts_with(RTMPS) { 443 } else { 1935 });
    let app = parsed
        .path_segments()
        .and_then(|mut segs| segs.next())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("RTMP URL must contain an app path"))?
        .to_string();
    let host_in_url = if is_ipv6 {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let tc_url = format!("{}://{}:{}/{}", parsed.scheme(), host_in_url, port, app);

    Ok((host, port, app, tc_url))
}

/// Perform the client-side RTMP handshake (C0/C1/C2).
async fn client_handshake(stream: &mut impl Transport) -> Result<()> {
    // Send C0 (version 3) + C1 (1536 bytes)
    let mut c0c1 = vec![0u8; 1 + 1536];
    c0c1[0] = 3; // RTMP version
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u32;
    c0c1[1..5].copy_from_slice(&ts.to_be_bytes());
    // c0c1[5..9] = zeros (already)
    // Fill random data
    for (i, byte) in c0c1[9..].iter_mut().enumerate() {
        *byte = (i * 41 + 97) as u8;
    }
    stream.write_all(&c0c1).await.context("failed to send C0+C1")?;
    stream.flush().await?;

    // Read S0 + S1 + S2 (1 + 1536 + 1536 bytes)
    let mut s0 = [0u8; 1];
    stream.read_exact(&mut s0).await.context("failed to read S0")?;
    if s0[0] != 3 {
        bail!("unexpected RTMP server version: {}", s0[0]);
    }

    let mut s1 = vec![0u8; 1536];
    stream.read_exact(&mut s1).await.context("failed to read S1")?;

    let mut s2 = vec![0u8; 1536];
    stream.read_exact(&mut s2).await.context("failed to read S2")?;

    // Send C2 (echo of S1)
    stream.write_all(&s1).await.context("failed to send C2")?;
    stream.flush().await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rtmp_url_basic() {
        let (host, port, app, tc_url) = parse_rtmp_url("rtmp://live.twitch.tv/app").unwrap();
        assert_eq!(host, "live.twitch.tv");
        assert_eq!(port, 1935);
        assert_eq!(app, "app");
        assert_eq!(tc_url, "rtmp://live.twitch.tv:1935/app");
    }

    #[test]
    fn test_parse_rtmp_url_with_port() {
        let (host, port, app, _) = parse_rtmp_url("rtmp://localhost:1936/live").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 1936);
        assert_eq!(app, "live");
    }

    #[test]
    fn test_parse_rtmp_url_with_stream_key_in_path() {
        let (host, port, app, tc_url) = parse_rtmp_url("rtmp://syd.contribute.live-video.net/app/stream_key_here").unwrap();
        assert_eq!(host, "syd.contribute.live-video.net");
        assert_eq!(port, 1935);
        assert_eq!(app, "app");
        assert_eq!(tc_url, "rtmp://syd.contribute.live-video.net:1935/app");
    }

    #[test]
    fn test_parse_rtmp_url_ipv6_loopback() {
        let (host, port, app, tc_url) = parse_rtmp_url("rtmp://[::1]:1935/live/stream").unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 1935);
        assert_eq!(app, "live");
        assert_eq!(tc_url, "rtmp://[::1]:1935/live");
    }

    #[test]
    fn test_parse_rtmp_url_ipv6_global_default_port() {
        let (host, port, app, tc_url) = parse_rtmp_url("rtmp://[2001:db8::1]/live").unwrap();
        assert_eq!(host, "2001:db8::1");
        assert_eq!(port, 1935);
        assert_eq!(app, "live");
        assert_eq!(tc_url, "rtmp://[2001:db8::1]:1935/live");
    }

    #[test]
    fn rtmps_goes_to_443_unless_the_url_names_a_port() {
        let (_, port, app, tc_url) = parse_rtmp_url("rtmps://a.rtmps.youtube.com/live2").unwrap();
        assert_eq!((port, app.as_str()), (443, "live2"));
        assert_eq!(tc_url, "rtmps://a.rtmps.youtube.com:443/live2");
        assert_eq!(parse_rtmp_url("rtmps://host:1936/live").unwrap().1, 1936);
    }

    #[test]
    fn test_parse_rtmp_url_rejects_malformed() {
        assert!(parse_rtmp_url("rtmp://[::1/live").is_err());
        assert!(parse_rtmp_url("http://example.com/live").is_err());
    }

    /// A publishing client, and the server's end of its connection, which
    /// holds 4 KB the server has not read. Used on tokio's clock, which jumps
    /// to the next deadline once both sides wait.
    fn publishing() -> (RtmpClient, tokio::io::DuplexStream) {
        let (near, far) = tokio::io::duplex(4096);
        let client = RtmpClient {
            writer: ChunkWriter::new(),
            reader: ChunkReader::new(),
            stream: Box::new(near),
            stream_id: 1,
        };
        (client, far)
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_stops_reading_is_given_up_on() {
        let (mut client, _far) = publishing();
        let begun = tokio::time::Instant::now();
        let e = client.send_video(&[0; 100_000], 0).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "RTMP: the server is not taking video: no answer in 30 s");
        assert_eq!(begun.elapsed().as_secs(), SERVER_TIMEOUT.as_secs());
        // Nor is it waited for at the end.
        client.close().await;
        assert_eq!(begun.elapsed().as_secs(), (SERVER_TIMEOUT + CLOSE_TIMEOUT).as_secs());
    }

    /// The time runs for each message, not for the session.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_reads_slowly_is_kept() {
        let (mut client, mut far) = publishing();
        tokio::spawn(async move {
            while far.read(&mut [0; 4096]).await.is_ok_and(|n| n > 0) {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        let begun = tokio::time::Instant::now();
        for k in 0..4 {
            client.send_video(&[0; 80_000], k).await.unwrap();
            client.send_audio(&[0; 8], k).await.unwrap();
        }
        assert!(begun.elapsed() > 2 * SERVER_TIMEOUT, "{:?}", begun.elapsed());
    }
}

#[cfg(all(test, feature = "tls"))]
mod rtmps_tests {
    use super::*;
    use crate::engine::rtmp::server::{PublishMessage, RtmpMediaMessage, handle_rtmp_client};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_util::io::InspectReader;
    use tokio_util::sync::CancellationToken;

    /// Every byte the server read off its socket.
    type Wire = Arc<Mutex<Vec<u8>>>;

    /// A server on a free port that hands its one connection, recorded, to `serve`.
    async fn server<F, S>(serve: S) -> (u16, Wire)
    where
        S: FnOnce(InspectReader<TcpStream, Box<dyn FnMut(&[u8]) + Send>>, std::net::SocketAddr) -> F + Send + 'static,
        F: Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let wire = Wire::default();
        let seen = wire.clone();
        tokio::spawn(async move {
            let (tcp, addr) = listener.accept().await.unwrap();
            let record = Box::new(move |read: &[u8]| seen.lock().unwrap().extend_from_slice(read));
            serve(InspectReader::new(tcp, record), addr).await
        });
        (port, wire)
    }

    /// An RTMPS server for `localhost`: its port, its certificate, what
    /// crossed the wire, and the media published to `live` with `sesame`.
    async fn rtmps_server() -> (u16, CertificateDer<'static>, Wire, mpsc::Receiver<PublishMessage>) {
        let own = crate::util::tls::self_signed_cert(vec!["localhost".into()]).unwrap();
        let cert = own.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(own.signing_key.serialize_der().into());
        let config = crate::util::tls::server_config_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let (media_tx, media_rx) = mpsc::channel(16);
        let (port, wire) = server(move |tcp, addr| async move {
            // A client that refuses the certificate hangs up here.
            let Ok(tls) = tokio_rustls::TlsAcceptor::from(Arc::new(config)).accept(tcp).await else { return };
            assert_eq!(tls.get_ref().1.server_name(), Some("localhost"));
            let publishing = Arc::new(AtomicBool::new(false));
            let _ = handle_rtmp_client(tls, addr, "live", Some("sesame"), media_tx, publishing, CancellationToken::new()).await;
        })
        .await;
        (port, cert, wire, media_rx)
    }

    fn only(cert: CertificateDer<'static>) -> impl FnOnce() -> RootCertStore {
        move || {
            let mut roots = RootCertStore::empty();
            roots.add(cert).unwrap();
            roots
        }
    }

    fn holds(wire: &Wire, text: &[u8]) -> bool {
        wire.lock().unwrap().windows(text.len()).any(|w| w == text)
    }

    fn kind(e: &anyhow::Error) -> Option<RtmpFailureKind> {
        e.chain().find_map(|c| c.downcast_ref::<RtmpConnectError>()).map(|e| e.kind)
    }

    /// Why `url` was refused.
    async fn refusal(url: &str) -> anyhow::Error {
        RtmpClient::connect(url, "sesame").await.err().unwrap()
    }

    #[tokio::test]
    async fn an_rtmps_publish_is_encrypted_end_to_end() {
        let (port, cert, wire, mut media) = rtmps_server().await;
        let url = format!("rtmps://localhost:{port}/live");
        let mut client = RtmpClient::connect_trusting(&url, "sesame", only(cert)).await.unwrap();
        // A key frame of 100 KB: several TLS records, and more than one write.
        let tag: Vec<u8> = [0x17, 1, 0, 0, 0].into_iter().chain((0..100_000).map(|i| i as u8)).collect();
        client.send_video(&tag, 40).await.unwrap();
        client.flush().await.unwrap();
        match media.recv().await.unwrap().1 {
            RtmpMediaMessage::Video { data, timestamp_ms } => assert!(data == tag && timestamp_ms == 40),
            _ => panic!("the first message is the video tag"),
        }
        client.close().await;

        assert_eq!(wire.lock().unwrap()[..2], [0x16, 3], "the first bytes are a TLS handshake");
        assert!(wire.lock().unwrap().len() > tag.len());
        for clear in [&b"sesame"[..], b"live", b"rtmps://", b"publish", &tag[5..37]] {
            assert!(!holds(&wire, clear), "{:?} crossed the wire in clear", String::from_utf8_lossy(clear));
        }
    }

    #[tokio::test]
    async fn a_flush_sends_what_the_stream_holds_back() {
        // Held back every time, as TLS does where the socket is full.
        let (near, mut far) = tokio::io::duplex(4096);
        let stream = Box::new(tokio::io::BufWriter::new(near));
        let mut client = RtmpClient { writer: ChunkWriter::new(), reader: ChunkReader::new(), stream, stream_id: 1 };
        client.send_audio(&[0xAF; 8], 20).await.unwrap();
        client.flush().await.unwrap();
        let sent = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, far.read(&mut [0; 64])).await;
        assert_eq!(sent.expect("the tag was not sent").unwrap(), 20, "a 12-byte chunk header and the tag");
    }

    #[tokio::test]
    async fn a_server_that_cannot_prove_its_name_is_sent_nothing() {
        // From no public authority, as `connect` judges it.
        let (port, _, wire, _media) = rtmps_server().await;
        let untrusted = RtmpClient::connect(&format!("rtmps://localhost:{port}/live"), "sesame").await.err().unwrap();
        // Trusted, but for another host.
        let (port, cert, other_wire, _media) = rtmps_server().await;
        let url = format!("rtmps://127.0.0.1:{port}/live");
        let misnamed = RtmpClient::connect_trusting(&url, "sesame", only(cert)).await.err().unwrap();
        for (e, wire) in [(untrusted, wire), (misnamed, other_wire)] {
            assert_eq!(kind(&e), Some(RtmpFailureKind::CertificateRefused), "{e:#}");
            assert!(!holds(&wire, b"sesame"));
        }
    }

    #[tokio::test]
    async fn a_server_that_answers_without_tls_gets_no_plain_session() {
        let (port, wire) = server(|mut tcp, _| async move {
            // S0 and the start of S1, as a plain RTMP server answers.
            let _ = tcp.read(&mut [0; 4096]).await;
            let _ = tcp.write_all(&[3; 64]).await;
            let _ = tcp.read_to_end(&mut Vec::new()).await;
        })
        .await;
        let e = refusal(&format!("rtmps://localhost:{port}/live")).await;
        assert_eq!(kind(&e), Some(RtmpFailureKind::TlsFailed), "{e:#}");
        assert_eq!(wire.lock().unwrap()[0], 0x16);
        assert!(!holds(&wire, b"sesame"));
    }

    /// On tokio's clock, which jumps to the deadline once both sides wait.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_waits_for_the_rest_of_a_plain_handshake_is_given_up_on() {
        let (port, _) = server(|mut tcp, _| async move {
            let _ = tcp.read_to_end(&mut Vec::new()).await;
        })
        .await;
        let begun = tokio::time::Instant::now();
        let e = refusal(&format!("rtmps://127.0.0.1:{port}/live")).await;
        assert_eq!(kind(&e), Some(RtmpFailureKind::TlsFailed), "{e:#}");
        assert!(format!("{e:#}").contains("no answer in 10 s"), "{e:#}");
        assert!(begun.elapsed() < 2 * TLS_HANDSHAKE_TIMEOUT);
    }
}
