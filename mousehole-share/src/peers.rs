//! The live connections, at most one per peer.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::{JoinSet, spawn_local};

use crate::channel::Connection;
use crate::protocol::{self, DataMsg, EdgePosition, FrameError};

/// Two computers that dial each other at the same time get two connections. For this long after
/// the first one, a second one may replace it. Later ones are dropped, so that repeated dials do
/// not keep replacing a working connection.
const DEDUP_GRACE: Duration = Duration::from_millis(750);

/// A peer is considered gone if nothing arrives for this long. It is pinged on every poll tick, so
/// a live one answers several times within this period.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(6);

/// Messages that may wait to be written to one peer. File chunks (32 of 64 KiB, so 2 MiB) have
/// their own queue, so that clipboard and control messages can overtake them.
const PEER_QUEUE_BOUND: usize = 32;
const CONTROL_QUEUE_BOUND: usize = 8;

/// Received messages that may wait for the event loop. When it is busy, readers stop reading and
/// the peers are throttled.
const INBOUND_QUEUE_BOUND: usize = 16;

/// Messages are shared, so that sending an image to several peers does not copy it.
pub type MessageQueue = mpsc::Sender<Arc<DataMsg>>;

/// A message from a peer, or the end of a connection.
pub struct Inbound {
    pub fingerprint: String,
    pub connection: u64,
    /// `None` when the connection was closed
    pub msg: Option<DataMsg>,
}

pub struct Peers {
    our_fingerprint: String,
    by_fingerprint: HashMap<String, Peer>,
    next_connection: u64,
    inbound_tx: mpsc::Sender<Inbound>,
}

struct Peer {
    tasks: ConnectionTasks,
    /// The connection that this one replaced. It keeps running to deliver what was already queued.
    replaced: Option<ConnectionTasks>,
    /// clipboard and control messages
    control: MessageQueue,
    /// file transfers
    bulk: MessageQueue,
    /// whether we dialed this connection
    dialed: bool,
    /// the address that reaches this peer, if we ever dialed it
    dial_addr: Option<SocketAddr>,
    remote_ip: IpAddr,
    since: Instant,
    last_seen: Instant,
    heartbeat: bool,
}

/// The reader and the writer of one connection. Dropping this stops them and closes the socket.
struct ConnectionTasks {
    id: u64,
    _tasks: JoinSet<()>,
}

