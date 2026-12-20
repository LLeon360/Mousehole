//! Authenticated TLS connections between two computers.
//!
//! The port number is the same as for mouse and keyboard events, which use UDP. The caller passes
//! `rustls` configs that only accept a peer whose certificate fingerprint the user has authorized,
//! so a [`Connection`] always belongs to an authorized peer.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, CommonState, ServerConfig};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// ALPN protocol name that says this build understands `DataMsg::Ping` and `DataMsg::Pong`.
///
/// Only a peer that negotiated this name is pinged. One that does not know the messages would
/// never answer, and the connection would be closed as dead.
pub const DATA_PLANE_ALPN: &[u8] = b"mh-dp/1";

/// Without a limit, a peer that accepts the TCP connection and then goes silent would leave the
/// handshake pending forever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// An established connection, split so that reading and writing can run in separate tasks.
pub struct Connection {
    /// SHA-256 fingerprint of the peer's certificate, as colon-separated hex
    pub fingerprint: String,
    /// the dialed address, or the source address of an accepted connection
    pub peer: SocketAddr,
    /// whether the peer understands the heartbeat, see [`DATA_PLANE_ALPN`]
    pub heartbeat: bool,
    /// when the handshake began; the peer's authorization was checked after this point
    pub started: Instant,
    pub read: Box<dyn AsyncRead + Unpin>,
    pub write: Box<dyn AsyncWrite + Unpin>,
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("peer did not present a certificate")]
    NoPeerCertificate,
    #[error("TLS handshake timed out")]
    HandshakeTimeout,
}

/// Listen on `port` on all IPv4 interfaces.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await
}

/// Wait for one incoming connection and complete its handshake.
pub async fn accept(
    listener: &TcpListener,
    config: Arc<ServerConfig>,
) -> Result<Connection, ChannelError> {
    let (tcp, peer) = listener.accept().await?;
    handshake_incoming(tcp, peer, config).await
}

/// Complete the TLS handshake on an accepted TCP connection. Fails if the peer is not authorized.
pub(crate) async fn handshake_incoming(
    tcp: TcpStream,
    peer: SocketAddr,
    config: Arc<ServerConfig>,
) -> Result<Connection, ChannelError> {
    let started = Instant::now();
    let _ = tcp.set_nodelay(true);
    let stream = with_timeout(TlsAcceptor::from(config).accept(tcp)).await?;
    let (fingerprint, heartbeat) = identify_peer(stream.get_ref().1)?;
    Ok(Connection::new(
        stream,
        peer,
        started,
        fingerprint,
        heartbeat,
    ))
}

/// Connect to `addr`. Fails if the peer is unreachable or not authorized.
pub async fn dial(addr: SocketAddr, config: Arc<ClientConfig>) -> Result<Connection, ChannelError> {
    let started = Instant::now();
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    // rustls requires a name, but peers are identified by fingerprint and the name is not checked
    let server_name = ServerName::try_from("mousehole").expect("valid dns name");
    let stream = with_timeout(TlsConnector::from(config).connect(server_name, tcp)).await?;
    let (fingerprint, heartbeat) = identify_peer(stream.get_ref().1)?;
    Ok(Connection::new(
        stream,
        addr,
        started,
        fingerprint,
        heartbeat,
    ))
}

impl Connection {
    fn new(
        stream: impl AsyncRead + AsyncWrite + Unpin + 'static,
        peer: SocketAddr,
        started: Instant,
        fingerprint: String,
        heartbeat: bool,
    ) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            fingerprint,
            peer,
            heartbeat,
            started,
            read: Box::new(read),
            write: Box::new(write),
        }
    }
}

async fn with_timeout<T>(
    handshake: impl Future<Output = std::io::Result<T>>,
) -> Result<T, ChannelError> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(ChannelError::HandshakeTimeout),
    }
}

/// The peer's certificate fingerprint, and whether it understands the heartbeat.
fn identify_peer(tls: &CommonState) -> Result<(String, bool), ChannelError> {
    let certificate = tls
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or(ChannelError::NoPeerCertificate)?;
    let fingerprint = Sha256::digest(certificate.as_ref())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    Ok((fingerprint, tls.alpn_protocol() == Some(DATA_PLANE_ALPN)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TlsIdentity;

    #[tokio::test(start_paused = true)]
    async fn dial_gives_up_on_a_silent_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let identity = TlsIdentity::generate();

        let result = dial(addr, identity.client_config).await;

        assert!(matches!(result, Err(ChannelError::HandshakeTimeout)));
    }
}
