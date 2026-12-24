//! Replays the input that other computers send to this one.

use crate::config::local_commit;
use crate::listen::{ListenEvent, ListenerCreationError, PeerListener};
use futures::StreamExt;
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError};
use input_event::Event;
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_proto::{Position, ProtoEvent};
use std::{
    cell::Cell,
    collections::HashMap,
    fmt::{self, Display, Formatter},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
    time::MissedTickBehavior,
};

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: mousehole_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// the connection was closed, or the peer does not answer any more
    Disconnected {
        addr: SocketAddr,
        reason: DisconnectReason,
    },
    /// the peer has stopped controlling this computer, but is still connected
    Left {
        addr: SocketAddr,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// capture should be released
    ReleaseNotify,
    /// The computer at `addr`, which controls this one, wants to hear about these edges, see
    /// [`ProtoEvent::Onward`]. `None` once it does not say so any more.
    Onward {
        addr: SocketAddr,
        edges: Option<u8>,
    },
    /// A peer told us which build it runs. If we have no connection to the peer
    /// ourselves, this is the only way to learn it.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisconnectReason {
    Closed,
    Silent,
}

impl Display for DisconnectReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            DisconnectReason::Closed => write!(f, "the connection was closed"),
            DisconnectReason::Silent => write!(f, "nothing was received for {PEER_TIMEOUT:?}"),
        }
    }
}

/// A peer that has sent nothing for this long is given up: the keys it holds are released, and the
/// edge it came from does not lead back to it any more. It pings twice a second and closes the
/// connection itself if it gets no answer ([`crate::connect::MAX_MISSED_PINGS`]). This has to be
/// clearly longer, so that a peer that still sends input has not been given up here.
const PEER_TIMEOUT: Duration = Duration::from_secs(4);

/// how often to check whether [`PEER_TIMEOUT`] has passed for a peer
const PEER_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// The edges that a peer listed are forgotten if it has not repeated the list for this long, which
/// happens if its `Leave` was lost. It repeats it every [`crate::capture::ONWARD_INTERVAL`].
const ONWARD_TIMEOUT: Duration = Duration::from_secs(2);

/// A peer that was told its pointer has left, and has sent nothing about it for this long, does
/// not have it here. Builds that list their neighbors stop doing so instead, see
/// [`ONWARD_TIMEOUT`], but older ones say `Leave` only once, and that one can get lost. This
/// computer's edges would stay blocked for its own user.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(1);

/// The connected computers.
#[derive(Default)]
struct Peers(HashMap<SocketAddr, Peer>);

struct Peer {
    last_seen: Instant,
    /// the edge at which its pointer last entered this computer
    entered_at: Option<Position>,
    given_up: bool,
    /// the list from its last [`ProtoEvent::Onward`], and when that arrived
    onward: Option<(u8, Instant)>,
    /// when it was told that its pointer has left, if it has not reacted yet
    sent_back: Option<Instant>,
    /// it did not react in time, so it is taken to be gone until it sends input
    taken_as_gone: bool,
}

impl Peers {
    /// A message has arrived.
    fn seen(&mut self, addr: SocketAddr, now: Instant) {
        self.0
            .entry(addr)
            .and_modify(|p| p.last_seen = now)
            .or_insert(Peer {
                last_seen: now,
                entered_at: None,
                given_up: false,
                onward: None,
                sent_back: None,
                taken_as_gone: false,
            });
    }

    /// The peer was told that its pointer has left this computer.
    fn sent_back(&mut self, addr: SocketAddr, now: Instant) {
        if let Some(peer) = self.0.get_mut(&addr) {
            peer.sent_back.get_or_insert(now);
        }
    }

    /// The peer said something about its pointer.
    fn reacted(&mut self, addr: SocketAddr) {
        if let Some(peer) = self.0.get_mut(&addr) {
            peer.sent_back = None;
        }
    }

    /// Return the peers that did not react to being sent back in time, and forget their lists.
    fn expire_sent_back(&mut self, now: Instant) -> Vec<SocketAddr> {
        let mut expired = vec![];
        for (&addr, peer) in &mut self.0 {
            if peer
                .sent_back
                .is_some_and(|at| now.duration_since(at) > LEAVE_TIMEOUT)
            {
                peer.sent_back = None;
                peer.onward = None;
                peer.taken_as_gone = true;
                expired.push(addr);
            }
        }
        expired
    }

