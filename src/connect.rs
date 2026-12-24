//! Outgoing connections: from this computer to the clients it controls.

use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use crate::listen::VerifyPeerCertificateFn;
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_ipc::{ClientHandle, DEFAULT_PORT, DeviceLostReason, keyboard::System};
use mousehole_proto::{MAX_EVENT_SIZE, ProtoEvent, ProtocolError};
use rustls::pki_types::CertificateDer;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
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

pub(crate) type ArcConn = Arc<dyn Conn + Send + Sync>;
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
    /// only without a check of the peer's certificate, see [`connect`]
    #[error("the other computer answered, but has not authorized this one")]
    Refused,
    #[error("the certificate `{fingerprint}` of {addr} is not authorized")]
    Unauthorized {
        addr: SocketAddr,
        fingerprint: String,
    },
    #[error("{addr} has the certificate `{fingerprint}`, not the one that was paired")]
    DifferentComputer {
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

/// A connected client is pinged at this interval, and the connection is closed after
/// [`MAX_MISSED_PINGS`] intervals in a row without an answer.
pub(crate) const PING_INTERVAL: Duration = Duration::from_millis(500);
pub(crate) const MAX_MISSED_PINGS: u32 = 4;

/// Larger than any datagram that `webrtc_dtls` can receive. A message that does not fit the buffer
/// ends the connection, and newer versions may send longer ones than we know.
const DATAGRAM_SIZE: usize = 8192;

/// Receive the next message. The inner result is an error for a message that a newer version added.
/// Every datagram holds one whole message, so the next one can be read as usual.
pub(crate) async fn receive_event(
    conn: &ArcConn,
) -> Result<Result<ProtoEvent, ProtocolError>, webrtc_util::Error> {
    let mut datagram = [0u8; DATAGRAM_SIZE];
    conn.recv(&mut datagram).await?;
    let event: [u8; MAX_EVENT_SIZE] = datagram[..MAX_EVENT_SIZE].try_into().expect("length");
    Ok(event.try_into())
}

/// The certificates that are accepted from the other side of an outgoing connection.
#[derive(Clone)]
struct AcceptedPeers {
    authorized_keys: AuthorizedKeys,
    /// the fingerprint the peer must have, which has to be authorized as well
    expected: Option<String>,
}

impl AcceptedPeers {
    fn contains(&self, fingerprint: &str) -> bool {
        self.is_expected(fingerprint)
            && self
                .authorized_keys
                .read()
                .expect("lock")
                .contains_key(fingerprint)
    }

    fn is_expected(&self, fingerprint: &str) -> bool {
        self.expected.as_deref().is_none_or(|e| e == fingerprint)
    }

    /// Check a certificate during the handshake. The fingerprint of a rejected one is recorded in
    /// `rejected`.
    fn verify(
        &self,
        certs: &[Vec<u8>],
        rejected: &OnceLock<String>,
    ) -> Result<(), webrtc_dtls::Error> {
        let cert = certs.first().ok_or(webrtc_dtls::Error::ErrNoCertificates)?;
        let fingerprint = crypto::generate_fingerprint(cert);
        if self.contains(&fingerprint) {
            Ok(())
        } else {
            let _ = rejected.set(fingerprint);
            Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
        }
    }

    fn rejection(&self, addr: SocketAddr, fingerprint: String) -> ConnectionError {
        if self.is_expected(&fingerprint) {
            ConnectionError::Unauthorized { addr, fingerprint }
        } else {
            ConnectionError::DifferentComputer { addr, fingerprint }
        }
    }
}

/// Connect to `addr`. Without `accepted`, any certificate of the peer is accepted, and the error is
/// [`ConnectionError::Refused`] if it has shown one before the handshake failed.
async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    accepted: Option<AcceptedPeers>,
) -> Result<ArcConn, ConnectionError> {
    log::info!("connecting to {addr} ...");
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    socket.connect(addr).await?;
    // certificates are self-signed, so instead of verifying a chain we only
    // talk to peers whose fingerprint the user has authorized
    let rejected = Arc::new(OnceLock::new());
    let answered = Arc::new(AtomicBool::new(false));
    let verify_peer_certificate: VerifyPeerCertificateFn = {
        let (accepted, rejected, answered) = (accepted.clone(), rejected.clone(), answered.clone());
        Arc::new(move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
            answered.store(true, Ordering::Relaxed);
            accepted
                .as_ref()
                .map_or(Ok(()), |accepted| accepted.verify(certs, &rejected))
        })
    };
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        verify_peer_certificate: Some(verify_peer_certificate),
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, DTLSConn::new(socket, config, true, None)).await {
        Ok(Ok(conn)) => Ok(Arc::new(conn)),
        _ if accepted.is_none() && answered.load(Ordering::Relaxed) => {
            Err(ConnectionError::Refused)
        }
        Ok(Err(e)) => match (rejected.get(), accepted) {
            (Some(fingerprint), Some(accepted)) => {
                Err(accepted.rejection(addr, fingerprint.clone()))
            }
            _ => Err(e.into()),
        },
        Err(_) => Err(ConnectionError::Timeout),
    }
}

