//! The connections of the gRPC server: accepted here and handed to tonic.
//!
//! tonic has no limit on their number and no deadline before the first request, and
//! its accept loop ends for good after an error such as no free file descriptor
//! (tonic 0.14.9 `transport/server/io_stream.rs`, `handle_tcp_accept_error`).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use dugite_network::accept::{limit_key, AcceptFailures, LogLimit};
use futures::Stream;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{crypto::ring, ServerConfig};
use tokio_rustls::{server::TlsStream, Accept, TlsAcceptor};
use tonic::transport::server::{Connected, TcpConnectInfo};
use tracing::{debug, warn};

use crate::config::{ConnectionTimeouts, RpcTlsConfig};

/// The length of the preface an HTTP/2 client begins with (RFC 9113, 3.4).
const PREFACE: usize = 24;

/// The open connections, counted by the [`limit_key`] of their address.
pub(crate) struct Places {
    max: u32,
    max_per_address: u32,
    taken: Mutex<HashMap<IpAddr, u32>>,
}

impl Places {
    pub(crate) fn new(max: u32, max_per_address: u32) -> Arc<Self> {
        Arc::new(Self {
            max,
            max_per_address,
            taken: Mutex::default(),
        })
    }

    /// A place for a connection from `address`, or `None` if all are taken or all
    /// this address may have.
    fn take(self: &Arc<Self>, address: IpAddr) -> Option<Place> {
        let address = limit_key(address);
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let all: u32 = taken.values().sum();
        let own = taken.get(&address).copied().unwrap_or(0);
        if all >= self.max || own >= self.max_per_address {
            return None;
        }
        taken.insert(address, own + 1);
        Some(Place {
            places: self.clone(),
            address,
        })
    }
}

/// A connection's place, given back on drop.
struct Place {
    places: Arc<Places>,
    /// The key it is counted by.
    address: IpAddr,
}

impl Drop for Place {
    fn drop(&mut self) {
        let taken = &self.places.taken;
        let mut taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = taken.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                taken.remove(&self.address);
            }
        }
    }
}

/// Read the certificate and the key.
pub(crate) fn tls_acceptor(config: &RpcTlsConfig) -> io::Result<TlsAcceptor> {
    let read = |what: &str, path: &std::path::Path| {
        std::fs::read(path).map_err(|e| {
            io::Error::other(format!(
                "RPC TLS {what} read failed ({}): {e}",
                path.display()
            ))
        })
    };
    let cert = read("cert", &config.cert_path)?;
    let key = read("key", &config.key_path)?;
    let malformed = |what: &str, path: &std::path::Path, e: &dyn std::fmt::Display| {
        io::Error::other(format!(
            "RPC TLS {what} is malformed ({}): {e}",
            path.display()
        ))
    };
    let chain = CertificateDer::pem_slice_iter(&cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| malformed("cert", &config.cert_path, &e))?;
    let key =
        PrivateKeyDer::from_pem_slice(&key).map_err(|e| malformed("key", &config.key_path, &e))?;
    // The backend is named because the node links two of them. rustls then has no
    // default and panics when it is asked for one.
    let mut tls = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key))
        .map_err(|e| io::Error::other(format!("RPC TLS cert and key cannot be used: {e}")))?;
    tls.alpn_protocols.push(b"h2".to_vec());
    Ok(TlsAcceptor::from(Arc::new(tls)))
}

/// The accepted connections, without an end and without an `Err`.
pub(crate) fn incoming(
    listener: TcpListener,
    places: Arc<Places>,
    tls: Option<TlsAcceptor>,
    timeouts: ConnectionTimeouts,
) -> impl Stream<Item = io::Result<Connection>> {
    let state = (AcceptFailures::new("gRPC"), LogLimit::default());
    let shared = Arc::new((listener, places, tls));
    futures::stream::unfold(state, move |(mut failures, mut at_limit)| {
        let shared = shared.clone();
        async move {
            let (listener, places, tls) = &*shared;
            loop {
                let (socket, peer) = match failures.pause_before(listener.accept()).await {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        failures.note(&e);
                        continue;
                    }
                };
                let Some(place) = places.take(peer.ip()) else {
                    if let Some(left_out) = at_limit.due() {
                        warn!(
                            %peer,
                            left_out,
                            max = places.max,
                            max_per_address = places.max_per_address,
                            "Too many gRPC connections: refused one"
                        );
                    }
                    continue;
                };
                // HTTP/1.1 has no ping. A client that is gone is noticed by this.
                let probe = socket2::TcpKeepalive::new().with_time(timeouts.keep_alive_interval);
                if let Err(e) = socket2::SockRef::from(&socket).set_tcp_keepalive(&probe) {
                    debug!(%peer, "No TCP keep-alive for a gRPC connection: {e}");
                }
                let connection = Connection::new(socket, tls.as_ref(), timeouts.handshake, place);
                return Some((Ok(connection), (failures, at_limit)));
            }
        }
    })
}