    /// Returns whether a list from an earlier visit was still there, which the service has to
    /// forget too.
    fn entered(&mut self, addr: SocketAddr, pos: Position) -> bool {
        let Some(peer) = self.0.get_mut(&addr) else {
            return false;
        };
        peer.entered_at = Some(pos);
        peer.given_up = false;
        peer.taken_as_gone = false;
        peer.onward.take().is_some()
    }

    /// The peer listed its neighbors. Returns whether the list is news.
    fn onward(&mut self, addr: SocketAddr, edges: u8, now: Instant) -> bool {
        let Some(peer) = self.0.get_mut(&addr).filter(|p| p.entered_at.is_some()) else {
            return false;
        };
        peer.onward.replace((edges, now)).map(|(e, _)| e) != Some(edges)
    }

    /// Forget the list of a peer. Returns whether there was one.
    fn forget_onward(&mut self, addr: SocketAddr) -> bool {
        self.0
            .get_mut(&addr)
            .is_some_and(|p| p.onward.take().is_some())
    }

    /// Forget the lists that were not repeated in time, and return whose they were.
    fn expire_onward(&mut self, now: Instant) -> Vec<SocketAddr> {
        let mut expired = vec![];
        for (&addr, peer) in &mut self.0 {
            if peer
                .onward
                .is_some_and(|(_, at)| now.duration_since(at) > ONWARD_TIMEOUT)
            {
                peer.onward = None;
                expired.push(addr);
            }
        }
        expired
    }

    /// Input has arrived. If the peer was given up or taken to be gone, it is in control again
    /// without having sent another `Enter`, and this returns the edge at which it had entered.
    fn resumed(&mut self, addr: SocketAddr) -> Option<Position> {
        let peer = self.0.get_mut(&addr)?;
        let given_up = std::mem::take(&mut peer.given_up);
        let gone = std::mem::take(&mut peer.taken_as_gone);
        (given_up || gone).then_some(peer.entered_at).flatten()
    }

    /// Give up the peers that have been silent for too long, and return them.
    fn give_up_silent(&mut self, now: Instant) -> Vec<SocketAddr> {
        let mut silent = vec![];
        for (&addr, peer) in &mut self.0 {
            if !peer.given_up && now.duration_since(peer.last_seen) > PEER_TIMEOUT {
                peer.given_up = true;
                silent.push(addr);
            }
        }
        silent
    }

    /// The connection was closed. Returns whether the peer had not been given up yet.
    fn closed(&mut self, addr: SocketAddr) -> bool {
        self.0.remove(&addr).is_some_and(|p| !p.given_up)
    }
}

enum EmulationRequest {
    Reenable,
    Release(SocketAddr),
    EdgeReached(SocketAddr, Position),
    ChangePort(u16),
    SetGameMode(bool),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(backend: Option<input_emulation::Backend>, listener: PeerListener) -> Self {
        let emulation_proxy = EmulationProxy::new(backend);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
            peers: Default::default(),
            game_mode: false,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr) {
        self.request_tx
            .send(EmulationRequest::Release(addr))
            .expect("channel closed");
    }

    /// Tell the computer that controls this one that the pointer reached an edge it listed.
    pub(crate) fn send_edge_reached(&self, addr: SocketAddr, pos: mousehole_ipc::Position) {
        self.request_tx
            .send(EmulationRequest::EdgeReached(addr, to_proto_pos(pos)))
            .expect("channel closed");
    }

