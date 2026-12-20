//! Splits the datagrams that arrive at one UDP port into a connection for each sender.
//!
//! The listener in `webrtc_util` is not suitable, because it stops for good at the first error of the
//! socket. Windows reports one whenever a datagram could not be delivered, for example a reply to a
//! computer on which Mousehole has just been closed.

use async_trait::async_trait;
use std::{
    any::Any,
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{Mutex as AsyncMutex, mpsc},
    task::AbortHandle,
};
use webrtc_dtls::content::ContentType;
use webrtc_util::{Conn, Error};

use crate::connect::ArcConn;

const MAX_DATAGRAM: usize = 8192;

/// New peers that wait to be accepted. Further ones are ignored and have to try again.
const ACCEPT_BACKLOG: usize = 128;

/// Datagrams that wait to be read from one connection. Further ones are lost, as can happen to any
/// UDP datagram on its way.
const PEER_BACKLOG: usize = 1024;

/// Handshake data accepted from one peer, in bytes. A handshake needs about 2 KB, and a few times as
/// much if datagrams are lost and repeated.
///
/// `webrtc_dtls` stores the parts of messages and searches them recursively, before it knows who
/// sends them. Without a limit, any device on the network could make it run out of stack.
const MAX_HANDSHAKE_DATA: usize = 16 * 1024;

pub(crate) struct UdpListener {
    new_peers: mpsc::Receiver<PeerConn>,
    _reader: Arc<Reader>,
}

impl UdpListener {
    pub(crate) async fn bind(port: u16) -> io::Result<Self> {
        Self::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await?)
    }

    fn new(socket: UdpSocket) -> io::Result<Self> {
        let local_addr = socket.local_addr()?;
        let socket = Arc::new(socket);
        let peers = Peers::default();
        let (new_peers_tx, new_peers) = mpsc::channel(ACCEPT_BACKLOG);
        // The task needs a handle to itself for the connections it creates. It must not keep
        // itself alive with it, so it only gets a weak one.
        let reader = Arc::new_cyclic(|reader| {
            let demux = Demux {
                socket,
                local_addr,
                peers,
                new_peers: new_peers_tx,
                reader: reader.clone(),
                next_id: 0,
            };
            Reader(tokio::spawn(demux.run()).abort_handle())
        });
        Ok(Self {
            new_peers,
            _reader: reader,
        })
    }

    /// Wait for a datagram from a new peer. The connection that is returned starts with it.
    pub(crate) async fn accept(&mut self) -> (ArcConn, SocketAddr) {
        match self.new_peers.recv().await {
            Some(conn) => {
                let addr = conn.addr;
                (Arc::new(conn), addr)
            }
            // the task only ends if it panics
            None => std::future::pending().await,
        }
    }
}

/// Ends the reading task when the listener and all its connections are gone. Connections continue
/// after the listener was dropped, so that changing the port does not interrupt them.
struct Reader(AbortHandle);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The open connections.
type Peers = Arc<Mutex<HashMap<SocketAddr, Peer>>>;

struct Peer {
    /// tells the connection from an earlier one with the same address
    id: u64,
    incoming: mpsc::Sender<Vec<u8>>,
    handshake_data: usize,
}

struct Demux {
    socket: Arc<UdpSocket>,
    local_addr: SocketAddr,
    peers: Peers,
    new_peers: mpsc::Sender<PeerConn>,
    reader: std::sync::Weak<Reader>,
    next_id: u64,
}