/// Dial a computer we want to pair with, so that it sees our certificate and can
/// show its side of the pairing code. Nothing is authorized, and the connection
/// is expected to be refused by the other side. Returns whether it answered at any of `addrs`.
pub(crate) async fn pairing_probe(cert: Certificate, addrs: Vec<IpAddr>, port: u16) -> bool {
    let mut attempts = JoinSet::new();
    for ip in addrs {
        let addr = SocketAddr::new(ip, port);
        let cert = cert.clone();
        attempts.spawn_local(async move {
            // The peer is not authorized yet. Checking its certificate would end
            // the handshake before it has seen ours, which is the point of the
            // probe. No input is sent and the connection is dropped right away.
            match connect(addr, cert, None).await {
                Ok(_) => log::info!("pairing probe: {addr} has already authorized us"),
                Err(ConnectionError::Refused) => log::debug!("pairing probe: {addr} has seen us"),
                Err(e) => {
                    log::debug!("pairing probe: {addr}: {e}");
                    return false;
                }
            }
            true
        });
    }
    // all attempts have to run to their end, because the peer may be reachable only at one address
    let answered = attempts.join_all().await;
    answered.contains(&true)
}

/// Connect to whichever address answers first with an accepted certificate.
async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    accepted: AcceptedPeers,
) -> Result<(ArcConn, SocketAddr), ConnectionError> {
    let mut attempts = JoinSet::new();
    for &addr in addrs {
        let (cert, accepted) = (cert.clone(), accepted.clone());
        attempts.spawn_local(async move { (addr, connect(addr, cert, Some(accepted)).await) });
    }
    let mut failure = ConnectionError::Unreachable;
    while let Some(attempt) = attempts.join_next().await {
        match attempt.expect("join error") {
            (addr, Ok(conn)) => return Ok((conn, addr)),
            (addr, Err(e)) => {
                log::warn!("failed to connect to {addr}: {e}");
                // Keep the error that tells the user most. A paired client that answers but is not
                // authorized matters more than another computer at one of its addresses.
                match e {
                    ConnectionError::Unauthorized { .. } => failure = e,
                    ConnectionError::DifferentComputer { .. }
                        if matches!(failure, ConnectionError::Unreachable) =>
                    {
                        failure = e
                    }
                    _ => {}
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
    /// The connection in use for each client. The handle is the key, because two clients
    /// can have the same address and still be different computers.
    conns: Rc<Mutex<HashMap<ClientHandle, (SocketAddr, ArcConn)>>>,
    connecting: Rc<RefCell<HashSet<ClientHandle>>>,
    event_tx: Sender<(ClientHandle, ProtoEvent)>,
    failure_tx: Sender<ConnectFailure>,
    /// receives a client whenever its `alive` or `game_mode` flag changes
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
            event_tx,
            failure_tx,
            alive_tx,
        };
        Self { shared, event_rx }
    }

    #[cfg(test)]
    pub(crate) fn client_manager(&self) -> &ClientManager {
        &self.shared.client_manager
    }

    #[cfg(test)]
    pub(crate) async fn connection(&self, handle: ClientHandle) -> ArcConn {
        self.shared.conns.lock().await[&handle].1.clone()
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// The name of a client for the log.
    pub(crate) fn client_name(&self, handle: ClientHandle) -> String {
        self.shared
            .client_manager
            .get_hostname(handle)
            .unwrap_or_else(|| format!("client {handle}"))
    }

    /// Whether the client is connected and has told us that it cannot emulate
    /// input. False for a client we are not connected to: crossing to it is what
    /// establishes the connection, so it must not be refused.
    pub(crate) fn known_unusable(&self, handle: ClientHandle) -> bool {
        let clients = &self.shared.client_manager;
        clients.active_addr(handle).is_some() && clients.alive(handle) == Some(false)
    }

    /// Why a client takes no input although it is connected.
    pub(crate) fn refusal(&self, handle: ClientHandle) -> DeviceLostReason {
        if self.shared.client_manager.game_mode(handle) {
            DeviceLostReason::GameMode
        } else {
            DeviceLostReason::EmulationUnavailable
        }
    }

    /// Whether the client is connected and accepts input.
    pub(crate) fn ready(&self, handle: ClientHandle) -> bool {
        let clients = &self.shared.client_manager;
        clients.active_addr(handle).is_some() && clients.alive(handle) == Some(true)
    }

    /// By how much movement for the client has to be multiplied, see
    /// [`ClientManager::pointer_factor`].
    pub(crate) fn pointer_factor(&self, handle: ClientHandle) -> f64 {
        self.shared.client_manager.pointer_factor(handle)
    }

    /// What the client said it runs, if it did.
    pub(crate) fn peer_system(&self, handle: ClientHandle) -> Option<System> {
        self.shared.client_manager.peer_system(handle)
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
            let conn = shared.conns.lock().await.get(&handle).cloned();
            if let Some((_, conn)) = conn.filter(|(a, _)| *a == addr) {
                match shared.client_manager.alive(handle) {
                    Some(true) => {}
                    Some(false) => return Err(ConnectionError::TargetEmulationDisabled),
                    None => return Err(ConnectionError::Connecting),
                }
                let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
                #[cfg(test)]
                if crate::testing::faults::take(&event, &conn, &buf[..len]) {
                    return Ok(());
                }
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
        let accepted = self.accepted_peers(handle);
        let (conn, addr) = connect_any(&addrs, self.cert.clone(), accepted).await?;
        let fingerprint = crypto::peer_fingerprint(&conn).await.unwrap_or_default();
        if !self.is_client(handle, addr, &fingerprint) {
            log::info!("{addr} no longer belongs to client {handle}");
            let _ = conn.close().await;
            return Ok(());
        }
        log::info!("client {handle} connected @ {addr}");
        self.client_manager.set_active_addr(handle, Some(addr));
        self.conns.lock().await.insert(handle, (addr, conn.clone()));

        // tell the peer which build we run
        let hello = ProtoEvent::Hello {
            commit: local_commit(),
        };
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = hello.into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("hello send to {addr} failed: {e}");
        }

        spawn_local(self.clone().serve(handle, addr, conn, fingerprint));
        Ok(())
    }

    /// Serve a connection until it ends, and close it.
    async fn serve(
        self,
        handle: ClientHandle,
        addr: SocketAddr,
        conn: ArcConn,
        fingerprint: String,
    ) {
        let answered = Cell::new(false);
        tokio::select! {
            _ = self.receive_loop(handle, addr, &conn, &fingerprint, &answered) => {}
            _ = ping_until_silent(addr, &conn, &answered) => {}
        }
        self.disconnect(handle, addr, &conn).await;
    }

    async fn receive_loop(
        &self,
        handle: ClientHandle,
        addr: SocketAddr,
        conn: &ArcConn,
        fingerprint: &str,
        answered: &Cell<bool>,
    ) {
        while let Ok(event) = receive_event(conn).await {
            let event = match event {
                Ok(event) => event,
                Err(e) => {
                    log::debug!("ignoring undecodable event from {addr}: {e}");
                    continue;
                }
            };
            log::trace!("{addr} <==<==<== {event}");
            match event {
                ProtoEvent::Pong(_) if !self.is_client(handle, addr, fingerprint) => {
                    log::info!("{addr} no longer belongs to client {handle}");
                    break;
                }
                ProtoEvent::Pong(_) if !self.is_authorized(fingerprint) => {
                    log::info!("{addr} is no longer authorized");
                    break;
                }
                ProtoEvent::Pong(_) if !self.is_in_use(handle, conn).await => {
                    log::info!("client {handle} uses another connection than {addr} now");
                    break;
                }
                ProtoEvent::Pong(alive) => {
                    self.client_manager.set_active_addr(handle, Some(addr));
                    if alive {
                        // in case the message that it has ended was lost
                        self.set_game_mode(handle, false);
                    }
                    self.set_alive(handle, Some(alive));
                    answered.set(true);
                }
                ProtoEvent::GameMode(on) => {
                    if self.is_in_use(handle, conn).await {
                        self.set_game_mode(handle, on);
                    }
                }
                ProtoEvent::Hello { commit } => {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                }
                ProtoEvent::System(system) => {
                    let system = system_from_wire(system);
                    self.client_manager.set_peer_system(handle, system);
                }
                event => {
                    if self.event_tx.send((handle, event)).is_err() {
                        break; // the daemon is shutting down
                    }
                }
            }
        }
    }

    fn accepted_peers(&self, handle: ClientHandle) -> AcceptedPeers {
        AcceptedPeers {
            authorized_keys: self.authorized_keys.clone(),
            expected: self.client_manager.fingerprint(handle),
        }
    }

    /// Whether the computer at `addr` is this client. The settings of a client can change while it
    /// is connected, and the handle of a removed one is given to the next.
    fn is_client(&self, handle: ClientHandle, addr: SocketAddr, fingerprint: &str) -> bool {
        self.client_manager.has_addr(handle, addr)
            && self.accepted_peers(handle).is_expected(fingerprint)
    }

    async fn is_in_use(&self, handle: ClientHandle, conn: &ArcConn) -> bool {
        let conns = self.conns.lock().await;
        conns
            .get(&handle)
            .is_some_and(|(_, c)| Arc::ptr_eq(c, conn))
    }

    /// Close a connection and forget it. If it stayed open, its pings would keep the peer from
    /// releasing keys that were held down when sending failed.
    async fn disconnect(&self, handle: ClientHandle, addr: SocketAddr, conn: &ArcConn) {
        let _ = conn.close().await;
        log::warn!("client {handle} @ {addr} connection closed");
        let mut conns = self.conns.lock().await;
        if !conns
            .get(&handle)
            .is_some_and(|(_, c)| Arc::ptr_eq(c, conn))
        {
            return; // there is a newer connection
        }
        conns.remove(&handle);
        drop(conns);
        if self.client_manager.active_addr(handle) != Some(addr) {
            return; // the settings of the client were changed
        }
        self.client_manager.set_active_addr(handle, None);
        self.client_manager.set_peer_commit(handle, None);
        self.client_manager.set_peer_system(handle, None);
        self.set_game_mode(handle, false);
        self.set_alive(handle, None);
    }

    fn is_authorized(&self, fingerprint: &str) -> bool {
        self.authorized_keys
            .read()
            .expect("lock")
            .contains_key(fingerprint)
    }

    fn set_game_mode(&self, handle: ClientHandle, on: bool) {
        if self.client_manager.set_game_mode(handle, on) {
            let _ = self.alive_tx.send(handle);
        }
    }

    fn set_alive(&self, handle: ClientHandle, alive: Option<bool>) {
        if self.client_manager.set_alive(handle, alive) {
            let _ = self.alive_tx.send(handle);
        }
    }
}

/// How often a new connection is told which system this computer runs.
const SYSTEM_REPEATS: u32 = 10;

/// Ping a client until it stops answering. The receiver of the answers sets `answered`.
async fn ping_until_silent(addr: SocketAddr, conn: &ArcConn, answered: &Cell<bool>) {
    let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
    let system = ProtoEvent::System(local_system());
    let (system, system_len): ([u8; MAX_EVENT_SIZE], usize) = system.into();
    let mut missed = 0;
    let mut told = 0;
    while missed < MAX_MISSED_PINGS {
        // A datagram can get lost, so say more than once what this computer is. The other side
        // answers each with what it is.
        if told < SYSTEM_REPEATS {
            told += 1;
            if let Err(e) = conn.send(&system[..system_len]).await {
                log::debug!("system send to {addr} failed: {e}");
            }
        }
        #[cfg(test)]
        let lost = crate::testing::faults::take(&ProtoEvent::Ping, conn, &buf[..len]);
        #[cfg(not(test))]
        let lost = false;
        let sent = if lost {
            Ok(len)
        } else {
            conn.send(&buf[..len]).await
        };
        if let Err(e) = sent {
            return log::warn!("{addr}: send error `{e}`, closing connection");
        }
        log::trace!("PING >->->->->- {addr}");
        tokio::time::sleep(PING_INTERVAL).await;
        missed = if answered.replace(false) {
            0
        } else {
            missed + 1
        };
    }
    log::warn!("{addr} did not respond, closing connection");
}

/// This computer's system, as [`ProtoEvent::System`] names it.
pub(crate) fn local_system() -> u8 {
    match System::local() {
        System::Windows => mousehole_proto::SYSTEM_WINDOWS,
        System::Mac => mousehole_proto::SYSTEM_MAC,
        System::Linux => mousehole_proto::SYSTEM_LINUX,
    }
}

fn system_from_wire(system: u8) -> Option<System> {
    match system {
        mousehole_proto::SYSTEM_WINDOWS => Some(System::Windows),
        mousehole_proto::SYSTEM_MAC => Some(System::Mac),
        mousehole_proto::SYSTEM_LINUX => Some(System::Linux),
        _ => None,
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
        // connected, but the client has not answered yet
        assert!(!conn.known_unusable(handle));
        client_manager.set_alive(handle, Some(true));
        assert!(!conn.known_unusable(handle));

        // pinged and reported unavailable -> refuse crossing
        client_manager.set_alive(handle, Some(false));
        assert!(conn.known_unusable(handle));
    }

    fn peer_cert() -> Vec<u8> {
        let cert =
            Certificate::generate_self_signed(vec!["ignored".to_owned()]).expect("certificate");
        cert.certificate[0].to_vec()
    }

    fn accepted(authorized: &[&String], expected: Option<&String>) -> AcceptedPeers {
        let keys = authorized.iter().map(|&fp| (fp.clone(), "peer".to_owned()));
        AcceptedPeers {
            authorized_keys: Arc::new(RwLock::new(keys.collect())),
            expected: expected.cloned(),
        }
    }

    #[test]
    fn only_the_authorized_and_expected_certificate_is_accepted() {
        let cert = peer_cert();
        let ours = &crypto::generate_fingerprint(&cert);
        let other = &"other".to_owned();
        let verify = |accepted: AcceptedPeers| {
            let rejected = OnceLock::new();
            let result = accepted.verify(std::slice::from_ref(&cert), &rejected);
            assert_eq!(rejected.get(), result.is_err().then_some(ours));
            result.is_ok()
        };
        assert!(verify(accepted(&[ours], None)));
        assert!(verify(accepted(&[ours, other], Some(ours))));
        assert!(!verify(accepted(&[], None)));
        assert!(!verify(accepted(&[other], None)));
        assert!(!verify(accepted(&[ours, other], Some(other))));
        assert!(!verify(accepted(&[], Some(ours))));
    }

    #[test]
    fn missing_certificate_is_rejected() {
        let accepted = accepted(&[], None);
        assert!(accepted.verify(&[], &OnceLock::new()).is_err());
    }

    #[tokio::test]
    async fn refuses_a_peer_that_is_not_authorized() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_listener, addr, fingerprint) = listener(Default::default()).await;
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
                match connect(addr, cert, Some(accepted(&[], None))).await {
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

    /// Both computers are authorized, so only the fingerprint of the client tells them apart.
    #[tokio::test]
    async fn a_paired_client_is_not_replaced_by_another_authorized_computer() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let (handle, shared) = (pair.handle, pair.conns.shared.clone());
                let addr = pair.clients.active_addr(handle).expect("connected");
                let (_, conn) = shared.conns.lock().await[&handle].clone();
                let actual = crypto::peer_fingerprint(&conn).await.expect("certificate");

                let pair_with = |fingerprint: &str| {
                    let (mut config, _) = pair.clients.get_state(handle).expect("client");
                    config.fingerprint = Some(fingerprint.to_owned());
                    pair.clients.set_config(handle, config);
                };
                pair_with(&actual);
                shared.connect_to_client(handle).await.expect("reconnect");

                pair_with("other");
                match shared.connect_to_client(handle).await {
                    Err(ConnectionError::DifferentComputer {
                        addr: a,
                        fingerprint,
                    }) => assert_eq!((a, fingerprint), (addr, actual)),
                    result => panic!("unexpected result: {result:?}"),
                }
                // an open connection ends as well
                pair.serve_until(|p| p.clients.active_addr(handle).is_none())
                    .await;
                assert!(shared.conns.lock().await.is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn changing_the_port_of_a_connected_client_ends_its_connection() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                let port = pair.clients.get_port(handle).expect("client");
                pair.clients.set_port(handle, port ^ 1);
                pair.serve_until(|p| p.conns.shared.conns.try_lock().is_ok_and(|c| c.is_empty()))
                    .await;
                pair.clients.set_port(handle, port);
                pair.conns
                    .shared
                    .connect_to_client(handle)
                    .await
                    .expect("reconnect");
                pair.serve_until(|p| p.clients.alive(handle) == Some(true))
                    .await;
                pair.conns
                    .send(ProtoEvent::Ping, handle)
                    .await
                    .expect("send");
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
                let probe = spawn_local(pairing_probe(cert, vec![addr.ip()], addr.port()));
                let event = tokio::time::timeout(Duration::from_secs(10), listener.next())
                    .await
                    .expect("the peer never saw the probe");
                match event {
                    Some(ListenEvent::Rejected { fingerprint: fp }) => {
                        assert_eq!(fp, fingerprint)
                    }
                    _ => panic!("expected a rejected connection attempt"),
                }
                assert!(probe.await.unwrap(), "the peer has answered");
            })
            .await;
    }

    #[tokio::test]
    async fn pairing_probe_notices_that_nobody_answers() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
                // receives the probe like a computer whose firewall drops it, and stays silent
                let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                let addr = silent.local_addr().unwrap();
                assert!(!pairing_probe(cert, vec![addr.ip()], addr.port()).await);
            })
            .await;
    }

    /// The connection ends with the client. A client added later must not inherit it, or input meant
    /// for one computer would go to another.
    #[tokio::test]
    async fn connection_of_a_removed_client_is_not_reused() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                pair.clients.remove_client(handle);
                let added = pair.clients.add_client();
                pair.serve_until(|p| p.conns.shared.conns.try_lock().is_ok_and(|c| c.is_empty()))
                    .await;
                for handle in [handle, added] {
                    assert_eq!(pair.clients.active_addr(handle), None);
                    assert_ne!(pair.clients.alive(handle), Some(true));
                }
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
                pair.serve_until(|p| p.clients.alive(handle) != Some(true))
                    .await;
                assert!(pair.conns.shared.connect_to_client(handle).await.is_err());

                let mut pair = Pair::connect().await;
                let handle = pair.handle;
                pair.conns.shared.authorized_keys.write().unwrap().clear();
                pair.serve_until(|p| p.clients.alive(handle) != Some(true))
                    .await;
                assert!(matches!(
                    pair.conns.shared.connect_to_client(handle).await,
                    Err(ConnectionError::Unauthorized { .. })
                ));
            })
            .await;
    }

    /// A client can be removed while the connection to it is being established.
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
                assert_eq!(pair.clients.active_addr(handle), None);
                assert_eq!(pair.clients.active_addr(new_handle), None);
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
                let (_, old) = shared.conns.lock().await[&handle].clone();
                shared.connect_to_client(handle).await.expect("reconnect");

                shared.disconnect(handle, addr, &old).await;
                assert_eq!(pair.clients.active_addr(handle), Some(addr));
                let (_, new) = shared.conns.lock().await[&handle].clone();
                assert!(!Arc::ptr_eq(&old, &new));

                shared.disconnect(handle, addr, &new).await;
                assert_eq!(pair.clients.active_addr(handle), None);
                assert!(shared.conns.lock().await.is_empty());
            })
            .await;
    }

    /// Such an event must not cause a panic. The release build would abort and leave keys held down
    /// on the other computer.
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
