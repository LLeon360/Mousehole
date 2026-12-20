//! Incoming connections: from the computers that control this one.

use futures::{Stream, StreamExt};
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_proto::{MAX_EVENT_SIZE, ProtoEvent};
use rustls::pki_types::CertificateDer;
use std::{
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::Mutex as AsyncMutex,
    task::{JoinHandle, JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{ClientAuthType::RequireAnyClientCert, Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};

use crate::{
    connect::{ArcConn, AuthorizedKeys, receive_event},
    crypto,
    udp_listener::UdpListener,
};

/// A handshake that takes longer is abandoned. `webrtc_dtls` has no limit of its own, see
/// <https://github.com/webrtc-rs/webrtc/issues/614>.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Handshakes that may run at the same time. Any device on the network can start one, so there has
/// to be a limit. Further computers have to wait until one is finished.
const MAX_HANDSHAKES: usize = 64;

#[derive(Error, Debug)]
pub enum ListenerCreationError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    WebrtcDtls(#[from] webrtc_dtls::Error),
}

type Connections = Rc<AsyncMutex<Vec<(SocketAddr, ArcConn)>>>;

pub(crate) enum ListenEvent {
    Msg {
        event: ProtoEvent,
        addr: SocketAddr,
    },
    Accept {
        addr: SocketAddr,
        fingerprint: String,
    },
    Rejected {
        fingerprint: String,
    },
    /// An accepted connection has ended. A peer that just disappears does not cause this.
    Closed {
        addr: SocketAddr,
    },
}

pub(crate) struct PeerListener {
    listen_rx: Receiver<ListenEvent>,
    listen_tx: Sender<ListenEvent>,
    listen_task: JoinHandle<()>,
    conns: Connections,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
}

pub(crate) type VerifyPeerCertificateFn = Arc<
    dyn (Fn(&[Vec<u8>], &[CertificateDer<'static>]) -> Result<(), webrtc_dtls::Error>)
        + Send
        + Sync,
>;

impl PeerListener {
    pub(crate) async fn new(
        port: u16,
        cert: Certificate,
        authorized_keys: AuthorizedKeys,
    ) -> Result<Self, ListenerCreationError> {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, mut request_port_change_rx) = channel();
        let (port_changed_tx, port_changed) = channel();
        let conns = Connections::default();

        let mut listener = UdpListener::bind(port).await?;
        let acceptor = Acceptor {
            cert,
            authorized_keys,
            conns: conns.clone(),
            events: listen_tx.clone(),
        };
        let listen_task = spawn_local(async move {
            let mut handshakes = JoinSet::new();
            loop {
                tokio::select! {
                    // Only the first datagram is waited for here. The handshake runs on its own, so
                    // that a device which does not finish it cannot keep others from connecting.
                    (conn, addr) = listener.accept(), if handshakes.len() < MAX_HANDSHAKES => {
                        handshakes.spawn_local(acceptor.clone().accept(conn, addr));
                    }
                    Some(_) = handshakes.join_next() => {}
                    port = request_port_change_rx.recv() => {
                        let port = port.expect("channel closed");
                        match UdpListener::bind(port).await {
                            Ok(new_listener) => {
                                listener = new_listener;
                                port_changed_tx.send(Ok(port)).expect("channel closed");
                            }
                            Err(e) => {
                                log::warn!("unable to change port: {e}");
                                port_changed_tx.send(Err(e.into())).expect("channel closed");
                            }
                        };
                    },
                };
            }
        });

        Ok(Self {
            conns,
            listen_rx,
            listen_tx,
            listen_task,
            port_changed,
            request_port_change,
        })
    }

    pub(crate) fn request_port_change(&mut self, port: u16) {
        self.request_port_change.send(port).expect("channel closed");
    }

    pub(crate) async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        self.port_changed.recv().await.expect("channel closed")
    }

    pub(crate) async fn terminate(&mut self) {
        self.listen_task.abort();
        let conns = self.conns.lock().await;
        for (_, conn) in conns.iter() {
            let _ = conn.close().await;
        }
        self.listen_tx.close();
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conns = self.conns.lock().await;
        for (a, conn) in conns.iter() {
            if *a == addr {
                let _ = conn.send(&buf[..len]).await;
            }
        }
    }

    pub(crate) async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        let conns = self.conns.lock().await;
        let (_, conn) = conns.iter().find(|(a, _)| *a == addr)?;
        crypto::peer_fingerprint(conn).await
    }
}

impl Stream for PeerListener {
    type Item = ListenEvent;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.listen_rx.poll_next_unpin(cx)
    }
}

/// Does the handshake with new peers, and starts reading from those that are authorized.
#[derive(Clone)]
struct Acceptor {
    cert: Certificate,
    authorized_keys: AuthorizedKeys,
    conns: Connections,
    events: Sender<ListenEvent>,
}

impl Acceptor {
    async fn accept(self, conn: ArcConn, addr: SocketAddr) {
        // the fingerprint of a certificate that is not authorized
        let rejected = Arc::new(OnceLock::new());
        let verify_peer_certificate: VerifyPeerCertificateFn = {
            let authorized_keys = self.authorized_keys.clone();
            let rejected = rejected.clone();
            Arc::new(move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
                let cert = certs.first().ok_or(webrtc_dtls::Error::ErrNoCertificates)?;
                let fingerprint = crypto::generate_fingerprint(cert);
                if is_authorized(&authorized_keys, &fingerprint) {
                    Ok(())
                } else {
                    let _ = rejected.set(fingerprint);
                    Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
                }
            })
        };
        let config = Config {
            certificates: vec![self.cert],
            extended_master_secret: ExtendedMasterSecretType::Require,
            client_auth: RequireAnyClientCert,
            verify_peer_certificate: Some(verify_peer_certificate),
            ..Default::default()
        };
        let handshake = DTLSConn::new(conn.clone(), config, false, None);
        let conn: ArcConn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
            Ok(Ok(conn)) => Arc::new(conn),
            Ok(Err(e)) => {
                let _ = conn.close().await;
                match rejected.get() {
                    Some(fingerprint) => {
                        let fingerprint = fingerprint.clone();
                        let _ = self.events.send(ListenEvent::Rejected { fingerprint });
                    }
                    None => log::warn!("{addr}: handshake failed: {e}"),
                }
                return;
            }
            Err(_) => {
                // without this the next attempt from the same address would be ignored
                let _ = conn.close().await;
                return log::info!("{addr} did not complete the handshake");
            }
        };
        let Some(fingerprint) = crypto::peer_fingerprint(&conn).await else {
            return log::warn!("{addr} has no certificate");
        };
        log::info!("dtls client connected, ip: {addr}");
        self.conns.lock().await.push((addr, conn.clone()));
        let accepted = ListenEvent::Accept {
            addr,
            fingerprint: fingerprint.clone(),
        };
        if self.events.send(accepted).is_err() {
            return; // the listener was terminated
        }
        let authorized_keys = self.authorized_keys;
        let is_authorized = move || is_authorized(&authorized_keys, &fingerprint);
        spawn_local(read_loop(
            self.conns,
            addr,
            conn,
            is_authorized,
            self.events,
        ));
    }
}