impl Peers {
    pub fn new(our_fingerprint: String) -> (Self, mpsc::Receiver<Inbound>) {
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE_BOUND);
        let peers = Self {
            our_fingerprint,
            by_fingerprint: HashMap::new(),
            next_connection: 0,
            inbound_tx,
        };
        (peers, inbound_rx)
    }

    pub fn is_empty(&self) -> bool {
        self.by_fingerprint.is_empty()
    }

    /// Whether `addr` belongs to a connected peer, also if that peer dialed us.
    pub fn is_connected_to(&self, addr: SocketAddr) -> bool {
        self.by_fingerprint
            .values()
            .any(|p| p.dial_addr == Some(addr) || p.remote_ip == addr.ip())
    }

    /// The address this peer was dialed at, if it ever was.
    pub fn dial_addr(&self, fingerprint: &str) -> Option<SocketAddr> {
        self.by_fingerprint.get(fingerprint)?.dial_addr
    }

    /// Start using a new connection. Returns false if the peer already has one that should be
    /// kept; `conn` is closed in that case.
    pub fn register(&mut self, conn: Connection, dialed: bool, now: Instant) -> bool {
        let fingerprint = conn.fingerprint;
        let dial_addr = dialed.then_some(conn.peer);
        let mut existing = self.by_fingerprint.remove(&fingerprint);

        if let Some(peer) = &mut existing {
            let settled = now.duration_since(peer.since) >= DEDUP_GRACE;
            let ours = &self.our_fingerprint;
            if settled || keep_existing(ours, &fingerprint, dialed, peer.dialed) {
                log::debug!("dropping duplicate data connection to {fingerprint}");
                // remember the address, or it would be dialed again although the peer is connected
                peer.dial_addr = peer.dial_addr.or(dial_addr);
                self.by_fingerprint
                    .extend(existing.map(|p| (fingerprint, p)));
                return false;
            }
            log::debug!("replacing data connection to {fingerprint}");
        }

        let (control, control_rx) = mpsc::channel(CONTROL_QUEUE_BOUND);
        let (bulk, bulk_rx) = mpsc::channel(PEER_QUEUE_BOUND);
        let id = self.next_connection;
        self.next_connection += 1;
        let mut tasks = JoinSet::new();
        tasks.spawn_local(write_messages(conn.write, control_rx, bulk_rx));
        tasks.spawn_local(read_messages(
            conn.read,
            fingerprint.clone(),
            id,
            self.inbound_tx.clone(),
        ));
        let peer = Peer {
            tasks: ConnectionTasks { id, _tasks: tasks },
            replaced: existing.map(|p| p.tasks),
            control,
            bulk,
            dialed,
            dial_addr,
            remote_ip: conn.peer.ip(),
            since: now,
            last_seen: now,
            heartbeat: conn.heartbeat,
        };
        self.by_fingerprint.insert(fingerprint, peer);
        true
    }

    /// Close the connection to a peer at once. Returns whether there was one.
    pub fn remove(&mut self, fingerprint: &str) -> bool {
        self.by_fingerprint.remove(fingerprint).is_some()
    }

    /// Whether `connection` is the one in use for this peer.
    pub fn is_current(&self, fingerprint: &str, connection: u64) -> bool {
        self.by_fingerprint
            .get(fingerprint)
            .is_some_and(|p| p.tasks.id == connection)
    }

    /// Note that a message arrived. Returns false if it must be ignored, because it was still
    /// queued when its connection was removed.
    pub fn message_received(&mut self, fingerprint: &str, connection: u64, now: Instant) -> bool {
        let Some(peer) = self.by_fingerprint.get_mut(fingerprint) else {
            return false;
        };
        if peer.tasks.id == connection {
            peer.last_seen = now;
            return true;
        }
        peer.replaced.as_ref().is_some_and(|r| r.id == connection)
    }

    /// Ask peers for a sign of life. Those that do not support it are only noticed to be gone when
    /// the connection closes.
    pub fn ping(&self) {
        let ping = Arc::new(DataMsg::Ping);
        for peer in self.by_fingerprint.values().filter(|p| p.heartbeat) {
            let _ = peer.control.try_send(ping.clone());
        }
    }

    pub fn timed_out(&self, now: Instant) -> Vec<String> {
        self.by_fingerprint
            .iter()
            .filter(|(_, p)| p.heartbeat && now.duration_since(p.last_seen) > HEARTBEAT_TIMEOUT)
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect()
    }

    pub fn send_pong(&self, fingerprint: &str) {
        if let Some(peer) = self.by_fingerprint.get(fingerprint) {
            let _ = peer.control.try_send(Arc::new(DataMsg::Pong));
        }
    }

    /// Returns false if the connection turned out to be broken.
    pub fn send_position(&self, fingerprint: &str, position: EdgePosition) -> bool {
        let Some(peer) = self.by_fingerprint.get(fingerprint) else {
            log::debug!("reciprocal-position: peer {fingerprint} not connected");
            return true;
        };
        let msg = Arc::new(DataMsg::ReciprocalPosition(position));
        peer.try_send(fingerprint, msg)
    }

    /// Send clipboard content to all peers and return those whose connection turned out to be
    /// broken. A peer whose queue is full misses the message.
    pub fn broadcast(&self, msg: DataMsg) -> Vec<String> {
        let msg = Arc::new(msg);
        self.by_fingerprint
            .iter()
            .filter(|(fingerprint, peer)| !peer.try_send(fingerprint, msg.clone()))
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect()
    }

    /// Ask all peers to lock. Nothing would repeat this message if it were dropped because of a
    /// full queue, so it waits for space.
    pub fn lock_all(&self) {
        if self.is_empty() {
            log::warn!("lock-all: no connected peer to notify");
            return;
        }
        log::info!("lock-all: notifying {} peer(s)", self.by_fingerprint.len());
        let msg = Arc::new(DataMsg::LockAll);
        for peer in self.by_fingerprint.values() {
            let queue = peer.control.clone();
            let msg = msg.clone();
            spawn_local(async move {
                let _ = queue.send(msg).await;
            });
        }
    }

    /// The queue for file transfers to one peer.
    pub fn file_queue(&self, fingerprint: &str) -> Option<MessageQueue> {
        self.by_fingerprint.get(fingerprint).map(|p| p.bulk.clone())
    }

    /// The queues for file transfers to all peers.
    pub fn file_queues(&self) -> Vec<MessageQueue> {
        self.by_fingerprint
            .values()
            .map(|p| p.bulk.clone())
            .collect()
    }
}

impl Peer {
    /// Returns false if the writer has stopped, which means that the connection is broken.
    fn try_send(&self, fingerprint: &str, msg: Arc<DataMsg>) -> bool {
        match self.control.try_send(msg) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                log::debug!("peer {fingerprint} is not keeping up; dropping a message");
                true
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }
}

/// Which of two simultaneous connections to keep. Both computers decide this on their own and must
/// agree, or each would close the one that the other keeps. They keep the one that was dialed by
/// the computer with the smaller fingerprint.
fn keep_existing(ours: &str, theirs: &str, new_dialed: bool, existing_dialed: bool) -> bool {
    let preferred = ours < theirs;
    existing_dialed == preferred || new_dialed != preferred
}

