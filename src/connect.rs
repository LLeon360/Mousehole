//! Outgoing connections: from this computer to the clients it controls.

use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use crate::listen::VerifyPeerCertificateFn;
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_ipc::{ClientHandle, DEFAULT_PORT};
use mousehole_proto::{MAX_EVENT_SIZE, ProtoEvent};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    sync::{Arc, OnceLock, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

type ArcConn = Arc<dyn Conn + Send + Sync>;
/// descriptions of the authorized certificates, by fingerprint
pub(crate) type AuthorizedKeys = Arc<RwLock<HashMap<String, String>>>;

#[derive(Debug, Error)]
pub(crate) enum ConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected yet")]
    Connecting,
    #[error("connection lost")]
    Lost,
    #[error("no address answered")]
    Unreachable,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("connection timed out")]
    Timeout,
    #[error("the certificate `{fingerprint}` of {addr} is not authorized")]
    Unauthorized {
        addr: SocketAddr,
        fingerprint: String,
    },
}

/// Why a connection to a client could not be established.
#[derive(Debug)]
pub(crate) struct ConnectFailure {
    pub(crate) handle: ClientHandle,
    pub(crate) error: ConnectionError,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Accept the peer only if its certificate fingerprint has been authorized,
/// recording the fingerprint of a rejected certificate in `rejected`.
fn verify_peer(
    certs: &[Vec<u8>],
    authorized_keys: &RwLock<HashMap<String, String>>,
    rejected: &OnceLock<String>,
) -> Result<(), webrtc_dtls::Error> {
    let cert = certs.first().ok_or(webrtc_dtls::Error::ErrNoCertificates)?;
    let fingerprint = crypto::generate_fingerprint(cert);
    if authorized_keys
        .read()
        .expect("lock")
        .contains_key(&fingerprint)
    {
        Ok(())
    } else {
        let _ = rejected.set(fingerprint);
        Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
    }
}

/// Connect to `addr`. With `authorized_keys`, the connection is only made if the
/// peer's certificate is in it; without, any peer is accepted.
async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    authorized_keys: Option<AuthorizedKeys>,
) -> Result<ArcConn, ConnectionError> {
    log::info!("connecting to {addr} ...");
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    socket.connect(addr).await?;
    // certificates are self-signed, so instead of verifying a chain we only
    // talk to peers whose fingerprint the user has authorized
    let rejected = Arc::new(OnceLock::new());
    let verify_peer_certificate = authorized_keys.map(|authorized_keys| {
        let rejected = rejected.clone();
        Arc::new(move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
            verify_peer(certs, &authorized_keys, &rejected)
        }) as VerifyPeerCertificateFn
    });
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        verify_peer_certificate,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, DTLSConn::new(socket, config, true, None)).await {
        Ok(Ok(conn)) => Ok(Arc::new(conn)),
        Ok(Err(e)) => match rejected.get() {
            Some(fingerprint) => Err(ConnectionError::Unauthorized {
                addr,
                fingerprint: fingerprint.clone(),
            }),
            None => Err(e.into()),
        },
        Err(_) => Err(ConnectionError::Timeout),
    }
}

/// Dial a computer we want to pair with, so that it sees our certificate and can
/// show its side of the pairing code. Nothing is authorized, and the connection
/// is expected to be refused by the other side.
pub(crate) fn spawn_pairing_probe(cert: Certificate, addrs: Vec<IpAddr>, port: u16) {
    for ip in addrs {
        let addr = SocketAddr::new(ip, port);
        let cert = cert.clone();
        spawn_local(async move {
            // The peer is not authorized yet. Checking its certificate would end
            // the handshake before it has seen ours, which is the point of the
            // probe. No input is sent and the connection is dropped right away.
            match connect(addr, cert, None).await {
                Ok(_) => log::info!("pairing probe: {addr} has already authorized us"),
                Err(e) => log::debug!("pairing probe: {addr}: {e}"),
            }
        });
    }
}

/// Connect to whichever address answers first with an authorized certificate.
async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
) -> Result<(ArcConn, SocketAddr), ConnectionError> {
    let mut attempts = JoinSet::new();
    for &addr in addrs {
        let (cert, authorized_keys) = (cert.clone(), authorized_keys.clone());
        attempts
            .spawn_local(async move { (addr, connect(addr, cert, Some(authorized_keys)).await) });
    }
    let mut failure = ConnectionError::Unreachable;
    while let Some(attempt) = attempts.join_next().await {
        match attempt.expect("join error") {
            (addr, Ok(conn)) => return Ok((conn, addr)),
            (addr, Err(e)) => {
                log::warn!("failed to connect to {addr}: {e}");
                // tells the user more than that the other addresses did not answer
                if matches!(e, ConnectionError::Unauthorized { .. }) {
                    failure = e;
                }
            }
        }
    }
    Err(failure)
}