fn is_authorized(authorized_keys: &AuthorizedKeys, fingerprint: &str) -> bool {
    authorized_keys
        .read()
        .expect("lock")
        .contains_key(fingerprint)
}

async fn read_loop(
    conns: Connections,
    addr: SocketAddr,
    conn: ArcConn,
    is_authorized: impl Fn() -> bool,
    events: Sender<ListenEvent>,
) {
    while let Ok(event) = receive_event(&conn).await {
        if !is_authorized() {
            log::info!("{addr} is no longer authorized, closing its connection");
            let _ = conn.close().await;
            break;
        }
        match event {
            Ok(event) => {
                if events.send(ListenEvent::Msg { event, addr }).is_err() {
                    break; // the listener was terminated
                }
            }
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::info!("dtls client disconnected {addr:?}");
    conns.lock().await.retain(|(_, c)| !Arc::ptr_eq(c, &conn));
    let _ = events.send(ListenEvent::Closed { addr });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Pair, listener};
    use tokio::net::UdpSocket;

    /// Anyone on the network can begin a handshake and not finish it.
    #[tokio::test]
    async fn unfinished_handshakes_do_not_block_others() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut listener, addr, _) = listener(Default::default()).await;
                // the header of a handshake record without contents
                let record = [22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                let mut sockets = vec![];
                for _ in 0..5 {
                    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                    socket.send_to(&record, addr).await.unwrap();
                    sockets.push(socket);
                }
                let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
                crate::connect::spawn_pairing_probe(cert, vec![addr.ip()], addr.port());
                let event = tokio::time::timeout(Duration::from_secs(2), listener.next());
                let event = event.await.expect("the handshake was blocked");
                assert!(matches!(event, Some(ListenEvent::Rejected { .. })));
            })
            .await;
    }

    #[tokio::test]
    async fn long_and_unknown_messages_are_skipped() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let conn = pair.listener.conns.lock().await[0].1.clone();
                let peer = pair.conns.connection(pair.handle).await;
                for conn in [&conn, &peer] {
                    conn.send(&[0xff; 1000]).await.expect("send");
                    conn.send(&[0xff]).await.expect("send");
                }
                // long enough for several pings
                let until = tokio::time::Instant::now() + Duration::from_secs(1);
                pair.serve_until(|_| tokio::time::Instant::now() > until)
                    .await;
                assert_eq!(pair.clients.alive(pair.handle), Some(true));
                assert_eq!(pair.listener.conns.lock().await.len(), 1);
            })
            .await;
    }
}