    /// In game mode, no other computer can control this one. One that does is sent back.
    pub(crate) fn set_game_mode(&self, on: bool) {
        self.request_tx
            .send(EmulationRequest::SetGameMode(on))
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

struct ListenTask {
    listener: PeerListener,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
    peers: Peers,
    game_mode: bool,
}

impl ListenTask {
    async fn run(mut self) {
        let mut peer_check = tokio::time::interval(PEER_CHECK_INTERVAL);
        peer_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut rejected_connections = HashMap::new();
        loop {
            select! {
                e = self.listener.next() => match e {
                    Some(ListenEvent::Msg { event, addr }) => self.handle_message(addr, event).await,
                    Some(ListenEvent::Accept { addr, fingerprint }) => {
                        self.notify(EmulationEvent::Connected { addr, fingerprint });
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.notify(EmulationEvent::ConnectionAttempt { fingerprint });
                            }
                    }
                    Some(ListenEvent::Closed { addr }) => {
                        if self.peers.closed(addr) {
                            self.release_peer(addr, DisconnectReason::Closed);
                        }
                    }
                    None => break
                },
                event = self.emulation_proxy.event() => self.notify(event),
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr) => {
                        self.peers.sent_back(addr, Instant::now());
                        self.listener.reply(addr, ProtoEvent::Leave(0)).await
                    }
                    EmulationRequest::EdgeReached(addr, pos) => {
                        self.listener.reply(addr, ProtoEvent::EdgeReached(pos)).await
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.notify(EmulationEvent::PortChanged(result));
                    }
                    EmulationRequest::SetGameMode(on) => self.set_game_mode(on).await,
                    EmulationRequest::Terminate => break,
                },
                _ = peer_check.tick() => {
                    for addr in self.peers.expire_sent_back(Instant::now()) {
                        self.notify(EmulationEvent::Onward { addr, edges: None });
                    }
                    for addr in self.peers.expire_onward(Instant::now()) {
                        self.notify(EmulationEvent::Onward { addr, edges: None });
                    }
                    for addr in self.peers.give_up_silent(Instant::now()) {
                        self.release_peer(addr, DisconnectReason::Silent);
                    }
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }

    async fn handle_message(&mut self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("{event} <-<-<-<-<- {addr}");
        self.peers.seen(addr, Instant::now());
        if matches!(
            event,
            ProtoEvent::Enter(_)
                | ProtoEvent::Leave(_)
                | ProtoEvent::Input(_)
                | ProtoEvent::Onward(_)
        ) {
            self.peers.reacted(addr);
        }
        match event {
            ProtoEvent::Enter(_) if self.game_mode => {
                // the reason first, so that the peer can tell its user
                self.listener.reply(addr, ProtoEvent::GameMode(true)).await;
                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
            }
            ProtoEvent::Input(_) if self.game_mode => {}
            ProtoEvent::Enter(pos) => {
                if self.enter(addr, pos).await {
                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                }
            }
            ProtoEvent::Leave(_) => {
                if self.peers.forget_onward(addr) {
                    self.notify(EmulationEvent::Onward { addr, edges: None });
                }
                self.emulation_proxy.remove(addr);
                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                self.notify(EmulationEvent::Left { addr });
            }
            ProtoEvent::Input(event) => {
                if let Some(pos) = self.peers.resumed(addr) {
                    self.enter(addr, pos).await;
                }
                self.emulation_proxy.consume(event, addr);
            }
            ProtoEvent::Onward(edges) if !self.game_mode => {
                if self.peers.onward(addr, edges, Instant::now()) {
                    let edges = Some(edges);
                    self.notify(EmulationEvent::Onward { addr, edges });
                }
            }
            ProtoEvent::Ping => self.send_availability(addr).await,
            ProtoEvent::System(_) => {
                let system = ProtoEvent::System(crate::connect::local_system());
                self.listener.reply(addr, system).await;
            }
            ProtoEvent::Hello { commit } => {
                let hello = ProtoEvent::Hello {
                    commit: local_commit(),
                };
                self.listener.reply(addr, hello).await;
                self.notify(EmulationEvent::PeerHello { addr, commit });
            }
            _ => {}
        }
    }

    /// Tell a peer whether it can control this computer.
    async fn send_availability(&self, addr: SocketAddr) {
        if self.game_mode {
            self.listener.reply(addr, ProtoEvent::GameMode(true)).await;
        }
        // Versions that do not know game mode only understand this.
        let available = !self.game_mode && self.emulation_proxy.can_emulate();
        self.listener.reply(addr, ProtoEvent::Pong(available)).await;
    }

    async fn set_game_mode(&mut self, on: bool) {
        self.game_mode = on;
        let peers: Vec<_> = self.peers.0.keys().copied().collect();
        for addr in peers {
            if on {
                if self.peers.forget_onward(addr) {
                    self.notify(EmulationEvent::Onward { addr, edges: None });
                }
                // Its keys are released here, because the input that does it is ignored from now on.
                self.emulation_proxy.remove(addr);
                self.peers.sent_back(addr, Instant::now());
                self.listener.reply(addr, ProtoEvent::GameMode(true)).await;
                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
            } else {
                self.listener.reply(addr, ProtoEvent::GameMode(false)).await;
            }
            // without waiting for the next ping
            self.send_availability(addr).await;
        }
    }

    /// The pointer of a peer is on this computer now. Returns false if the peer is gone.
    async fn enter(&mut self, addr: SocketAddr, pos: Position) -> bool {
        let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await else {
            return false;
        };
        log::info!("{addr} entered this computer from the {pos}");
        if self.peers.entered(addr, pos) {
            self.notify(EmulationEvent::Onward { addr, edges: None });
        }
        self.notify(EmulationEvent::ReleaseNotify);
        self.notify(EmulationEvent::Entered {
            addr,
            pos: to_ipc_pos(pos),
            fingerprint,
        });
        true
    }

    /// Release the keys of a peer that cannot do it itself any more.
    fn release_peer(&self, addr: SocketAddr, reason: DisconnectReason) {
        self.emulation_proxy.remove(addr);
        self.notify(EmulationEvent::Disconnected { addr, reason });
    }

    fn notify(&self, event: EmulationEvent) {
        self.event_tx.send(event).expect("channel closed");
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    /// last capability reported in a Pong, used to log only on change
    last_capability: Cell<Option<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, SocketAddr),
    Remove(SocketAddr),
    Terminate,
    Reenable,
}

impl EmulationProxy {
    fn new(backend: Option<input_emulation::Backend>) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            next_id: 0,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            last_capability: Cell::new(None),
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    /// Whether input from a peer would have an effect, which is what it asks with a ping.
    ///
    /// An enabled backend is not enough: macOS discards all input without an error if the
    /// permission is missing. The peer would keep its pointer here with nothing happening.
    fn can_emulate(&self) -> bool {
        let active = self.emulation_active.get();
        let os_available = input_emulation::emulation_available();
        let capable = active && os_available;
        if self.last_capability.replace(Some(capable)) != Some(capable) {
            if active && !os_available {
                log::warn!(
                    "the operating system does not allow input to be emulated (on macOS, \
                     check the Accessibility permission); telling peers not to send any"
                );
            } else {
                log::debug!("able to emulate input: {capable}");
            }
        }
        capable
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        if let EmulationEvent::EmulationEnabled = event {
            self.emulation_active.replace(true);
        }
        if let EmulationEvent::EmulationDisabled = event {
            self.emulation_active.replace(false);
        }
        event
    }

    fn consume(&self, event: Event, addr: SocketAddr) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Input(event, addr))
                .expect("channel closed");
        }
    }

    fn remove(&self, addr: SocketAddr) {
        self.request_tx
            .send(ProxyRequest::Remove(addr))
            .expect("channel closed");
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<SocketAddr, EmulationHandle>,
    next_id: EmulationHandle,
}