/// The connections to all clients. A client is connected to when the first event
/// is sent to it.
pub(crate) struct ClientConnections {
    shared: Shared,
    event_rx: Receiver<(ClientHandle, ProtoEvent)>,
}

/// State shared with the tasks that establish and serve the connections.
#[derive(Clone)]
struct Shared {
    cert: Certificate,
    client_manager: ClientManager,
    authorized_keys: AuthorizedKeys,
    conns: Rc<Mutex<HashMap<SocketAddr, ArcConn>>>,
    connecting: Rc<RefCell<HashSet<ClientHandle>>>,
    /// addresses that answered since the last round of pings
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    event_tx: Sender<(ClientHandle, ProtoEvent)>,
    failure_tx: Sender<ConnectFailure>,
    /// receives a client whenever its `alive` flag changes
    alive_tx: Sender<ClientHandle>,
}

impl ClientConnections {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized_keys: AuthorizedKeys,
        failure_tx: Sender<ConnectFailure>,
        alive_tx: Sender<ClientHandle>,
    ) -> Self {
        let (event_tx, event_rx) = channel();
        let shared = Shared {
            cert,
            client_manager,
            authorized_keys,
            conns: Default::default(),
            connecting: Default::default(),
            ping_response: Default::default(),
            event_tx,
            failure_tx,
            alive_tx,
        };
        Self { shared, event_rx }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// Whether the client is connected and has told us that it cannot emulate
    /// input. False for a client we are not connected to: crossing to it is what
    /// establishes the connection, so it must not be refused.
    pub(crate) fn known_unusable(&self, handle: ClientHandle) -> bool {
        let clients = &self.shared.client_manager;
        clients.active_addr(handle).is_some() && !clients.alive(handle)
    }

    /// Send an event to a client. If there is no connection yet, the event is
    /// dropped, connecting starts in the background and [`ConnectionError::Connecting`]
    /// is returned.
    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), ConnectionError> {
        let shared = &self.shared;
        if let Some(addr) = shared.client_manager.active_addr(handle) {
            let conn = shared.conns.lock().await.get(&addr).cloned();
            if let Some(conn) = conn {
                if !shared.client_manager.alive(handle) {
                    return Err(ConnectionError::TargetEmulationDisabled);
                }
                let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
                if let Err(e) = conn.send(&buf[..len]).await {
                    log::warn!("client {handle} failed to send: {e}");
                    shared.disconnect(handle, addr, &conn).await;
                    return Err(ConnectionError::Lost);
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        if shared.connecting.borrow_mut().insert(handle) {
            let shared = shared.clone();
            spawn_local(async move {
                let result = shared.connect_to_client(handle).await;
                shared.connecting.borrow_mut().remove(&handle);
                if let Err(error) = result {
                    log::warn!("client {handle}: {error}");
                    let _ = shared.failure_tx.send(ConnectFailure { handle, error });
                }
            });
        }
        Err(ConnectionError::Connecting)
    }
}

impl Shared {
    async fn connect_to_client(&self, handle: ClientHandle) -> Result<(), ConnectionError> {
        let ips = self.client_manager.get_ips(handle).unwrap_or_default();
        let port = self.client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs: Vec<_> = ips.into_iter().map(|ip| (ip, port).into()).collect();
        log::info!("client {handle} connecting ... (addresses: {addrs:?})");
        let (conn, addr) =
            connect_any(&addrs, self.cert.clone(), self.authorized_keys.clone()).await?;
        if !self.client_manager.has_addr(handle, addr) {
            log::info!("{addr} no longer belongs to client {handle}");
            let _ = conn.close().await;
            return Ok(());
        }
        log::info!("client {handle} connected @ {addr}");
        self.client_manager.set_active_addr(handle, Some(addr));
        self.conns.lock().await.insert(addr, conn.clone());

        // tell the peer which build we run; peers that do not know this event skip it
        let hello = ProtoEvent::Hello {
            commit: local_commit(),
        };
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = hello.into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("hello send to {addr} failed: {e}");
        }

        spawn_local(ping_pong(addr, conn.clone(), self.ping_response.clone()));
        spawn_local(self.clone().receive_loop(handle, addr, conn));
        Ok(())
    }

    async fn receive_loop(self, handle: ClientHandle, addr: SocketAddr, conn: ArcConn) {
        let fingerprint = crypto::peer_fingerprint(&conn).await.unwrap_or_default();
        let mut buf = [0u8; MAX_EVENT_SIZE];
        while conn.recv(&mut buf).await.is_ok() {
            match buf.try_into() {
                Ok(event) => {
                    log::trace!("{addr} <==<==<== {event}");
                    match event {
                        ProtoEvent::Pong(_) if !self.client_manager.has_addr(handle, addr) => {
                            log::info!("{addr} no longer belongs to client {handle}");
                            break;
                        }
                        ProtoEvent::Pong(_) if !self.is_authorized(&fingerprint) => {
                            log::info!("{addr} is no longer authorized");
                            break;
                        }
                        ProtoEvent::Pong(alive) => {
                            self.client_manager.set_active_addr(handle, Some(addr));
                            self.set_alive(handle, alive);
                            self.ping_response.borrow_mut().insert(addr);
                        }
                        ProtoEvent::Hello { commit } => {
                            self.client_manager.set_peer_commit(handle, Some(commit));
                        }
                        event => {
                            if self.event_tx.send((handle, event)).is_err() {
                                break; // the daemon is shutting down
                            }
                        }
                    }
                }
                // an event type added in a newer version; every datagram holds one
                // whole event, so the next one can be read as usual
                Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
            }
        }
        self.disconnect(handle, addr, &conn).await;
    }

    /// Close a connection and forget it. If it stayed open, its pings would keep the peer from
    /// releasing keys that were held down when sending failed.
    async fn disconnect(&self, handle: ClientHandle, addr: SocketAddr, conn: &ArcConn) {
        let _ = conn.close().await;
        log::warn!("client {handle} @ {addr} connection closed");
        let mut conns = self.conns.lock().await;
        if conns.get(&addr).is_some_and(|c| !Arc::ptr_eq(c, conn)) {
            return; // there is a newer connection to the same address
        }
        conns.remove(&addr);
        log::info!("active connections: {:?}", conns.keys());
        if self.client_manager.active_addr(handle) != Some(addr) {
            return; // the client uses another connection by now
        }
        self.client_manager.set_active_addr(handle, None);
        self.client_manager.set_peer_commit(handle, None);
        self.set_alive(handle, false);
    }

    fn is_authorized(&self, fingerprint: &str) -> bool {
        self.authorized_keys
            .read()
            .expect("lock")
            .contains_key(fingerprint)
    }

    fn set_alive(&self, handle: ClientHandle, alive: bool) {
        if self.client_manager.set_alive(handle, alive) {
            let _ = self.alive_tx.send(handle);
        }
    }
}

async fn ping_pong(
    addr: SocketAddr,
    conn: ArcConn,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
) {
    loop {
        let (buf, len) = ProtoEvent::Ping.into();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&addr) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        listen::ListenEvent,
        testing::{Pair, listener},
    };
    use futures::StreamExt;

    #[test]
    fn known_unusable_only_for_confirmed_dead_clients() {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let client_manager = ClientManager::default();
        let (alive_tx, _alive_rx) = channel();
        let conn = ClientConnections::new(
            cert,
            client_manager.clone(),
            Default::default(),
            channel().0,
            alive_tx,
        );
        let handle = client_manager.add_client();

        // never pinged (no active_addr): allowed through so connect can happen
        assert!(!conn.known_unusable(handle));

        // pinged and reported emulation-capable
        let addr: SocketAddr = "127.0.0.1:4242".parse().unwrap();
        client_manager.set_active_addr(handle, Some(addr));
        client_manager.set_alive(handle, true);
        assert!(!conn.known_unusable(handle));

        // pinged and reported unavailable -> refuse crossing
        client_manager.set_alive(handle, false);
        assert!(conn.known_unusable(handle));
    }

    fn peer_cert() -> Vec<u8> {
        let cert =
            Certificate::generate_self_signed(vec!["ignored".to_owned()]).expect("certificate");
        cert.certificate[0].to_vec()
    }

    #[test]
    fn verify_peer_accepts_authorized_fingerprint() {
        let cert = peer_cert();
        let fingerprint = crypto::generate_fingerprint(&cert);
        let authorized = RwLock::new(HashMap::from([(fingerprint, "peer".to_owned())]));
        let rejected = OnceLock::new();
        assert!(verify_peer(&[cert], &authorized, &rejected).is_ok());
        assert!(rejected.get().is_none());
    }

    #[test]
    fn verify_peer_rejects_unknown_fingerprint() {
        let cert = peer_cert();
        let fingerprint = crypto::generate_fingerprint(&cert);
        let authorized = RwLock::new(HashMap::new());
        let rejected = OnceLock::new();
        assert!(verify_peer(&[cert], &authorized, &rejected).is_err());
        assert_eq!(rejected.get(), Some(&fingerprint));
    }

    #[test]
    fn verify_peer_rejects_missing_certificate() {
        let authorized = RwLock::new(HashMap::new());
        let rejected = OnceLock::new();
        assert!(verify_peer(&[], &authorized, &rejected).is_err());
    }

    #[tokio::test]
    async fn refuses_a_peer_that_is_not_authorized() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_listener, addr, fingerprint) = listener(Default::default()).await;
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
                match connect(addr, cert, Some(Default::default())).await {
                    Err(ConnectionError::Unauthorized {
                        fingerprint: fp, ..
                    }) => {
                        assert_eq!(fp, fingerprint)
                    }
                    Err(e) => panic!("unexpected error: {e}"),
                    Ok(_) => panic!("connected to an unauthorized peer"),
                }
            })
            .await;
    }

    /// Code pairing starts with a probe to a peer neither side has authorized.
    /// The peer can only show its code if it gets to see our certificate.
    #[tokio::test]
    async fn pairing_probe_shows_our_certificate_to_the_peer() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut listener, addr, _) = listener(Default::default()).await;
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
                let fingerprint = crypto::certificate_fingerprint(&cert);
                spawn_pairing_probe(cert, vec![addr.ip()], addr.port());
                let event = tokio::time::timeout(Duration::from_secs(10), listener.next())
                    .await
                    .expect("the peer never saw the probe");
                match event {
                    Some(ListenEvent::Rejected { fingerprint: fp }) => {
                        assert_eq!(fp, fingerprint)
                    }
                    _ => panic!("expected a rejected connection attempt"),
                }
            })
            .await;
    }

    /// Handles are reused. A new client must not inherit the connection of a removed
    /// one, or input meant for one computer would go to another.
    #[tokio::test]
    async fn connection_of_a_removed_client_is_not_reused() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                pair.clients.remove_client(handle);
                assert_eq!(pair.clients.add_client(), handle);
                pair.serve_until(|p| p.conns.shared.conns.try_lock().is_ok_and(|c| c.is_empty()))
                    .await;
                assert_eq!(pair.clients.active_addr(handle), None);
                assert!(!pair.clients.alive(handle));
            })
            .await;
    }

    #[tokio::test]
    async fn withdrawing_authorization_ends_the_connection() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                pair.listener_keys.write().unwrap().clear();
                pair.serve_until(|p| !p.clients.alive(handle)).await;
                assert!(pair.conns.shared.connect_to_client(handle).await.is_err());

                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                pair.conns.shared.authorized_keys.write().unwrap().clear();
                pair.serve_until(|p| !p.clients.alive(handle)).await;
                assert!(matches!(
                    pair.conns.shared.connect_to_client(handle).await,
                    Err(ConnectionError::Unauthorized { .. })
                ));
            })
            .await;
    }

    /// The same as above, but the client is removed before the connection is established.
    #[tokio::test]
    async fn connection_for_a_removed_client_is_dropped() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let pair = Pair::connect().await;
                let handle = pair.handle;
                let (result, new_handle) =
                    tokio::join!(pair.conns.shared.connect_to_client(handle), async {
                        pair.clients.remove_client(handle);
                        pair.clients.add_client()
                    });
                assert!(result.is_ok());
                assert_eq!(new_handle, handle);
                assert_eq!(pair.clients.active_addr(handle), None);
            })
            .await;
    }

    #[tokio::test]
    async fn closing_an_old_connection_keeps_the_new_one() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let pair = Pair::connect().await;
                let (handle, shared) = (pair.handle, &pair.conns.shared);
                let addr = pair.clients.active_addr(handle).expect("connected");
                let old = shared.conns.lock().await[&addr].clone();
                shared.connect_to_client(handle).await.expect("reconnect");

                shared.disconnect(handle, addr, &old).await;
                assert_eq!(pair.clients.active_addr(handle), Some(addr));
                let new = shared.conns.lock().await[&addr].clone();
                assert!(!Arc::ptr_eq(&old, &new));

                shared.disconnect(handle, addr, &new).await;
                assert_eq!(pair.clients.active_addr(handle), None);
                assert!(shared.conns.lock().await.is_empty());
            })
            .await;
    }

    /// The release build aborts on a panic, which would leave keys held down.
    #[tokio::test]
    async fn events_arriving_during_shutdown_are_ignored() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let ClientConnections { shared, event_rx } = pair.conns;
                drop(event_rx);
                let answer_pings = async {
                    while let Some(event) = pair.listener.next().await {
                        if let ListenEvent::Msg { addr, .. } = event {
                            pair.listener.reply(addr, ProtoEvent::Ack(0)).await;
                        }
                    }
                };
                let closed = async {
                    while pair.clients.active_addr(pair.handle).is_some() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::select! {
                    _ = closed => {}
                    _ = answer_pings => panic!("the listener stopped"),
                    _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("not closed"),
                }
                assert!(shared.conns.lock().await.is_empty());
            })
            .await;
    }
}