impl Demux {
    async fn run(mut self) {
        let mut buf = [0u8; MAX_DATAGRAM];
        loop {
            match self.socket.recv_from(&mut buf).await {
                Ok((len, addr)) => self.dispatch(&buf[..len], addr),
                // concerns a datagram sent earlier, see the top of this file
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                Err(e) => {
                    log::warn!("receiving input failed: {e}");
                    // the error may persist, and repeating it must not use all processor time
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn dispatch(&mut self, datagram: &[u8], addr: SocketAddr) {
        let mut peers = self.peers.lock().expect("lock");
        if let Some(peer) = peers.get_mut(&addr) {
            let handshake_data = handshake_data(datagram);
            peer.handshake_data += handshake_data;
            // input still has to arrive if someone else sends handshakes with the peer's address
            if handshake_data == 0 || peer.handshake_data <= MAX_HANDSHAKE_DATA {
                let _ = peer.incoming.try_send(datagram.to_vec());
            }
            return;
        }
        // A new peer starts with a handshake. Anything else is left over from an old connection.
        if datagram.first() != Some(&(ContentType::Handshake as u8)) {
            return;
        }
        let handshake_data = handshake_data(datagram);
        let Some(reader) = self.reader.upgrade() else {
            return;
        };
        let (tx, incoming) = mpsc::channel(PEER_BACKLOG);
        let _ = tx.try_send(datagram.to_vec());
        let id = self.next_id;
        self.next_id += 1;
        let conn = PeerConn {
            id,
            addr,
            local_addr: self.local_addr,
            socket: self.socket.clone(),
            incoming: AsyncMutex::new(incoming),
            peers: self.peers.clone(),
            _reader: reader,
        };
        let peer = Peer {
            id,
            incoming: tx,
            handshake_data,
        };
        peers.insert(addr, peer);
        drop(peers); // a connection that is refused here removes itself
        let _ = self.new_peers.try_send(conn);
    }
}

/// The size of the handshake records in a datagram. It can contain several records, each with a header
/// of 13 bytes that starts with the type and ends with the length of the rest.
fn handshake_data(mut datagram: &[u8]) -> usize {
    const HEADER: usize = 13;
    let mut size = 0;
    while datagram.len() >= HEADER {
        let length = u16::from_be_bytes([datagram[11], datagram[12]]) as usize;
        let record = datagram.len().min(HEADER + length);
        if datagram[0] == ContentType::Handshake as u8 {
            size += record;
        }
        datagram = &datagram[record..];
    }
    size
}

/// The connection to one peer.
struct PeerConn {
    id: u64,
    addr: SocketAddr,
    local_addr: SocketAddr,
    socket: Arc<UdpSocket>,
    incoming: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
    peers: Peers,
    _reader: Arc<Reader>,
}

impl PeerConn {
    fn remove(&self) {
        let mut peers = self.peers.lock().expect("lock");
        if peers.get(&self.addr).is_some_and(|peer| peer.id == self.id) {
            peers.remove(&self.addr);
        }
    }
}

impl Drop for PeerConn {
    fn drop(&mut self) {
        self.remove();
    }
}

#[async_trait]
impl Conn for PeerConn {
    async fn connect(&self, _addr: SocketAddr) -> Result<(), Error> {
        Err(Error::Other("already connected".into()))
    }

    async fn recv(&self, buf: &mut [u8]) -> Result<usize, Error> {
        let datagram = self.incoming.lock().await.recv().await;
        let datagram = datagram.ok_or(Error::ErrBufferClosed)?;
        let len = datagram.len().min(buf.len());
        buf[..len].copy_from_slice(&datagram[..len]);
        Ok(len)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), Error> {
        Ok((self.recv(buf).await?, self.addr))
    }

    async fn send(&self, buf: &[u8]) -> Result<usize, Error> {
        Ok(self.socket.send_to(buf, self.addr).await?)
    }

    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> Result<usize, Error> {
        self.send(buf).await
    }

    fn local_addr(&self) -> Result<SocketAddr, Error> {
        Ok(self.local_addr)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.addr)
    }

    async fn close(&self) -> Result<(), Error> {
        self.remove();
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const HELLO: [u8; 2] = [ContentType::Handshake as u8, 1];

    async fn local_socket() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
    }

    async fn listener() -> (UdpListener, SocketAddr) {
        let socket = local_socket().await;
        let addr = socket.local_addr().unwrap();
        (UdpListener::new(socket).unwrap(), addr)
    }

    async fn accept(listener: &mut UdpListener) -> ArcConn {
        let accepted = timeout(Duration::from_secs(2), listener.accept()).await;
        accepted.expect("no new peer").0
    }

    async fn recv(conn: &ArcConn) -> Result<Vec<u8>, Error> {
        let mut buf = [0; 16];
        let len = timeout(Duration::from_secs(2), conn.recv(&mut buf))
            .await
            .expect("nothing received")?;
        Ok(buf[..len].to_vec())
    }

    #[tokio::test]
    async fn datagrams_reach_the_connection_of_their_sender() {
        let (mut listener, addr) = listener().await;
        let (a, b) = (local_socket().await, local_socket().await);
        b.send_to(b"no handshake", addr).await.unwrap();
        a.send_to(&HELLO, addr).await.unwrap();
        let conn_a = accept(&mut listener).await;
        assert_eq!(conn_a.remote_addr(), Some(a.local_addr().unwrap()));
        b.send_to(&HELLO, addr).await.unwrap();
        let conn_b = accept(&mut listener).await;

        b.send_to(b"b", addr).await.unwrap();
        a.send_to(b"a", addr).await.unwrap();
        assert_eq!(recv(&conn_a).await.unwrap(), HELLO);
        assert_eq!(recv(&conn_a).await.unwrap(), b"a");
        assert_eq!(recv(&conn_b).await.unwrap(), HELLO);
        assert_eq!(recv(&conn_b).await.unwrap(), b"b");

        conn_a.send(b"reply").await.unwrap();
        let mut buf = [0; 16];
        assert_eq!(a.recv(&mut buf).await.unwrap(), 5);
    }

    /// On Windows, the reply to the closed socket makes the next receive fail.
    #[tokio::test]
    async fn a_reply_to_a_closed_program_does_not_stop_the_listener() {
        let (mut listener, addr) = listener().await;
        let first = local_socket().await;
        first.send_to(&HELLO, addr).await.unwrap();
        let conn = accept(&mut listener).await;
        drop(first);
        conn.send(b"reply").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let second = local_socket().await;
        second.send_to(&HELLO, addr).await.unwrap();
        accept(&mut listener).await;
    }

    #[tokio::test]
    async fn a_peer_can_connect_again_after_its_connection_was_closed() {
        let (mut listener, addr) = listener().await;
        let peer = local_socket().await;
        peer.send_to(&HELLO, addr).await.unwrap();
        let old = accept(&mut listener).await;
        old.close().await.unwrap();
        assert_eq!(recv(&old).await.unwrap(), HELLO);
        assert!(recv(&old).await.is_err());

        peer.send_to(&HELLO, addr).await.unwrap();
        let new = accept(&mut listener).await;
        drop(old); // must not remove the new connection
        peer.send_to(b"new", addr).await.unwrap();
        assert_eq!(recv(&new).await.unwrap(), HELLO);
        assert_eq!(recv(&new).await.unwrap(), b"new");
    }

    fn record(content_type: ContentType, length: u16) -> Vec<u8> {
        let mut record = vec![0; 13 + length as usize];
        record[0] = content_type as u8;
        record[11..13].copy_from_slice(&length.to_be_bytes());
        record
    }

    #[test]
    fn handshake_records_are_found_behind_others() {
        let mut datagram = record(ContentType::ApplicationData, 100);
        datagram.extend(record(ContentType::Handshake, 20));
        datagram.extend(record(ContentType::Handshake, 0));
        assert_eq!(handshake_data(&datagram), 13 + 20 + 13);
        assert_eq!(handshake_data(&HELLO), 0);
    }

    #[tokio::test]
    async fn handshake_data_is_limited_but_input_is_not() {
        let (mut listener, addr) = listener().await;
        let peer = local_socket().await;
        let (handshake, input) = (
            record(ContentType::Handshake, 1000),
            record(ContentType::ApplicationData, 1000),
        );
        peer.send_to(&handshake, addr).await.unwrap();
        let conn = accept(&mut listener).await;
        let mut buf = [0; 2000];
        let mut received = 0;
        for _ in 0..100 {
            peer.send_to(&handshake, addr).await.unwrap();
            peer.send_to(&input, addr).await.unwrap();
            // the input always arrives, so all handshake data sent before has been handled
            loop {
                let datagram = timeout(Duration::from_secs(2), conn.recv(&mut buf)).await;
                datagram.expect("input was dropped").unwrap();
                if buf[0] != ContentType::Handshake as u8 {
                    break;
                }
                received += 1;
            }
        }
        assert_eq!(received, MAX_HANDSHAKE_DATA / handshake.len());
    }

    #[tokio::test]
    async fn connections_outlive_the_listener() {
        let (mut listener, addr) = listener().await;
        let peer = local_socket().await;
        peer.send_to(&HELLO, addr).await.unwrap();
        let conn = accept(&mut listener).await;
        drop(listener);
        peer.send_to(b"still here", addr).await.unwrap();
        assert_eq!(recv(&conn).await.unwrap(), HELLO);
        assert_eq!(recv(&conn).await.unwrap(), b"still here");

        drop(conn);
        tokio::time::sleep(Duration::from_millis(50)).await;
        // the port is free again, so the socket is closed
        UdpSocket::bind(addr).await.unwrap();
    }
}
