//! Establishing connections: listening for peers, and dialing them until they answer.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use local_channel::mpsc::Sender;
use rustls::{ClientConfig, ServerConfig};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet, spawn_local};

use crate::channel::{self, Connection};
use crate::peers::Peers;

/// delay before dialing again after the first attempt; doubles with each further one
const DIAL_BACKOFF_MIN: Duration = Duration::from_secs(1);
/// an offline peer is retried at least this often
const DIAL_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Anyone on the network can open a TCP connection, so the number of unauthenticated ones is
/// limited. Further ones wait in the kernel's queue.
const MAX_PENDING_HANDSHAKES: usize = 16;

/// Result of a dial, or an accepted connection.
pub enum ConnectOutcome {
    Accepted(Connection),
    Dialed(Connection),
    DialFailed(SocketAddr),
}

/// Accept connections on `port` in a background task. Returns `None` if the port cannot be bound;
/// dialing still works then.
pub async fn spawn_listener(
    port: u16,
    config: Arc<ServerConfig>,
    outcomes: Sender<ConnectOutcome>,
) -> Option<JoinHandle<()>> {
    match channel::bind(port).await {
        Ok(listener) => Some(spawn_local(accept_connections(listener, config, outcomes))),
        Err(e) => {
            log::warn!("clipboard and file listener disabled: cannot bind tcp/{port}: {e}");
            None
        }
    }
}

/// Handshakes run in their own tasks, so that a client that connects and stays silent does not
/// keep other computers from connecting.
async fn accept_connections(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    outcomes: Sender<ConnectOutcome>,
) {
    let mut handshakes = JoinSet::new();
    loop {
        while handshakes.try_join_next().is_some() {}
        if handshakes.len() >= MAX_PENDING_HANDSHAKES {
            handshakes.join_next().await;
        }
        let (tcp, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                log::warn!("cannot accept data connections: {e}");
                // running out of file descriptors fails immediately on every call
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let config = config.clone();
        let outcomes = outcomes.clone();
        handshakes.spawn_local(async move {
            match channel::handshake_incoming(tcp, peer, config).await {
                Ok(conn) => {
                    let _ = outcomes.send(ConnectOutcome::Accepted(conn));
                }
                Err(e) => log::debug!("handshake for a data connection with {peer} failed: {e}"),
            }
        });
    }
}

/// Keeps dialing the addresses the service wants a connection to.
pub struct Dialer {
    config: Arc<ClientConfig>,
    outcomes: Sender<ConnectOutcome>,
    wanted: HashSet<SocketAddr>,
    in_progress: HashSet<SocketAddr>,
    backoff: HashMap<SocketAddr, Backoff>,
}

struct Backoff {
    next_attempt: Instant,
    /// wait after the next attempt
    delay: Duration,
}

impl Dialer {
    pub fn new(config: Arc<ClientConfig>, outcomes: Sender<ConnectOutcome>) -> Self {
        Self {
            config,
            outcomes,
            wanted: HashSet::new(),
            in_progress: HashSet::new(),
            backoff: HashMap::new(),
        }
    }

    /// Dial `addr` now and whenever the connection is lost.
    pub fn add(&mut self, addr: SocketAddr, peers: &Peers, now: Instant) {
        self.wanted.insert(addr);
        self.dial_if_needed(addr, peers, now);
    }

    pub fn remove(&mut self, addr: SocketAddr) {
        self.wanted.remove(&addr);
        self.backoff.remove(&addr);
    }

    /// Dial every wanted address that has no connection and whose backoff has elapsed.
    pub fn redial(&mut self, peers: &Peers, now: Instant) {
        for addr in self.wanted.clone() {
            self.dial_if_needed(addr, peers, now);
        }
    }

    /// Wait before dialing `addr` again, longer each time.
    ///
    /// This also applies after a successful dial. A peer that has not authorized this computer
    /// closes the connection only after the handshake looks complete from here.
    pub fn dial_finished(&mut self, addr: SocketAddr, now: Instant) {
        self.in_progress.remove(&addr);
        let backoff = self.backoff.entry(addr).or_insert(Backoff {
            next_attempt: now,
            delay: DIAL_BACKOFF_MIN,
        });
        backoff.next_attempt = now + backoff.delay;
        backoff.delay = (backoff.delay * 2).min(DIAL_BACKOFF_MAX);
    }

    /// The peer at `addr` accepted the connection. If it is lost later, dial again at once.
    pub fn peer_responded(&mut self, addr: SocketAddr) {
        self.backoff.remove(&addr);
    }

    fn dial_if_needed(&mut self, addr: SocketAddr, peers: &Peers, now: Instant) {
        let waiting = self
            .backoff
            .get(&addr)
            .is_some_and(|b| now < b.next_attempt);
        if waiting || self.in_progress.contains(&addr) || peers.is_connected_to(addr) {
            return;
        }
        self.in_progress.insert(addr);
        // a computer that is turned off is dialed again and again, so only the first failure counts
        let level = match self.backoff.contains_key(&addr) {
            true => log::Level::Debug,
            false => log::Level::Warn,
        };
        let config = self.config.clone();
        let outcomes = self.outcomes.clone();
        spawn_local(async move {
            let outcome = match channel::dial(addr, config).await {
                Ok(conn) => ConnectOutcome::Dialed(conn),
                Err(e) => {
                    log::log!(
                        level,
                        "no connection to {addr} for the clipboard and files: {e}"
                    );
                    ConnectOutcome::DialFailed(addr)
                }
            };
            let _ = outcomes.send(outcome);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TlsIdentity;
    use local_channel::mpsc::channel;
    use tokio::net::TcpStream;
    use tokio::task::LocalSet;

    #[test]
    fn dial_backoff_doubles_up_to_the_cap() {
        let (outcomes, _rx) = channel();
        let mut dialer = Dialer::new(TlsIdentity::generate().client_config, outcomes);
        let addr: SocketAddr = "127.0.0.1:4242".parse().unwrap();
        let now = Instant::now();

        let waits: Vec<u64> = (0..7)
            .map(|_| {
                dialer.dial_finished(addr, now);
                (dialer.backoff[&addr].next_attempt - now).as_secs()
            })
            .collect();

        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);

        dialer.peer_responded(addr);
        assert!(dialer.backoff.is_empty());
    }

    #[tokio::test]
    async fn silent_client_does_not_block_other_connections() {
        LocalSet::new()
            .run_until(async {
                let identity = TlsIdentity::generate();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let (outcomes, mut accepted) = channel();
                spawn_local(accept_connections(
                    listener,
                    identity.server_config,
                    outcomes,
                ));

                let _silent = TcpStream::connect(addr).await.unwrap();
                channel::dial(addr, identity.client_config).await.unwrap();

                let outcome = tokio::time::timeout(Duration::from_secs(5), accepted.recv())
                    .await
                    .expect("the second client must be accepted");
                assert!(matches!(outcome, Some(ConnectOutcome::Accepted(_))));
            })
            .await;
    }
}
