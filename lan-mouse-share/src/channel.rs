//! Reliable, authenticated transport for the data plane.
//!
//! The latency-sensitive input plane uses UDP + DTLS ([`crate`] is unaware of
//! it). Clipboard contents (and, later, files) instead need reliable, ordered,
//! backpressured delivery, so we run a **TCP + TLS** connection on the *same
//! port number* as the input plane (TCP and UDP are separate namespaces, so no
//! conflict and no extra user-facing port).
//!
//! Peer authentication reuses the exact same self-signed certificate and
//! SHA-256 fingerprint pinning as the input plane: the caller supplies
//! `rustls` configs whose verifier pins against the shared `authorized_keys`
//! map (see `crypto::rustls_server_config` / `rustls_client_config`). By the
//! time a handshake completes, the peer is already authorized.

use std::net::SocketAddr;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

type BoxRead = Box<dyn AsyncRead + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Unpin>;

/// An authenticated, established reliable connection to a peer, split into its
/// read and write halves so reading and writing can be driven independently.
pub struct Connection {
    /// SHA-256 fingerprint of the peer's certificate (colon-separated hex),
    /// matching the format used by the input plane / authorized-keys map.
    pub fingerprint: String,
    /// remote socket address
    pub peer: SocketAddr,
    pub read: BoxRead,
    pub write: BoxWrite,
}

#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("peer did not present a certificate")]
    NoPeerCertificate,
}

/// Bind the reliable-channel listener on `0.0.0.0:port`.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await
}

/// Accept and TLS-handshake a single inbound connection. The handshake fails
/// (and this returns `Err`) if the peer's certificate is not authorized.
pub async fn accept(
    listener: &TcpListener,
    server_config: Arc<ServerConfig>,
) -> Result<Connection, ChannelError> {
    let (tcp, peer) = listener.accept().await?;
    let _ = tcp.set_nodelay(true);
    let stream = TlsAcceptor::from(server_config).accept(tcp).await?;
    let fingerprint = peer_fingerprint(stream.get_ref().1.peer_certificates())?;
    let (read, write) = tokio::io::split(stream);
    Ok(Connection {
        fingerprint,
        peer,
        read: Box::new(read),
        write: Box::new(write),
    })
}

/// Dial `addr` and TLS-handshake. Fails if the peer's certificate is not
/// authorized (or the peer is unreachable).
pub async fn dial(
    addr: SocketAddr,
    client_config: Arc<ClientConfig>,
) -> Result<Connection, ChannelError> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    // the verifier pins by fingerprint and ignores the hostname, but rustls
    // still requires a syntactically valid server name.
    let server_name = ServerName::try_from("lan-mouse").expect("valid dns name");
    let stream = TlsConnector::from(client_config)
        .connect(server_name, tcp)
        .await?;
    let fingerprint = peer_fingerprint(stream.get_ref().1.peer_certificates())?;
    let (read, write) = tokio::io::split(stream);
    Ok(Connection {
        fingerprint,
        peer: addr,
        read: Box::new(read),
        write: Box::new(write),
    })
}

/// Compute the colon-separated SHA-256 fingerprint of the peer's leaf cert.
fn peer_fingerprint(certs: Option<&[CertificateDer<'_>]>) -> Result<String, ChannelError> {
    let leaf = certs
        .and_then(|c| c.first())
        .ok_or(ChannelError::NoPeerCertificate)?;
    let digest = Sha256::digest(leaf.as_ref());
    Ok(digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":"))
}
