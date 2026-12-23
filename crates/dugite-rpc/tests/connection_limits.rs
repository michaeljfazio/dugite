//! What a client that does nothing can hold, and that others are served again.

mod common;

use common::{TestServer, HANG_GUARD};
use dugite_rpc::proto::v1beta::sync::sync_service_client::SyncServiceClient;
use dugite_rpc::proto::v1beta::sync::ReadTipRequest;
use dugite_rpc::{ConnectionTimeouts, RpcConfig, RpcTlsConfig};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use tokio_rustls::rustls::{crypto::ring, ClientConfig, RootCertStore};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};

/// What an HTTP/2 client begins with: the preface, and SETTINGS without a setting.
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const SETTINGS: &[u8] = &[0, 0, 0, 4, 0, 0, 0, 0, 0];

fn config(max_connections: u32, max_connections_per_address: u32) -> RpcConfig {
    RpcConfig {
        max_connections,
        max_connections_per_address,
        ..Default::default()
    }
}

/// The mock answers `Unimplemented`: the request has reached the service.
async fn served(channel: Channel) -> bool {
    let mut client = SyncServiceClient::new(channel);
    let request = client.read_tip(ReadTipRequest::default());
    match tokio::time::timeout(HANG_GUARD, request).await {
        Ok(Err(status)) => status.code() == tonic::Code::Unimplemented,
        _ => false,
    }
}

/// Connect anew until the server has a free place.
async fn assert_served_soon(server: &TestServer) {
    let start = Instant::now();
    loop {
        let endpoint = Endpoint::from_shared(format!("http://{}", server.addr)).unwrap();
        if let Ok(channel) = endpoint.connect().await {
            if served(channel).await {
                return;
            }
        }
        assert!(start.elapsed() < HANG_GUARD, "no place came free");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Read until the server closes the connection.
async fn closed(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut received = Vec::new();
    // A reset is an end as well.
    let _ = tokio::time::timeout(HANG_GUARD, stream.read_to_end(&mut received))
        .await
        .expect("the server did not close the connection");
    received
}

/// Whether the server closes the connection in this time without sending anything.
async fn ends_within(stream: &TcpStream, time: Duration) -> bool {
    let end = tokio::time::timeout(time, stream.peek(&mut [0])).await;
    matches!(end, Ok(Ok(0) | Err(_)))
}

/// Connections that hold their place: the server has sent its SETTINGS to each.
async fn hold(server: &TestServer, count: usize) -> Vec<TcpStream> {
    let mut held = Vec::new();
    for _ in 0..count {
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        stream
            .write_all(&[PREFACE, SETTINGS].concat())
            .await
            .unwrap();
        let read = tokio::time::timeout(HANG_GUARD, next_frame(&mut stream)).await;
        read.expect("no SETTINGS")
            .expect("the connection was closed");
        held.push(stream);
    }
    held
}

#[tokio::test]
async fn at_either_limit_a_client_is_refused_until_a_place_is_free() {
    for config in [config(3, 10), config(10, 3)] {
        let server = TestServer::start_with(config).await;
        let mut held = hold(&server, 3).await;
        let mut refused = TcpStream::connect(server.addr).await.unwrap();
        assert!(closed(&mut refused).await.is_empty());
        // Those that have a place keep it.
        for stream in &held {
            let ended = ends_within(stream, Duration::from_millis(1)).await;
            assert!(!ended, "closed for a new one");
        }
        held.pop();
        assert_served_soon(&server).await;
        drop(held);
        server.stop().await;
    }
}

/// `config` with TLS, and the directory with the certificate.
fn with_tls(config: RpcConfig) -> (RpcConfig, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let (cert_path, key_path) = common::certificate::write_to(dir.path());
    let tls = Some(RpcTlsConfig {
        cert_path,
        key_path,
    });
    (RpcConfig { tls, ..config }, dir)
}

async fn tls_client(server: &TestServer, dir: &Path) -> impl AsyncRead + AsyncWrite + Unpin {
    let mut roots = RootCertStore::empty();
    let ca = CertificateDer::from_pem_file(dir.join("cert.pem")).unwrap();
    roots.add(ca).unwrap();
    let mut client = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols.push(b"h2".to_vec());
    let socket = TcpStream::connect(server.addr).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
    connector
        .connect(name, socket)
        .await
        .expect("TLS handshake")
}

const HANDSHAKE: Duration = Duration::from_secs(2);

fn short_handshake() -> RpcConfig {
    RpcConfig {
        timeouts: ConnectionTimeouts {
            handshake: HANDSHAKE,
            ..Default::default()
        },
        ..config(1, 1)
    }
}

/// The client has sent all of `sent` and then does nothing: it is closed at the
/// deadline and not before.
async fn assert_closed_at_the_deadline(
    server: &TestServer,
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    connected: Instant,
    sent: &[u8],
) {
    stream.write_all(sent).await.unwrap();
    stream.flush().await.unwrap();
    closed(&mut stream).await;
    let after = connected.elapsed();
    let what = String::from_utf8_lossy(sent);
    assert!(after >= HANDSHAKE, "{what:?}: closed after {after:?}");
    // Its place is free again while the client still has the connection open.
    let start = Instant::now();
    loop {
        let next = TcpStream::connect(server.addr).await.unwrap();
        if !ends_within(&next, Duration::from_millis(300)).await {
            break;
        }
        assert!(start.elapsed() < HANG_GUARD, "{what:?}: still counted");
    }
}

#[tokio::test]
async fn a_client_that_does_not_complete_the_preface_is_closed_at_the_deadline() {
    for sent in [&b""[..], &PREFACE[..PREFACE.len() - 1]] {
        let server = TestServer::start_with(short_handshake()).await;
        let connected = Instant::now();
        let stream = TcpStream::connect(server.addr).await.unwrap();
        assert_closed_at_the_deadline(&server, stream, connected, sent).await;
        server.stop().await;
    }
}

#[tokio::test]
async fn with_tls_the_deadline_holds_for_the_handshake_and_the_preface() {
    let (config, dir) = with_tls(short_handshake());
    let server = TestServer::start_with(config.clone()).await;
    let connected = Instant::now();
    let stream = TcpStream::connect(server.addr).await.unwrap();
    assert_closed_at_the_deadline(&server, stream, connected, b"").await;
    server.stop().await;

    let server = TestServer::start_with(config).await;
    let connected = Instant::now();
    let stream = tls_client(&server, dir.path()).await;
    let sent = &PREFACE[..PREFACE.len() - 1];
    assert_closed_at_the_deadline(&server, stream, connected, sent).await;
    server.stop().await;
}

#[tokio::test]
async fn a_tls_client_is_served_and_one_without_tls_only_loses_its_connection() {
    let (config, dir) = with_tls(config(4, 4));
    let server = TestServer::start_with(config).await;
    let mut plain = TcpStream::connect(server.addr).await.unwrap();
    plain.write_all(PREFACE).await.unwrap();
    closed(&mut plain).await;

    let ca = Certificate::from_pem(std::fs::read(dir.path().join("cert.pem")).unwrap());
    let tls = ClientTlsConfig::new()
        .ca_certificate(ca)
        .domain_name("localhost");
    let channel = Endpoint::from_shared(format!("https://{}", server.addr))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect()
        .await
        .expect("connect with TLS");
    assert!(served(channel).await);
    server.stop().await;
}

#[tokio::test]
async fn a_malformed_certificate_or_key_is_an_error_of_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.pem");
    std::fs::write(&bad, "-----BEGIN nothing").unwrap();
    let (cert, key) = common::certificate::write_to(dir.path());
    for (cert_path, key_path) in [(bad.clone(), key), (cert, bad)] {
        let config = RpcConfig {
            port: 0,
            tls: Some(RpcTlsConfig {
                cert_path,
                key_path,
            }),
            ..Default::default()
        };
        let error = TestServer::try_start(config).await.err().expect("started");
        assert!(error.to_string().starts_with("RPC TLS "), "{error}");
    }
}

/// The type of the next HTTP/2 frame, and what it carries.
async fn next_frame(stream: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 9];
    stream.read_exact(&mut header).await?;
    let length = u32::from_be_bytes([0, header[0], header[1], header[2]]);
    let mut payload = vec![0; length as usize];
    stream.read_exact(&mut payload).await?;
    Ok((header[3], payload))
}