enum Transport {
    Handshake(Box<Accept<TcpStream>>),
    Tls(Box<TlsStream<TcpStream>>),
    Plain(TcpStream),
    /// The TLS handshake failed.
    Failed,
}

/// What a client has to do before the deadline.
struct Start {
    deadline: Pin<Box<Sleep>>,
    /// Of the first [`PREFACE`] bytes, those still to come.
    missing: usize,
}

/// One connection. The task that serves it also drives its TLS handshake.
pub(crate) struct Connection {
    // Dropped before the place, so that no more sockets are open than places taken.
    transport: Transport,
    start: Option<Start>,
    info: TcpConnectInfo,
    _place: Place,
}

impl Connection {
    fn new(
        socket: TcpStream,
        tls: Option<&TlsAcceptor>,
        handshake: Duration,
        place: Place,
    ) -> Self {
        Self {
            info: socket.connect_info(),
            transport: match tls {
                Some(tls) => Transport::Handshake(Box::new(tls.accept(socket))),
                None => Transport::Plain(socket),
            },
            start: Some(Start {
                deadline: Box::pin(tokio::time::sleep(handshake)),
                missing: PREFACE,
            }),
            _place: place,
        }
    }

    /// The stream to read from and write to, once there is one. An error if the
    /// client is past its deadline.
    fn poll_stream(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Pin<&mut dyn Duplex>>> {
        if let Some(start) = &mut self.start {
            if start.deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client did not complete the handshake in time",
                )));
            }
        }
        if let Transport::Handshake(accept) = &mut self.transport {
            let result = ready!(Pin::new(accept).poll(cx));
            // The handshake must not be polled again.
            self.transport = Transport::Failed;
            self.transport = Transport::Tls(Box::new(result?));
        }
        let stream: Pin<&mut dyn Duplex> = match &mut self.transport {
            Transport::Tls(stream) => Pin::new(stream),
            Transport::Plain(stream) => Pin::new(stream),
            Transport::Handshake(_) | Transport::Failed => {
                return Poll::Ready(Err(io::ErrorKind::NotConnected.into()))
            }
        };
        Poll::Ready(Ok(stream))
    }
}

trait Duplex: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Duplex for T {}

impl Connected for Connection {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> TcpConnectInfo {
        self.info.clone()
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(ready!(self.poll_stream(cx))?.poll_read(cx, buf))?;
        if let Some(start) = &mut self.start {
            start.missing = start.missing.saturating_sub(buf.filled().len() - before);
            if start.missing == 0 {
                self.start = None;
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_stream(cx))?.poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_stream(cx))?.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        // Both kinds of stream take several buffers.
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_stream(cx))?.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_stream(cx))?.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_limited_in_total_and_per_address_and_come_back() {
        let places = Places::new(3, 2);
        let take = |address: &str| places.take(address.parse().unwrap());
        let first = take("192.0.2.1").unwrap();
        // The same address, as a dual-stack listener reports it.
        let _second = take("::ffff:192.0.2.1").unwrap();
        assert!(take("192.0.2.1").is_none(), "a third from one address");
        let _other = take("192.0.2.2").unwrap();
        assert!(take("192.0.2.3").is_none(), "a fourth in total");
        drop(first);
        let again = take("192.0.2.1");
        assert!(again.is_some());
        assert!(take("192.0.2.3").is_none());
        drop(again);
        assert!(take("192.0.2.3").is_some());
        drop((_second, _other));
        assert!(places.taken.lock().unwrap().is_empty());
    }

    #[test]
    fn the_addresses_of_one_ipv6_64_share_their_places() {
        let places = Places::new(9, 2);
        let take = |address: &str| places.take(address.parse().unwrap());
        let first = take("2001:db8::1").unwrap();
        let _second = take("2001:db8::2:0:0:1").unwrap();
        assert!(take("2001:db8::3").is_none(), "a third from one /64");
        let _other = take("2001:db8:0:1::1").expect("another /64");
        drop(first);
        assert!(take("2001:db8::3").is_some());
    }
}