impl EmulationTask {
    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // wait for reenable request
            loop {
                match self.request_rx.recv().await.expect("channel closed") {
                    ProxyRequest::Reenable => break,
                    ProxyRequest::Terminate => return,
                    ProxyRequest::Input(..) => { /* emulation inactive => ignore */ }
                    ProxyRequest::Remove(..) => { /* emulation inactive => ignore */ }
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in self.handles.values() {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Input(event, addr) => {
                        let handle = match self.handles.get(&addr) {
                            Some(&handle) => handle,
                            None => {
                                let handle = self.next_id;
                                self.next_id += 1;
                                emulation.create(handle).await;
                                self.handles.insert(addr, handle);
                                handle
                            }
                        };
                        emulation.consume(event, handle).await?;
                    },
                    ProxyRequest::Remove(addr) => {
                        if let Some(handle) = self.handles.remove(&addr) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }
}

fn to_proto_pos(pos: mousehole_ipc::Position) -> Position {
    match pos {
        mousehole_ipc::Position::Left => Position::Left,
        mousehole_ipc::Position::Right => Position::Right,
        mousehole_ipc::Position::Top => Position::Top,
        mousehole_ipc::Position::Bottom => Position::Bottom,
    }
}

fn to_ipc_pos(pos: Position) -> mousehole_ipc::Position {
    match pos {
        Position::Left => mousehole_ipc::Position::Left,
        Position::Right => mousehole_ipc::Position::Right,
        Position::Top => mousehole_ipc::Position::Top,
        Position::Bottom => mousehole_ipc::Position::Bottom,
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Input(_, _) => continue,
            ProxyRequest::Remove(_) => continue,
            ProxyRequest::Reenable => continue,
        }
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        // nobody is left to tell if the daemon is gone already
        let _ = self.tx.send(self.on_drop.take().expect("item"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connect::{MAX_MISSED_PINGS, PING_INTERVAL},
        testing::Pair,
    };

    #[test]
    fn a_peer_is_given_up_later_than_it_gives_us_up() {
        // the last answer can arrive just after a ping was counted
        let peer_gives_up = PING_INTERVAL * (MAX_MISSED_PINGS + 1);
        assert!(PEER_TIMEOUT >= peer_gives_up + Duration::from_secs(1));
    }

    #[test]
    fn a_list_of_neighbors_is_news_once_and_expires() {
        let addr = "127.0.0.1:4242".parse().unwrap();
        let start = Instant::now();
        let mut peers = Peers::default();
        peers.seen(addr, start);
        // only for a computer whose pointer is here
        assert!(!peers.onward(addr, 1, start));
        peers.entered(addr, Position::Left);
        assert!(peers.onward(addr, 1, start));
        assert!(!peers.onward(addr, 1, start));
        assert!(peers.onward(addr, 3, start));
        assert!(peers.expire_onward(start + ONWARD_TIMEOUT).is_empty());
        let late = start + ONWARD_TIMEOUT + Duration::from_millis(1);
        assert_eq!(peers.expire_onward(late), [addr]);
        assert!(!peers.forget_onward(addr));
    }

    #[test]
    fn input_after_a_long_silence_brings_the_peer_back() {
        let addr = "127.0.0.1:4242".parse().unwrap();
        let start = Instant::now();
        let silent = start + PEER_TIMEOUT + Duration::from_millis(1);
        let mut peers = Peers::default();
        peers.seen(addr, start);
        peers.entered(addr, Position::Left);
        assert!(peers.resumed(addr).is_none());
        assert!(peers.give_up_silent(start + PEER_TIMEOUT).is_empty());
        assert_eq!(peers.give_up_silent(silent), [addr]);
        assert!(peers.give_up_silent(silent).is_empty());

        peers.seen(addr, silent);
        assert!(matches!(peers.resumed(addr), Some(Position::Left)));
        assert!(peers.resumed(addr).is_none());
        assert!(peers.give_up_silent(silent).is_empty());
        assert!(peers.closed(addr));
        assert!(!peers.closed(addr));
    }

    #[test]
    fn a_peer_that_does_not_react_to_being_sent_back_is_taken_to_be_gone() {
        let addr = "127.0.0.1:4242".parse().unwrap();
        let start = Instant::now();
        let late = start + LEAVE_TIMEOUT + Duration::from_millis(1);
        let mut peers = Peers::default();
        peers.seen(addr, start);
        peers.entered(addr, Position::Left);
        peers.sent_back(addr, start);
        // it answers in time
        peers.reacted(addr);
        assert!(peers.expire_sent_back(late).is_empty());

        peers.sent_back(addr, start);
        assert!(peers.expire_sent_back(start + LEAVE_TIMEOUT).is_empty());
        assert_eq!(peers.expire_sent_back(late), [addr]);
        assert!(peers.expire_sent_back(late).is_empty());
        // if it was here after all, its input brings it back
        assert!(matches!(peers.resumed(addr), Some(Position::Left)));
        assert!(peers.resumed(addr).is_none());
    }

    /// A peer that closes its connection may still hold keys.
    #[tokio::test]
    async fn closing_the_connection_releases_the_peer_at_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let Pair {
                    listener,
                    conns,
                    handle,
                    clients,
                    ..
                } = Pair::connect().await;
                let mut emulation = Emulation::new(Some(input_emulation::Backend::Dummy), listener);
                conns
                    .send(ProtoEvent::Enter(Position::Left), handle)
                    .await
                    .expect("send");
                let mut entered = false;
                let start = Instant::now();
                loop {
                    let event = tokio::time::timeout(Duration::from_secs(10), emulation.event());
                    match event.await.expect("no event") {
                        EmulationEvent::Entered { .. } => {
                            entered = true;
                            clients.remove_client(handle);
                        }
                        EmulationEvent::Disconnected { reason, .. } => {
                            assert_eq!(reason, DisconnectReason::Closed);
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(entered);
                assert!(start.elapsed() < PEER_TIMEOUT);
                emulation.terminate().await;
            })
            .await;
    }

    /// The list of neighbors reaches the service, and reaching one of the edges is reported
    /// back to the controlling computer.
    #[tokio::test]
    async fn a_controlling_computer_hears_about_the_edges_it_listed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let Pair {
                    listener,
                    mut conns,
                    handle,
                    ..
                } = Pair::connect().await;
                let mut emulation = Emulation::new(Some(input_emulation::Backend::Dummy), listener);
                conns
                    .send(ProtoEvent::Enter(Position::Left), handle)
                    .await
                    .expect("send");
                conns
                    .send(ProtoEvent::Onward(0b0010), handle)
                    .await
                    .expect("send");
                let mut lists = vec![];
                while lists.len() < 2 {
                    let event = tokio::time::timeout(Duration::from_secs(10), emulation.event());
                    let EmulationEvent::Onward { addr, edges } = event.await.expect("no event")
                    else {
                        continue;
                    };
                    lists.push(edges);
                    if edges.is_some() {
                        emulation.send_edge_reached(addr, mousehole_ipc::Position::Right);
                        let reached = async {
                            loop {
                                if let (_, ProtoEvent::EdgeReached(pos)) = conns.recv().await {
                                    return pos;
                                }
                            }
                        };
                        let pos = tokio::time::timeout(Duration::from_secs(5), reached).await;
                        assert!(matches!(pos, Ok(Position::Right)));
                    }
                }
                // nothing repeats the list, as if the computer had lost our `Leave`
                assert_eq!(lists, [Some(0b0010), None]);
                emulation.terminate().await;
            })
            .await;
    }

    #[tokio::test]
    async fn game_mode_sends_peers_back_and_lets_none_in() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let Pair {
                    listener,
                    mut conns,
                    handle,
                    clients,
                    ..
                } = Pair::connect().await;
                let mut emulation = Emulation::new(Some(input_emulation::Backend::Dummy), listener);
                let mut entered = 0;
                let enter = ProtoEvent::Enter(Position::Left);
                conns.send(enter, handle).await.expect("send");
                while entered == 0 {
                    let event = tokio::time::timeout(Duration::from_secs(10), emulation.event());
                    if let EmulationEvent::Entered { .. } = event.await.expect("no event") {
                        entered += 1;
                    }
                }

                // the events of this computer are still needed, the rest is driven by `conns`
                let left = async |conns: &mut crate::connect::ClientConnections| loop {
                    if let (_, ProtoEvent::Leave(_)) = conns.recv().await {
                        break;
                    }
                };
                emulation.set_game_mode(true);
                tokio::time::timeout(Duration::from_secs(5), left(&mut conns))
                    .await
                    .expect("the peer was not sent back");
                assert!(clients.game_mode(handle));
                let refused = conns.refusal(handle);
                assert!(matches!(refused, mousehole_ipc::DeviceLostReason::GameMode));

                // a peer that has not heard of it yet
                clients.set_alive(handle, Some(true));
                conns.send(enter, handle).await.expect("send");
                tokio::time::timeout(Duration::from_secs(5), left(&mut conns))
                    .await
                    .expect("the peer was let in");
                while let Ok(event) =
                    tokio::time::timeout(Duration::from_millis(200), emulation.event()).await
                {
                    assert!(!matches!(event, EmulationEvent::Entered { .. }));
                }
                assert_eq!(clients.alive(handle), Some(false));

                emulation.set_game_mode(false);
                let start = Instant::now();
                while clients.game_mode(handle) {
                    assert!(start.elapsed() < Duration::from_secs(5), "it did not end");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                emulation.terminate().await;
            })
            .await;
    }
}
