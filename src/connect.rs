use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use crate::listen::VerifyPeerCertificateFn;
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::pki_types::CertificateDer;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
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

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
    #[error("peer certificate `{0}` is not authorized")]
    Unauthorized(String),
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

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
    authorized_keys: Option<Arc<RwLock<HashMap<String, String>>>>,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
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
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => match rejected.get() {
                Some(fp) => Err((addr, LanMouseConnectionError::Unauthorized(fp.clone()))),
                None => Err((addr, e.into())),
            },
        }
    }
}

/// Fire a one-shot input-plane dial at each of `addrs:port` to trigger the
/// remote listener's `ConnectionAttempt`, surfacing *our* certificate
/// fingerprint to the peer during SAS pairing. We are not yet authorized
/// on the peer, so each dial is expected to fail at the peer's certificate
/// check — that is fine: the peer captured our fingerprint from the handshake
/// and can now display the matching pairing code. Runs detached; results are
/// logged and discarded, and nothing is authorized as a side effect.
pub(crate) fn spawn_pairing_probe(cert: Certificate, addrs: Vec<std::net::IpAddr>, port: u16) {
    for ip in addrs {
        let addr = SocketAddr::new(ip, port);
        let cert = cert.clone();
        spawn_local(async move {
            // The peer is not authorized yet. Checking its certificate would end
            // the handshake before it has seen ours, which is the point of the
            // probe. No input is sent and the connection is dropped right away.
            match connect(addr, cert, None).await {
                Ok(_) => log::info!("pairing probe to {addr} connected (peer already trusts us)"),
                Err((a, e)) => log::debug!("pairing probe to {a} finished ({e})"),
            }
        });
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    rejected_tx: Sender<String>,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone(), Some(authorized_keys.clone())));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(LanMouseConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`");
                    if let LanMouseConnectionError::Unauthorized(fingerprint) = e {
                        rejected_tx.send(fingerprint).expect("channel closed");
                    }
                }
            },
        };
    }
}

pub(crate) struct LanMouseConnection {
    cert: Certificate,
    client_manager: ClientManager,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: Sender<(ClientHandle, ProtoEvent)>,
    rejected_tx: Sender<String>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    /// Notifies the service loop that a client's pong `alive`
    /// (emulation availability) flipped, so it can broadcast the new
    /// "controllable" state to the frontend.
    alive_tx: Sender<ClientHandle>,
}

impl LanMouseConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        rejected_tx: Sender<String>,
        alive_tx: Sender<ClientHandle>,
    ) -> Self {
        let (recv_tx, recv_rx) = channel();
        Self {
            cert,
            client_manager,
            authorized_keys,
            rejected_tx,
            conns: Default::default(),
            connecting: Default::default(),
            recv_rx,
            recv_tx,
            ping_response: Default::default(),
            alive_tx,
        }
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        self.recv_rx.recv().await.expect("channel closed")
    }

    /// True when we have received at least one `Pong` from `handle` and its
    /// most recent one reported that input emulation is **unavailable**
    /// (`Pong(false)` — see the pong liveness). Used to refuse
    /// crossing onto a client we already know can't be controlled,
    /// rather than grabbing the pointer for one event before the first `send`
    /// bounces via `TargetEmulationDisabled`.
    ///
    /// A client that has never answered a `Pong` (no `active_addr` yet) is
    /// **not** considered unusable here: the input-plane connection is
    /// established lazily on the first cross, so that first cross must be
    /// allowed through to trigger the connect and learn liveness.
    ///
    /// Note the narrow window right after `connect_to_handle` sets
    /// `active_addr` but before the first `Pong` arrives: `alive` is still its
    /// default `false`, so this returns `true` for up to ~one ping cycle.
    /// That's harmless — `send()` gates on `alive` too and would bounce the
    /// event anyway; going through this path is in fact cleaner (it releases
    /// via `release_capture`). It only affects a *reconnect*, since the very
    /// first cross has no `active_addr` yet.
    pub(crate) fn known_unusable(&self, handle: ClientHandle) -> bool {
        self.client_manager.active_addr(handle).is_some() && !self.client_manager.alive(handle)
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let conn = {
                let conns = self.conns.lock().await;
                conns.get(&addr).cloned()
            };
            if let Some(conn) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        disconnect(
                            &self.client_manager,
                            handle,
                            addr,
                            &self.conns,
                            &self.alive_tx,
                        )
                        .await;
                        // The write failed and the connection was just torn
                        // down; report it so the caller can release the grab
                        // on this frame instead of falsely treating the event
                        // as delivered.
                        return Err(LanMouseConnectionError::NotConnected);
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            spawn_local(connect_to_handle(
                self.client_manager.clone(),
                self.cert.clone(),
                self.authorized_keys.clone(),
                handle,
                self.conns.clone(),
                self.connecting.clone(),
                self.recv_tx.clone(),
                self.rejected_tx.clone(),
                self.ping_response.clone(),
                self.alive_tx.clone(),
            ));
        }
        Err(LanMouseConnectionError::NotConnected)
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_to_handle(
    client_manager: ClientManager,
    cert: Certificate,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    handle: ClientHandle,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    rejected_tx: Sender<String>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    alive_tx: Sender<ClientHandle>,
) -> Result<(), LanMouseConnectionError> {
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert, authorized_keys, rejected_tx).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        log::info!("client ({handle}) connected @ {addr}");
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert(addr, conn.clone());
        connecting.lock().await.remove(&handle);

        // Best-effort version handshake. Send our commit hash once
        // immediately after the DTLS handshake; the listen side
        // mirrors a Hello back so the receive loop can populate
        // `peer_commit`. Old peers will silently skip this event
        // per the forward-compat handler in [`receive_loop`].
        let (buf, len) = ProtoEvent::Hello {
            commit: local_commit(),
        }
        .into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("hello send to {addr} failed: {e}");
        }

        // poll connection for active
        spawn_local(ping_pong(addr, conn.clone(), ping_response.clone()));

        // receiver
        spawn_local(receive_loop(
            client_manager,
            handle,
            addr,
            conn,
            conns,
            tx,
            ping_response.clone(),
            alive_tx,
        ));
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(LanMouseConnectionError::NotConnected)
}

async fn ping_pong(
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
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

#[allow(clippy::too_many_arguments)]
async fn receive_loop(
    client_manager: ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    conns: Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    alive_tx: Sender<ClientHandle>,
) {
    let mut buf = [0u8; MAX_EVENT_SIZE];
    while conn.recv(&mut buf).await.is_ok() {
        match buf.try_into() {
            Ok(event) => {
                log::trace!("{addr} <==<==<== {event}");
                match event {
                    ProtoEvent::Pong(b) => {
                        client_manager.set_active_addr(handle, Some(addr));
                        // broadcast the "controllable" state to the frontend
                        // only when the pong flag actually flips.
                        if client_manager.set_alive(handle, b) {
                            let _ = alive_tx.send(handle);
                        }
                        ping_response.borrow_mut().insert(addr);
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                    }
                    event => tx.send((handle, event)).expect("channel closed"),
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    disconnect(&client_manager, handle, addr, &conns, &alive_tx).await;
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conns: &Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>,
    alive_tx: &Sender<ClientHandle>,
) {
    log::warn!("client ({handle}) @ {addr} connection closed");
    conns.lock().await.remove(&addr);
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    // the input plane is down, so the pong `alive` flag is stale:
    // clear it and broadcast so the "controllable" indicator turns off
    // together with the connection.
    if client_manager.set_alive(handle, false) {
        let _ = alive_tx.send(handle);
    }
    let active: Vec<SocketAddr> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listen::{LanMouseListener, ListenEvent};
    use futures::StreamExt;

    /// The edge-cross gate must refuse only clients we have *confirmed*
    /// cannot emulate (a `Pong(false)`), never a client that simply hasn't been
    /// pinged yet — otherwise the lazy first cross could never establish the
    /// connection that produces the first `Pong`.
    #[test]
    fn known_unusable_only_for_confirmed_dead_clients() {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let client_manager = ClientManager::default();
        let (alive_tx, _alive_rx) = channel();
        let conn = LanMouseConnection::new(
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

    /// A listener on a free local port that authorizes nobody, with its address
    /// and certificate fingerprint.
    async fn listener_without_authorized_keys() -> (LanMouseListener, SocketAddr, String) {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let fingerprint = crypto::certificate_fingerprint(&cert);
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .and_then(|s| s.local_addr())
            .expect("free port")
            .port();
        let listener = LanMouseListener::new(port, cert, Default::default())
            .await
            .expect("listener");
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        (listener, addr, fingerprint)
    }

    #[tokio::test]
    async fn refuses_a_peer_that_is_not_authorized() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_listener, addr, fingerprint) = listener_without_authorized_keys().await;
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
                match connect(addr, cert, Some(Default::default())).await {
                    Err((_, LanMouseConnectionError::Unauthorized(fp))) => {
                        assert_eq!(fp, fingerprint)
                    }
                    Err((_, e)) => panic!("unexpected error: {e}"),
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
                let (mut listener, addr, _) = listener_without_authorized_keys().await;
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
}
