//! The QUIC connection is encrypted to this process. This process is where
//! that encryption ends: it forwards the encoded audio and does not mix it.
//! Participants are not end-to-end encrypted to each other.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::identity::{self, Door, Identity};
use crate::session;
use crate::ServerError;

#[derive(Clone)]
pub struct HealthHandle {
    world: Arc<std::sync::Mutex<session::World>>,
}

impl HealthHandle {
    /// Returns `(rooms, users)`.
    pub fn routes_stats(&self) -> (usize, usize) {
        let (rooms, users, _) = session::stats(&self.world);
        (rooms, users)
    }

    pub fn health_json(&self, workers: usize, start: std::time::Instant) -> String {
        let (rooms, users) = self.routes_stats();
        format_health_json(workers, users, rooms, start.elapsed().as_secs())
    }
}

pub fn format_health_json(workers: usize, users: usize, rooms: usize, uptime_s: u64) -> String {
    format!(
        "{{\"ok\":true,\"release\":\"{}\",\"protocol_version\":{},\"workers\":{},\"rss_kb\":{},\"users\":{},\"rooms\":{},\"uptime_s\":{}}}",
        crate::RELEASE,
        ryme_proto::PROTOCOL_VERSION,
        workers,
        crate::rss_kb(),
        users,
        rooms,
        uptime_s,
    )
}

pub struct Server {
    endpoint: quinn::Endpoint,
    tcp: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    world: Arc<std::sync::Mutex<session::World>>,
    fingerprint: [u8; 32],
    pass: [u8; 32],
    host_key: [u8; 32],
    host_addr: Option<SocketAddr>,
}

impl Server {
    pub fn bind(addr: SocketAddr) -> Result<Self, ServerError> {
        Self::bind_identity(addr, Identity::generate()?, Door::generate()?, None, None)
    }

    pub fn bind_identity(
        addr: SocketAddr,
        identity: Identity,
        door: Door,
        host_addr: Option<SocketAddr>,
        data: Option<PathBuf>,
    ) -> Result<Self, ServerError> {
        let (endpoint, tcp) = listen_both(addr, &identity)?;
        let tls = Arc::new(tls_config(&identity)?);
        Ok(Self {
            endpoint,
            tcp,
            tls,
            world: session::world(door.pass, data),
            fingerprint: identity.fingerprint,
            pass: door.pass,
            host_key: door.host,
            host_addr,
        })
    }

    pub fn port(&self) -> u16 {
        self.endpoint
            .local_addr()
            .map(|addr| addr.port())
            .unwrap_or(0)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub fn pass(&self) -> [u8; 32] {
        self.pass
    }

    /// Returns `(rooms, users)`.
    pub fn routes_stats(&self) -> (usize, usize) {
        let (rooms, users, _) = session::stats(&self.world);
        (rooms, users)
    }

    pub fn health_json(&self, workers: usize, start: std::time::Instant) -> String {
        let (rooms, users) = self.routes_stats();
        format_health_json(workers, users, rooms, start.elapsed().as_secs())
    }

    pub fn health_handle(&self) -> HealthHandle {
        HealthHandle {
            world: Arc::clone(&self.world),
        }
    }

    pub fn invite(&self, host: &str) -> String {
        self.invite_on(host, self.port())
    }

    pub fn invite_on(&self, host: &str, port: u16) -> String {
        identity::invite_url(host, port, &self.fingerprint, &self.pass)
    }

    /// Remember the address printed on the invite, so a later rotation can
    /// answer with a link that matches it.
    pub fn remember_public(&self, host: &str, port: u16) {
        session::note_published(&self.world, self.fingerprint, host.to_string(), port);
    }

    pub async fn serve(&self) {
        if let Some(addr) = self.host_addr {
            let world = Arc::clone(&self.world);
            let key = self.host_key;
            tokio::spawn(async move {
                session::listen_host(addr, key, world).await;
            });
        }
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&self.tls));
        loop {
            tokio::select! {
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    let peer = incoming.remote_address();
                    // An address that has not answered yet may be forged. Ask it
                    // to prove itself before it takes one of the places.
                    if !incoming.remote_address_validated() {
                        let _ = incoming.retry();
                        continue;
                    }
                    // The seat is taken only after the handshake. A stalled
                    // handshake must not fill the server.
                    if !session::claim_handshake(peer.ip()) {
                        tracing::info!(%peer, "connection refused, too many handshakes");
                        continue;
                    }
                    let handshake = session::HandshakeSeat::hold(peer.ip());
                    let world = Arc::clone(&self.world);
                    tokio::spawn(async move {
                        let result =
                            tokio::time::timeout(std::time::Duration::from_secs(5), incoming).await;
                        drop(handshake);
                        let Ok(Ok(conn)) = result else {
                            tracing::info!(%peer, "handshake rejected");
                            return;
                        };
                        if !session::claim_connection(peer.ip()) {
                            tracing::info!(%peer, "connection refused, server is full");
                            return;
                        }
                        let _seat = session::ConnectionSeat::hold(peer.ip());
                        session::run(conn, world).await;
                    });
                }
                accepted = self.tcp.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        tokio::time::sleep(session::ACCEPT_AGAIN).await;
                        continue;
                    };
                    // The seat is taken only after the handshake. Idle sockets
                    // must not fill the server, and too many of them are refused.
                    if !session::claim_handshake(peer.ip()) {
                        tracing::info!(%peer, "connection refused, too many handshakes");
                        continue;
                    }
                    let seat = session::HandshakeSeat::hold(peer.ip());
                    let world = Arc::clone(&self.world);
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let handshake = async {
                            stream.set_nodelay(true).map_err(|_| ())?;
                            crate::transport::set_dscp_ef_tcp(&stream);
                            crate::transport::limit_unsent(&stream);
                            match tokio::time::timeout(Duration::from_secs(5), acceptor.accept(stream)).await {
                                Ok(Ok(tls)) => Ok(tls),
                                _ => Err(()),
                            }
                        };
                        let finished = handshake.await;
                        drop(seat);
                        match finished {
                            Ok(tls) => {
                                if !session::claim_connection(peer.ip()) {
                                    tracing::info!(%peer, "connection refused, server is full");
                                    return;
                                }
                                let _seat = session::ConnectionSeat::hold(peer.ip());
                                session::run_tcp(peer, tls, world).await;
                            }
                            Err(()) => tracing::info!(%peer, "tcp handshake rejected"),
                        }
                    });
                }
            }
        }
    }

    /// Hang up. A client that is told starts to call again at once. One that is
    /// not waits until its idle time is over. TCP is closed with the process.
    pub async fn close(&self) {
        self.endpoint.close(quinn::VarInt::from_u32(0), b"stopping");
        let _ = tokio::time::timeout(Duration::from_millis(500), self.endpoint.wait_idle()).await;
    }

    /// Add a room the host is willing to run. Lobby already exists.
    pub fn allow(&self, name: &str) {
        session::allow(&self.world, name);
    }

    /// Use this room list instead of the default Lobby.
    pub fn replace_rooms(&self, rooms: Vec<String>) {
        session::replace_rooms(&self.world, rooms);
    }
}