/// Write queued messages until both queues are closed, control messages first.
async fn write_messages(
    mut write: impl AsyncWrite + Unpin,
    mut control: mpsc::Receiver<Arc<DataMsg>>,
    mut bulk: mpsc::Receiver<Arc<DataMsg>>,
) {
    loop {
        let msg = tokio::select! {
            biased;
            Some(msg) = control.recv() => msg,
            Some(msg) = bulk.recv() => msg,
            else => break,
        };
        match protocol::write_frame(&mut write, &msg).await {
            Ok(()) => {}
            Err(FrameError::Io(e)) => {
                log::debug!("sending on a data connection failed: {e}");
                return;
            }
            // nothing has been written, so the connection is still usable
            Err(e) => log::warn!("not sending a message: {e}"),
        }
    }
    // The connection was replaced. The peer may not have registered the new one yet, and would
    // report a disconnect if this one closed first.
    tokio::time::sleep(DEDUP_GRACE).await;
    let _ = write.shutdown().await;
}

async fn read_messages(
    mut read: impl AsyncRead + Unpin,
    fingerprint: String,
    connection: u64,
    inbound: mpsc::Sender<Inbound>,
) {
    loop {
        let msg = match protocol::read_frame(&mut read).await {
            Ok(msg) => Some(msg),
            Err(e @ FrameError::Codec(_)) => {
                log::warn!("skipping a message from {fingerprint}, maybe from a newer build: {e}");
                continue;
            }
            Err(e) => {
                log::debug!("data connection to {fingerprint} closed: {e}");
                None
            }
        };
        let closed = msg.is_none();
        let message = Inbound {
            fingerprint: fingerprint.clone(),
            connection,
            msg,
        };
        if inbound.send(message).await.is_err() || closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::duplex_connection;
    use std::future::Future;
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio::task::LocalSet;

    const OURS: &str = "bbbb";
    const PEER: &str = "aaaa";

    async fn run(test: impl Future<Output = ()>) {
        LocalSet::new().run_until(test).await;
    }

    async fn read(remote: &mut DuplexStream) -> Option<DataMsg> {
        protocol::read_frame(remote).await.ok()
    }

    fn text(text: &str) -> DataMsg {
        DataMsg::ClipboardText(text.into())
    }

    #[test]
    fn both_computers_keep_the_same_connection() {
        let (small, big) = ("aaaa", "bbbb");
        // The connection dialed by `small` is the one to keep. For `big` it is an accepted one.
        assert!(!keep_existing(small, big, true, false));
        assert!(keep_existing(small, big, false, true));
        assert!(!keep_existing(big, small, false, true));
        assert!(keep_existing(big, small, true, false));
    }

    #[tokio::test]
    async fn preferred_connection_replaces_only_a_recent_one() {
        run(async {
            for (age, replaced) in [(Duration::ZERO, true), (DEDUP_GRACE, false)] {
                let (mut peers, _inbound) = Peers::new(OURS.into());
                let now = Instant::now();
                let (dialed, _remote) = duplex_connection(PEER);
                let (accepted, _remote) = duplex_connection(PEER);
                assert!(peers.register(dialed, true, now));
                assert_eq!(peers.register(accepted, false, now + age), replaced);
            }
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn replaced_connection_delivers_its_queue_and_closes() {
        run(async {
            let (mut peers, mut inbound) = Peers::new(OURS.into());
            let now = Instant::now();
            let (dialed, mut old) = duplex_connection(PEER);
            let (accepted, mut new) = duplex_connection(PEER);
            peers.register(dialed, true, now);
            peers.broadcast(text("queued"));
            peers.register(accepted, false, now);
            peers.broadcast(text("later"));

            protocol::write_frame(&mut old, &text("in flight"))
                .await
                .unwrap();
            let msg = inbound.recv().await.unwrap();
            assert!(peers.message_received(PEER, msg.connection, now));

            assert_eq!(read(&mut old).await, Some(text("queued")));
            assert_eq!(read(&mut old).await, None);
            assert_eq!(read(&mut new).await, Some(text("later")));
        })
        .await;
    }

    #[tokio::test]
    async fn removed_peer_is_cut_off() {
        run(async {
            let (mut peers, mut inbound) = Peers::new(OURS.into());
            let now = Instant::now();
            let (conn, mut remote) = duplex_connection(PEER);
            peers.register(conn, true, now);
            // a file transfer in progress holds a queue of its own
            let file_queue = peers.file_queue(PEER).unwrap();
            protocol::write_frame(&mut remote, &DataMsg::LockAll)
                .await
                .unwrap();
            let queued = inbound.recv().await.unwrap();

            assert!(peers.remove(PEER));

            assert!(!peers.message_received(PEER, queued.connection, now));
            assert_eq!(read(&mut remote).await, None);
            assert!(file_queue.send(Arc::new(DataMsg::Ping)).await.is_err());
            assert!(!peers.remove(PEER));
        })
        .await;
    }

    #[tokio::test]
    async fn control_messages_overtake_file_chunks() {
        let (bulk, bulk_rx) = mpsc::channel(8);
        let (control, control_rx) = mpsc::channel(8);
        let chunk = |index| DataMsg::FileChunk {
            batch: 0,
            index,
            bytes: vec![],
        };
        bulk.send(Arc::new(chunk(0))).await.unwrap();
        bulk.send(Arc::new(chunk(1))).await.unwrap();
        control.send(Arc::new(DataMsg::Ping)).await.unwrap();
        let (local, mut remote) = tokio::io::duplex(1024);

        let received = async {
            let mut received = Vec::new();
            for _ in 0..3 {
                received.extend(read(&mut remote).await);
            }
            received
        };
        let received = tokio::select! {
            received = received => received,
            _ = write_messages(local, control_rx, bulk_rx) => panic!("writer stopped"),
        };
        assert_eq!(received, [DataMsg::Ping, chunk(0), chunk(1)]);
    }

    #[tokio::test]
    async fn oversized_message_does_not_break_the_connection() {
        run(async {
            let (mut peers, _inbound) = Peers::new(OURS.into());
            let (conn, mut remote) = duplex_connection(PEER);
            peers.register(conn, true, Instant::now());
            peers.broadcast(text(&"x".repeat(protocol::MAX_FRAME_SIZE as usize)));
            peers.broadcast(text("next"));
            assert_eq!(read(&mut remote).await, Some(text("next")));
        })
        .await;
    }

    #[tokio::test]
    async fn reading_pauses_while_the_event_loop_is_busy() {
        run(async {
            let (mut peers, mut inbound) = Peers::new(OURS.into());
            let (conn, mut remote) = duplex_connection(PEER);
            peers.register(conn, true, Instant::now());
            // a Ping is 8 bytes; this is far more than the queue and the stream can hold
            let sent = async {
                loop {
                    protocol::write_frame(&mut remote, &DataMsg::Ping)
                        .await
                        .unwrap();
                }
            };
            let stalled = tokio::time::timeout(Duration::from_millis(200), sent).await;
            assert!(stalled.is_err());
            assert_eq!(inbound.len(), INBOUND_QUEUE_BOUND);
            assert!(inbound.recv().await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn only_silent_peers_with_heartbeat_time_out() {
        run(async {
            let (mut peers, _inbound) = Peers::new(OURS.into());
            let start = Instant::now();
            let (conn, mut remote) = duplex_connection("silent");
            peers.register(conn, true, start);
            let (conn, _remote) = duplex_connection("alive");
            peers.register(conn, true, start);
            let (mut conn, mut no_heartbeat) = duplex_connection("no heartbeat");
            conn.heartbeat = false;
            peers.register(conn, true, start);

            peers.ping();
            peers.broadcast(text("after the ping"));
            assert_eq!(read(&mut remote).await, Some(DataMsg::Ping));
            assert_eq!(read(&mut no_heartbeat).await, Some(text("after the ping")));

            let later = start + HEARTBEAT_TIMEOUT + Duration::from_secs(1);
            assert!(peers.message_received("alive", 1, later));
            assert_eq!(peers.timed_out(later), ["silent"]);
        })
        .await;
    }

    #[tokio::test]
    async fn unknown_message_keeps_the_connection() {
        run(async {
            let (mut peers, mut inbound) = Peers::new(OURS.into());
            let (conn, mut remote) = duplex_connection(PEER);
            peers.register(conn, true, Instant::now());
            let unknown = [4u32.to_be_bytes(), 9999u32.to_le_bytes()].concat();
            remote.write_all(&unknown).await.unwrap();
            protocol::write_frame(&mut remote, &DataMsg::Pong)
                .await
                .unwrap();
            assert_eq!(inbound.recv().await.unwrap().msg, Some(DataMsg::Pong));

            drop(remote);
            let closed = inbound.recv().await.unwrap();
            assert_eq!(closed.msg, None);
            assert!(peers.is_current(PEER, closed.connection));
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_the_peers_closes_all_connections() {
        run(async {
            let (mut peers, _inbound) = Peers::new(OURS.into());
            let (conn, mut remote) = duplex_connection(PEER);
            peers.register(conn, true, Instant::now());
            drop(peers);
            assert_eq!(remote.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await;
    }
}
