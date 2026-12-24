//! Helpers shared by the tests of this crate.

use crate::{
    client::ClientManager,
    connect::{AuthorizedKeys, ClientConnections, ConnectionError},
    crypto,
    listen::{ListenEvent, PeerListener},
};
use futures::StreamExt;
use local_channel::mpsc::channel;
use mousehole_ipc::ClientHandle;
use mousehole_proto::ProtoEvent;
use std::{net::SocketAddr, time::Duration};
use webrtc_dtls::crypto::Certificate;

/// A listener on a free local port, with its address and certificate fingerprint.
pub(crate) async fn listener(
    authorized_keys: AuthorizedKeys,
) -> (PeerListener, SocketAddr, String) {
    let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
    let fingerprint = crypto::certificate_fingerprint(&cert);
    let port = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .expect("free port")
        .port();
    let mut listener = PeerListener::new(port, cert, authorized_keys).await;
    assert!(listener.take_bind_error().is_none());
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    (listener, addr, fingerprint)
}

/// A listener and a client connected to it, each authorized by the other.
pub(crate) struct Pair {
    pub(crate) listener: PeerListener,
    /// keys the listener accepts
    pub(crate) listener_keys: AuthorizedKeys,
    pub(crate) conns: ClientConnections,
    pub(crate) clients: ClientManager,
    pub(crate) handle: ClientHandle,
    cert_fingerprint: String,
    client_keys: AuthorizedKeys,
}

impl Pair {
    pub(crate) async fn connect() -> Self {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let listener_keys: AuthorizedKeys = Default::default();
        let cert_fingerprint = crypto::certificate_fingerprint(&cert);
        authorize(&listener_keys, cert_fingerprint.clone());
        let (listener, addr, fingerprint) = listener(listener_keys.clone()).await;

        let client_keys: AuthorizedKeys = Default::default();
        authorize(&client_keys, fingerprint);
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![addr.ip()]);
        clients.set_port(handle, addr.port());
        let conns = ClientConnections::new(
            cert,
            clients.clone(),
            client_keys.clone(),
            channel().0,
            channel().0,
        );
        let mut pair = Self {
            listener,
            listener_keys,
            conns,
            clients,
            handle,
            cert_fingerprint,
            client_keys,
        };
        assert!(matches!(
            pair.conns.send(ProtoEvent::Ping, handle).await,
            Err(ConnectionError::Connecting)
        ));
        pair.serve_until(|p| p.clients.alive(handle) == Some(true))
            .await;
        pair
    }

    /// Connect the same computer to one more listener. Returns it and its client handle.
    pub(crate) async fn add_listener(&mut self) -> (PeerListener, ClientHandle) {
        let cert = self.cert_fingerprint.clone();
        let keys: AuthorizedKeys = Default::default();
        authorize(&keys, cert);
        let (mut listener, addr, fingerprint) = listener(keys).await;
        authorize(&self.client_keys, fingerprint);
        let handle = self.clients.add_client();
        self.clients.set_fix_ips(handle, vec![addr.ip()]);
        self.clients.set_port(handle, addr.port());
        let _ = self.conns.send(ProtoEvent::Ping, handle).await;
        let connected = async {
            while self.clients.alive(handle) != Some(true) {
                tokio::select! {
                    event = listener.next() => {
                        if let Some(ListenEvent::Msg { event: ProtoEvent::Ping, addr }) = event {
                            listener.reply(addr, ProtoEvent::Pong(true)).await;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), connected)
            .await
            .expect("not connected");
        (listener, handle)
    }

    /// Answer pings until `done` returns true.
    pub(crate) async fn serve_until(&mut self, done: impl Fn(&Self) -> bool) {
        let serve = async {
            while !done(self) {
                tokio::select! {
                    event = self.listener.next() => {
                        if let Some(ListenEvent::Msg { event: ProtoEvent::Ping, addr }) = event {
                            self.listener.reply(addr, ProtoEvent::Pong(true)).await;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), serve)
            .await
            .expect("condition not reached");
    }
}

fn authorize(keys: &AuthorizedKeys, fingerprint: String) {
    keys.write().unwrap().insert(fingerprint, "peer".to_owned());
}

/// Makes the messages that one thread sends get lost or arrive late.
pub(crate) mod faults {
    // only the simulation loses messages, and it runs on Linux
    #![cfg_attr(not(target_os = "linux"), allow(dead_code))]

    use crate::connect::ArcConn;
    use mousehole_proto::ProtoEvent;
    use std::{cell::RefCell, sync::Arc, time::Duration};

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Fate {
        Deliver,
        Lose,
        Delay(Duration),
    }

    pub(crate) type Filter = Arc<dyn Fn(&ProtoEvent) -> Fate + Send + Sync>;

    thread_local! {
        static FILTER: RefCell<Option<Filter>> = const { RefCell::new(None) };
    }

    pub(crate) fn install(filter: Filter) {
        FILTER.set(Some(filter));
    }

    /// Returns whether the message was taken care of here, so that the caller must not send it.
    pub(crate) fn take(event: &ProtoEvent, conn: &ArcConn, datagram: &[u8]) -> bool {
        let Some(filter) = FILTER.with_borrow(|f| f.clone()) else {
            return false;
        };
        match filter(event) {
            Fate::Deliver => false,
            Fate::Lose => true,
            Fate::Delay(by) => {
                let (conn, datagram) = (conn.clone(), datagram.to_vec());
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(by).await;
                    let _ = conn.send(&datagram).await;
                });
                true
            }
        }
    }
}