/// UDP and TCP on the same number. With port 0 the system picks one that is free
/// for UDP. TCP may be using it, and then another one is picked.
fn listen_both(
    addr: SocketAddr,
    identity: &Identity,
) -> Result<(quinn::Endpoint, tokio::net::TcpListener), ServerError> {
    let mut tries = 0;
    loop {
        let endpoint = listen(addr, identity)?;
        let port = endpoint
            .local_addr()
            .map_err(|err| ServerError::Message(err.to_string()))?
            .port();
        match listen_tcp(SocketAddr::new(addr.ip(), port)) {
            Ok(tcp) => return Ok((endpoint, tcp)),
            Err(_) if addr.port() == 0 && tries < 20 => tries += 1,
            Err(err) => return Err(err),
        }
    }
}

fn listen(addr: SocketAddr, identity: &Identity) -> Result<quinn::Endpoint, ServerError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    let crypto = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|err| ServerError::Message(err.to_string()))?;
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(crypto)
        .map_err(|err| ServerError::Message(err.to_string()))?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(quic));
    server.transport_config(Arc::new(crate::transport::quic()));
    let socket =
        std::net::UdpSocket::bind(addr).map_err(|err| ServerError::Message(err.to_string()))?;
    crate::transport::set_dscp_ef_udp(&socket);
    quinn::Endpoint::new(
        endpoint_config(identity),
        Some(server),
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(|err| ServerError::Message(err.to_string()))
}

/// A server that restarted does not know the calls from before. It answers them
/// with a reset the client believes, but only when these keys are the same as
/// before the restart. They come from the private key, so nobody else has them.
fn endpoint_config(identity: &Identity) -> quinn::EndpointConfig {
    use ring::hmac;
    let secret = hmac::Key::new(hmac::HMAC_SHA256, &identity.key_der);
    let reset = hmac::sign(&secret, b"ryme quic reset");
    let ids = hmac::sign(&secret, b"ryme quic connection ids");
    let ids = ids.as_ref().iter().take(8);
    let ids = ids.fold(0u64, |key, byte| key << 8 | u64::from(*byte));
    let reset = hmac::Key::new(hmac::HMAC_SHA256, reset.as_ref());
    let mut config = quinn::EndpointConfig::new(Arc::new(reset));
    config.cid_generator(move || Box::new(quinn_proto::HashedConnectionIdGenerator::from_key(ids)));
    config
}

fn listen_tcp(addr: SocketAddr) -> Result<tokio::net::TcpListener, ServerError> {
    let listener =
        std::net::TcpListener::bind(addr).map_err(|err| ServerError::Message(err.to_string()))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| ServerError::Message(err.to_string()))?;
    tokio::net::TcpListener::from_std(listener).map_err(|err| ServerError::Message(err.to_string()))
}

/// Same certificate as the QUIC listener. TLS 1.3 only, matching the client pin.
fn tls_config(identity: &Identity) -> Result<rustls::ServerConfig, ServerError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    rustls::ServerConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| ServerError::Message(err.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|err| ServerError::Message(err.to_string()))
}