const PING: u8 = 6;

#[tokio::test]
async fn an_idle_client_keeps_its_place_only_while_it_answers_pings() {
    let ping_every = |keep_alive_interval, keep_alive_timeout| RpcConfig {
        timeouts: ConnectionTimeouts {
            handshake: Duration::from_secs(1),
            keep_alive_interval,
            keep_alive_timeout,
        },
        ..config(1, 1)
    };

    // It answers, past the deadline for the handshake.
    let every = Duration::from_millis(200);
    let server = TestServer::start_with(ping_every(every, HANG_GUARD)).await;
    let start = Instant::now();
    let mut stream = hold(&server, 1).await.remove(0);
    let mut pings = 0;
    while pings < 3 || start.elapsed() < Duration::from_millis(1500) {
        let frame = tokio::time::timeout(HANG_GUARD, next_frame(&mut stream)).await;
        let (kind, payload) = frame.expect("no PING").expect("closed although it answers");
        if kind == PING {
            pings += 1;
            stream
                .write_all(&[0, 0, 8, PING, 1, 0, 0, 0, 0])
                .await
                .unwrap();
            stream.write_all(&payload).await.unwrap();
        }
    }
    drop(stream);
    server.stop().await;

    // It does not answer, and still has the connection open.
    let server = TestServer::start_with(ping_every(every, every)).await;
    let mut silent = hold(&server, 1).await.remove(0);
    closed(&mut silent).await;
    assert_served_soon(&server).await;
    server.stop().await;
}
