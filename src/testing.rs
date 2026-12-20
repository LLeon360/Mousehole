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
}

impl Pair {
    pub(crate) async fn connect() -> Self {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let listener_keys: AuthorizedKeys = Default::default();
        authorize(&listener_keys, crypto::certificate_fingerprint(&cert));
        let (listener, addr, fingerprint) = listener(listener_keys.clone()).await;

        let client_keys: AuthorizedKeys = Default::default();
        authorize(&client_keys, fingerprint);
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![addr.ip()]);
        clients.set_port(handle, addr.port());
        let conns =
            ClientConnections::new(cert, clients.clone(), client_keys, channel().0, channel().0);
        let mut pair = Self {
            listener,
            listener_keys,
            conns,
            clients,
            handle,
        };
        assert!(matches!(
            pair.conns.send(ProtoEvent::Ping, handle).await,
            Err(ConnectionError::Connecting)
        ));
        pair.serve_until(|p| p.clients.alive(handle) == Some(true))
            .await;
        pair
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
