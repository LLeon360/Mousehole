//! The task behind [`ShareManager`](crate::ShareManager): it owns all state and handles commands
//! from the service, messages from peers and the poll timer one at a time.
//!
//! It runs on the same thread as mouse and keyboard forwarding, so nothing here may block. Slow
//! work runs in other tasks or threads, which report back through the channels in [`Receivers`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::{ClientConfig, ServerConfig};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::MissedTickBehavior;

use crate::clipboard::Clipboard;
use crate::clipboard_files::{self, FileClipboardError};
use crate::clipboard_sync::{ClipboardSync, ClipboardSyncMode};
use crate::connect::{ConnectOutcome, Dialer, spawn_listener};
use crate::manager::{ShareCmd, ShareEvent, ShelfItemInfo};
use crate::peers::{Inbound, Peers};
use crate::protocol::{DataMsg, ShelfContent};
use crate::shelf::Shelf;
use crate::transfer;
use crate::transfer::receive::{BatchReport, IncomingFiles};

/// How often the clipboard is checked for changes, peers are pinged and lost ones dialed again.
const POLL_INTERVAL: Duration = Duration::from_millis(700);

pub struct Settings {
    pub port: u16,
    /// fingerprint of this computer's certificate
    pub fingerprint: String,
    pub server_config: Arc<ServerConfig>,
    pub client_config: Arc<ClientConfig>,
    /// ask the user before received files are saved
    pub prompt_incoming: bool,
    pub clipboard_sync_mode: ClipboardSyncMode,
}

struct DataPlane {
    events: Sender<ShareEvent>,
    server_config: Arc<ServerConfig>,
    listener: Option<JoinHandle<()>>,
    /// for the listener, which is started again when the port changes
    outcomes: Sender<ConnectOutcome>,
    dialer: Dialer,
    peers: Peers,
    /// when the service last asked to disconnect a peer, see [`Self::handle_outcome`]
    disconnected_at: HashMap<String, Instant>,
    clipboard: ClipboardSync,
    shelf: Shelf,
    incoming: IncomingFiles,
    next_batch: u64,
    copied_files: mpsc::UnboundedSender<CopiedFiles>,
}

/// Results of work that runs outside the event loop.
struct Receivers {
    outcomes: Receiver<ConnectOutcome>,
    inbound: mpsc::Receiver<Inbound>,
    reports: Receiver<BatchReport>,
    copied_files: mpsc::UnboundedReceiver<CopiedFiles>,
}

/// The file list read from the OS clipboard in order to send it.
struct CopiedFiles {
    to: Option<String>,
    paths: Result<Vec<PathBuf>, FileClipboardError>,
}

/// Run until [`ShareCmd::Shutdown`], or until the manager is dropped.
pub async fn run(
    settings: Settings,
    clipboard: Option<Clipboard>,
    mut commands: Receiver<ShareCmd>,
    events: Sender<ShareEvent>,
) {
    let port = settings.port;
    let received_dir = transfer::received_dir();
    let (mut data_plane, mut rx) = DataPlane::new(settings, clipboard, received_dir, events);
    data_plane.listen(port).await;

    let mut poll = tokio::time::interval(POLL_INTERVAL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(ShareCmd::Shutdown) | None => break,
                Some(command) => data_plane.handle_command(command).await,
            },
            Some(outcome) = rx.outcomes.recv() => data_plane.handle_outcome(outcome),
            Some(inbound) = rx.inbound.recv() => data_plane.handle_inbound(inbound).await,
            Some(report) = rx.reports.recv() => data_plane.handle_report(report).await,
            Some(copied) = rx.copied_files.recv() => data_plane.send_copied_files(copied),
            _ = poll.tick() => data_plane.poll(Instant::now()).await,
        }
    }
    data_plane.shut_down().await;
}

impl DataPlane {
    fn new(
        settings: Settings,
        clipboard: Option<Clipboard>,
        received_dir: PathBuf,
        events: Sender<ShareEvent>,
    ) -> (Self, Receivers) {
        let (outcome_tx, outcome_rx) = channel();
        let (report_tx, report_rx) = channel();
        let (copied_files_tx, copied_files_rx) = mpsc::unbounded_channel();
        let (peers, inbound_rx) = Peers::new(settings.fingerprint);
        let incoming = IncomingFiles::new(
            received_dir,
            settings.prompt_incoming,
            report_tx,
            events.clone(),
        );
        let data_plane = Self {
            events,
            server_config: settings.server_config,
            listener: None,
            outcomes: outcome_tx.clone(),
            dialer: Dialer::new(settings.client_config, outcome_tx),
            peers,
            disconnected_at: HashMap::new(),
            clipboard: ClipboardSync::new(clipboard, settings.clipboard_sync_mode),
            shelf: Shelf::default(),
            incoming,
            next_batch: 0,
            copied_files: copied_files_tx,
        };
        let receivers = Receivers {
            outcomes: outcome_rx,
            inbound: inbound_rx,
            reports: report_rx,
            copied_files: copied_files_rx,
        };
        (data_plane, receivers)
    }

    fn emit(&self, event: ShareEvent) {
        let _ = self.events.send(event);
    }

    async fn handle_command(&mut self, command: ShareCmd) {
        match command {
            ShareCmd::EnsurePeer(addr) => self.dialer.add(addr, &self.peers, Instant::now()),
            ShareCmd::StopPeer(addr) => self.dialer.remove(addr),
            ShareCmd::DisconnectPeer(fingerprint) => {
                self.disconnected_at
                    .insert(fingerprint.clone(), Instant::now());
                self.disconnect(&fingerprint).await;
            }
            ShareCmd::ChangePort(port) => self.listen(port).await,
            ShareCmd::SendFiles { to, paths } => self.send_files(to, paths),
            ShareCmd::SendClipboardFiles { to } => self.read_copied_files(to),
            ShareCmd::CopyFilesToClipboard { paths } => put_files_on_clipboard(paths),
            ShareCmd::RespondToFileOffer {
                fingerprint,
                batch,
                accept,
            } => {
                let paths = self.incoming.respond(fingerprint, batch, accept).await;
                self.files_received(paths);
            }
            ShareCmd::ListOffers => {
                self.emit(ShareEvent::FileOffers(self.incoming.held_offers()));
            }
            ShareCmd::LockAll => self.peers.lock_all(),
            ShareCmd::SetClipboardSyncMode(mode) => self.clipboard.set_mode(mode),
            ShareCmd::SyncClipboardNow => self.sync_clipboard_now().await,
            ShareCmd::PushClipboardToShelf => self.push_clipboard_to_shelf().await,
            ShareCmd::ApplyShelfItem(id) => self.apply_shelf_item(id).await,
            ShareCmd::RemoveShelfItem(id) => {
                let changed = self.shelf.remove(id);
                self.shelf_changed(changed);
            }
            ShareCmd::PinShelfItem(id, pinned) => {
                let changed = self.shelf.set_pinned(id, pinned);
                self.shelf_changed(changed);
            }
            ShareCmd::ClearShelf => {
                let changed = self.shelf.clear();
                self.shelf_changed(changed);
            }
            ShareCmd::SendTo(fingerprint, msg) => {
                if !self.peers.send_to(&fingerprint, msg) {
                    self.disconnect(&fingerprint).await;
                }
            }
            // ends the loop in `run`
            ShareCmd::Shutdown => {}
        }
    }

    async fn handle_inbound(&mut self, inbound: Inbound) {
        let Inbound {
            fingerprint,
            connection,
            msg,
        } = inbound;
        let Some(msg) = msg else {
            if self.peers.is_current(&fingerprint, connection) {
                self.disconnect(&fingerprint).await;
            }
            return;
        };
        if self
            .peers
            .message_received(&fingerprint, connection, Instant::now())
        {
            if let Some(addr) = self.peers.dial_addr(&fingerprint) {
                self.dialer.peer_responded(addr);
            }
            self.handle_message(fingerprint, msg).await;
        }
    }

    async fn handle_message(&mut self, fingerprint: String, msg: DataMsg) {
        match msg {
            DataMsg::ClipboardText(text) => {
                if self.clipboard.receive_text(text).await {
                    self.emit(ShareEvent::ClipboardTextReceived);
                }
            }
            DataMsg::ClipboardImage(image) => {
                if self.clipboard.receive_image(image).await {
                    self.emit(ShareEvent::ClipboardImageReceived);
                }
            }
            DataMsg::FileOffer { batch, files } => {
                self.incoming.offer(&fingerprint, batch, &files).await;
            }
            DataMsg::FileChunk {
                batch,
                index,
                bytes,
            } => {
                self.incoming.chunk(&fingerprint, batch, index, bytes).await;
            }
            DataMsg::FileEnd { batch, hashes } => {
                self.incoming.end(&fingerprint, batch, hashes).await;
            }
            DataMsg::ShelfItem(content) => self.add_to_shelf(&content),
            DataMsg::Ping => self.peers.send_pong(&fingerprint),
            // `message_received` has noted that the peer is alive
            DataMsg::Pong => {}
            DataMsg::ReciprocalPosition(pos) => {
                self.emit(ShareEvent::ReciprocalPositionReceived { fingerprint, pos });
            }
            DataMsg::PointerSpeed {
                of_sender,
                percent,
                changed_at,
            } => self.emit(ShareEvent::PointerSpeedReceived {
                fingerprint,
                of_sender,
                percent,
                changed_at,
            }),
            DataMsg::Shortcut {
                of_sender,
                shortcut,
                changed_at,
            } => self.emit(ShareEvent::ShortcutReceived {
                fingerprint,
                of_sender,
                shortcut,
                changed_at,
            }),
            DataMsg::SystemLock { choice, changed_at } => {
                self.emit(ShareEvent::SystemLockReceived {
                    fingerprint,
                    choice,
                    changed_at,
                })
            }
            DataMsg::PointerScale(scale) => {
                self.emit(ShareEvent::PointerScaleReceived { fingerprint, scale })
            }
            DataMsg::SlotClaim { x, y, changed_at } => {
                self.emit(ShareEvent::SlotClaimReceived {
                    fingerprint,
                    x,
                    y,
                    changed_at,
                });
            }
            DataMsg::DeskPlace {
                computer,
                x,
                y,
                changed_at,
            } => self.emit(ShareEvent::DeskPlaceReceived {
                fingerprint,
                computer,
                x,
                y,
                changed_at,
            }),
            DataMsg::KeyTranslation {
                from_mac,
                modifiers,
                system_shortcuts,
                off,
                changed_at,
            } => self.emit(ShareEvent::KeyTranslationReceived {
                fingerprint,
                from_mac,
                value: (modifiers, system_shortcuts, off),
                changed_at,
            }),
            DataMsg::DeskMode { shared, changed_at } => self.emit(ShareEvent::DeskModeReceived {
                fingerprint,
                shared,
                changed_at,
            }),
            DataMsg::PositionClaim { edge, changed_at } => {
                self.emit(ShareEvent::PositionClaimReceived {
                    fingerprint,
                    pos: edge,
                    changed_at,
                });
            }
            DataMsg::LockAll => {
                log::info!("lock-all: peer {fingerprint} requested session lock");
                self.emit(ShareEvent::LockRequested);
            }
        }
    }

    async fn poll(&mut self, now: Instant) {
        self.incoming.expire_held(now).await;
        self.dialer.redial(&self.peers, now);
        self.peers.ping();
        for fingerprint in self.peers.timed_out(now) {
            log::warn!("{fingerprint} does not answer, closing its data connection");
            self.disconnect(&fingerprint).await;
        }
        // In automatic mode, changes made without a peer are not recorded as synced, so that the
        // current clipboard is sent once a peer connects.
        if !self.peers.is_empty() || self.clipboard.mode() == ClipboardSyncMode::Manual {
            if let Some(msg) = self.clipboard.poll().await {
                self.broadcast(msg).await;
            }
        }
    }

    async fn shut_down(mut self) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
        self.incoming.abort_all().await;
    }
}

/// Connections
impl DataPlane {
    async fn listen(&mut self, port: u16) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
            // the port is free only when the task has stopped
            let _ = listener.await;
        }
        self.listener =
            spawn_listener(port, self.server_config.clone(), self.outcomes.clone()).await;
    }

    fn handle_outcome(&mut self, outcome: ConnectOutcome) {
        let now = Instant::now();
        let (conn, dialed) = match outcome {
            ConnectOutcome::Accepted(conn) => (conn, false),
            ConnectOutcome::Dialed(conn) => {
                self.dialer.dial_finished(conn.peer, now);
                (conn, true)
            }
            ConnectOutcome::DialFailed(addr) => return self.dialer.dial_finished(addr, now),
        };
        let fingerprint = conn.fingerprint.clone();
        let addr = conn.peer;
        // The service disconnects a peer after withdrawing its authorization. A handshake that
        // was already running may have been checked against the old authorization.
        if self
            .disconnected_at
            .get(&fingerprint)
            .is_some_and(|&at| conn.started <= at)
        {
            log::debug!("dropping a connection to {fingerprint} from before it was disconnected");
            return;
        }
        if self.peers.register(conn, dialed, now) {
            self.emit(ShareEvent::PeerConnected { fingerprint, addr });
        }
    }

    /// Close the connection to a peer, if there is one, and drop what it has not finished sending.
    async fn disconnect(&mut self, fingerprint: &str) {
        if self.peers.remove(fingerprint) {
            self.emit(ShareEvent::PeerDisconnected(fingerprint.to_owned()));
            self.incoming.abort_from(fingerprint).await;
        }
    }

    async fn broadcast(&mut self, msg: DataMsg) {
        for fingerprint in self.peers.broadcast(msg) {
            self.disconnect(&fingerprint).await;
        }
    }
}

/// Clipboard and shelf
impl DataPlane {
    async fn sync_clipboard_now(&mut self) {
        if self.peers.is_empty() {
            return self.clipboard_failed(
                "The clipboard was not sent, because no other computer is connected",
            );
        }
        match self.clipboard.read().await {
            Some(ShelfContent::Text(text)) => self.broadcast(DataMsg::ClipboardText(text)).await,
            Some(ShelfContent::Image(image)) => {
                self.broadcast(DataMsg::ClipboardImage(image)).await;
            }
            None => self.nothing_copied("The clipboard was not sent"),
        }
    }

    fn clipboard_failed(&self, message: &str) {
        log::warn!("{message}");
        self.emit(ShareEvent::ClipboardFailed(message.to_owned()));
    }

    /// `consequence` is what did not happen as a result.
    fn nothing_copied(&self, consequence: &str) {
        let reason = if self.clipboard.is_available() {
            "because there is no text or image on it. Copy some first"
        } else {
            "because Mousehole has no access to the clipboard of this computer"
        };
        self.clipboard_failed(&format!("{consequence}, {reason}"));
    }

    async fn push_clipboard_to_shelf(&mut self) {
        let Some(content) = self.clipboard.read().await else {
            return self.nothing_copied("The clipboard was not put on the shelf");
        };
        self.add_to_shelf(&content);
        self.broadcast(DataMsg::ShelfItem(content)).await;
    }

    async fn apply_shelf_item(&mut self, id: u64) {
        match self.shelf.get(id) {
            Some(content) => {
                if !self.clipboard.write(content.clone()).await {
                    self.clipboard_failed(
                        "The entry was not copied, because the clipboard could not be changed",
                    );
                }
            }
            // another frontend may have removed it
            None => self.clipboard_failed("That entry is no longer on the shelf"),
        }
    }

    fn add_to_shelf(&mut self, content: &ShelfContent) {
        if matches!(content, ShelfContent::Image(image) if !image.is_well_formed()) {
            log::warn!("dropping shelf image whose size does not match its dimensions");
            return;
        }
        self.shelf.push(content);
        self.shelf_changed(true);
    }

    fn shelf_changed(&self, changed: bool) {
        if !changed {
            return;
        }
        let items = self.shelf.entries().map(|entry| ShelfItemInfo {
            id: entry.id,
            kind: entry.kind().to_string(),
            preview: entry.preview(),
            pinned: entry.pinned,
        });
        self.emit(ShareEvent::ShelfChanged(items.collect()));
    }
}

/// Files
impl DataPlane {
    /// Send files to one peer, or to all if `to` is `None`.
    fn send_files(&mut self, to: Option<String>, paths: Vec<PathBuf>) {
        let (peers, if_none) = match to {
            Some(fingerprint) => (
                Vec::from_iter(self.peers.file_queue(&fingerprint)),
                "that computer is not connected".to_owned(),
            ),
            None => (
                self.peers.file_queues(),
                "no other computer is connected".to_owned(),
            ),
        };
        if peers.is_empty() {
            self.emit(ShareEvent::FilesSendFailed(if_none));
            return;
        }
        let batch = self.next_batch;
        self.next_batch += 1;
        transfer::send::spawn_send(batch, paths, peers, self.events.clone());
    }

    /// Start reading the files that the user copied in a file manager. The result arrives in
    /// [`Self::send_copied_files`].
    fn read_copied_files(&self, to: Option<String>) {
        let tx = self.copied_files.clone();
        spawn_blocking(move || {
            let paths = clipboard_files::get_files();
            let _ = tx.send(CopiedFiles { to, paths });
        });
    }

    fn send_copied_files(&mut self, copied: CopiedFiles) {
        match copied.paths {
            Ok(paths) => self.send_files(copied.to, paths),
            Err(e) => self.emit(ShareEvent::FilesSendFailed(e.to_string())),
        }
    }

    async fn handle_report(&mut self, report: BatchReport) {
        let paths = self.incoming.handle_report(report).await;
        self.files_received(paths);
    }

    fn files_received(&self, paths: Option<Vec<PathBuf>>) {
        if let Some(paths) = paths {
            put_files_on_clipboard(paths.clone());
            self.emit(ShareEvent::FilesReceived(paths));
        }
    }
}

/// Let the user paste `paths` in a file manager. Failing to do so is not an error, because the
/// files are on disk either way.
fn put_files_on_clipboard(paths: Vec<PathBuf>) {
    spawn_blocking(move || {
        if let Err(e) = clipboard_files::set_files(&paths) {
            log::warn!("the received files cannot be pasted in the file manager: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::fake::FakeClipboard;
    use crate::protocol::{self, FileMeta};
    use crate::testing::{TestDir, TlsIdentity, duplex_connection};
    use std::future::Future;
    use tokio::io::DuplexStream;
    use tokio::task::LocalSet;

    const PEER: &str = "peer";

    struct Fixture {
        data_plane: DataPlane,
        rx: Receivers,
        events: Receiver<ShareEvent>,
        clipboard: FakeClipboard,
        received_dir: TestDir,
    }

    impl Fixture {
        fn new() -> Self {
            let identity = TlsIdentity::generate();
            let settings = Settings {
                port: 0,
                fingerprint: "ours".into(),
                server_config: identity.server_config,
                client_config: identity.client_config,
                prompt_incoming: false,
                clipboard_sync_mode: ClipboardSyncMode::Auto,
            };
            let clipboard = FakeClipboard::default();
            let received_dir = TestDir::new();
            let (event_tx, events) = channel();
            let (data_plane, rx) = DataPlane::new(
                settings,
                Some(clipboard.open()),
                received_dir.to_path_buf(),
                event_tx,
            );
            Self {
                data_plane,
                rx,
                events,
                clipboard,
                received_dir,
            }
        }

        async fn connect(&mut self) -> DuplexStream {
            let (conn, remote) = duplex_connection(PEER);
            self.data_plane
                .handle_outcome(ConnectOutcome::Accepted(conn));
            let event = self.events.recv().await.unwrap();
            assert!(matches!(event, ShareEvent::PeerConnected { .. }));
            remote
        }

        /// Send a message as the peer and let the data plane handle it.
        async fn receive(&mut self, remote: &mut DuplexStream, msg: DataMsg) {
            protocol::write_frame(remote, &msg).await.unwrap();
            let inbound = self.rx.inbound.recv().await.unwrap();
            self.data_plane.handle_inbound(inbound).await;
        }
    }

    async fn run_local(test: impl Future<Output = ()>) {
        LocalSet::new().run_until(test).await;
    }

    #[tokio::test]
    async fn clipboard_requests_that_fail_are_reported() {
        run_local(async {
            let mut t = Fixture::new();
            async fn fails(t: &mut Fixture, command: ShareCmd, reason: &str) {
                t.data_plane.handle_command(command).await;
                let event = t.events.recv().await.unwrap();
                assert!(
                    matches!(&event, ShareEvent::ClipboardFailed(m) if m.contains(reason)),
                    "{event:?}"
                );
            }
            fails(&mut t, ShareCmd::PushClipboardToShelf, "no text or image").await;
            fails(&mut t, ShareCmd::ApplyShelfItem(7), "no longer").await;
            fails(&mut t, ShareCmd::SyncClipboardNow, "connected").await;

            t.clipboard.copy(Some("a"), None);
            let push = ShareCmd::PushClipboardToShelf;
            t.data_plane.handle_command(push).await;
            let Some(ShareEvent::ShelfChanged(items)) = t.events.recv().await else {
                panic!("the text is on the shelf");
            };
            t.clipboard.make_read_only();
            let apply = ShareCmd::ApplyShelfItem(items[0].id);
            fails(&mut t, apply, "could not be changed").await;

            t.data_plane.clipboard = ClipboardSync::new(None, ClipboardSyncMode::Auto);
            fails(&mut t, ShareCmd::PushClipboardToShelf, "no access").await;
        })
        .await;
    }

    #[tokio::test]
    async fn disconnecting_a_peer_closes_its_connection_and_drops_its_files() {
        run_local(async {
            let mut t = Fixture::new();
            let mut remote = t.connect().await;
            let offer = DataMsg::FileOffer {
                batch: 0,
                files: vec![FileMeta {
                    name: "a.txt".into(),
                    size: 1,
                }],
            };
            t.receive(&mut remote, offer).await;
            assert!(!t.received_dir.is_empty());

            let disconnect = ShareCmd::DisconnectPeer(PEER.into());
            t.data_plane.handle_command(disconnect).await;

            let event = t.events.recv().await.unwrap();
            assert!(matches!(event, ShareEvent::PeerDisconnected(fp) if fp == PEER));
            assert!(protocol::read_frame(&mut remote).await.is_err());
            t.received_dir.wait_until_empty().await;
        })
        .await;
    }

    #[tokio::test]
    async fn handshake_from_before_a_disconnect_is_not_used() {
        run_local(async {
            let mut t = Fixture::new();
            let (early, _remote) = duplex_connection(PEER);
            let disconnect = ShareCmd::DisconnectPeer(PEER.into());
            t.data_plane.handle_command(disconnect).await;
            t.data_plane.handle_outcome(ConnectOutcome::Accepted(early));
            assert!(t.data_plane.peers.is_empty());

            t.connect().await;
            assert!(!t.data_plane.peers.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn clipboard_changes_are_exchanged() {
        run_local(async {
            let mut t = Fixture::new();
            t.clipboard.copy(Some("before"), None);
            t.data_plane.poll(Instant::now()).await;
            let mut remote = t.connect().await;
            t.data_plane.poll(Instant::now()).await;
            for expected in [DataMsg::Ping, DataMsg::ClipboardText("before".into())] {
                let msg = protocol::read_frame(&mut remote).await.unwrap();
                assert_eq!(msg, expected);
            }

            let msg = DataMsg::ClipboardText("from peer".into());
            t.receive(&mut remote, msg).await;
            let event = t.events.recv().await.unwrap();
            assert!(matches!(event, ShareEvent::ClipboardTextReceived));
            assert_eq!(t.clipboard.text().as_deref(), Some("from peer"));
        })
        .await;
    }

    #[tokio::test]
    async fn pushed_shelf_item_is_sent_to_peers() {
        run_local(async {
            let mut t = Fixture::new();
            let mut remote = t.connect().await;
            t.clipboard.copy(Some("item"), None);
            t.data_plane
                .handle_command(ShareCmd::PushClipboardToShelf)
                .await;

            let event = t.events.recv().await.unwrap();
            assert!(matches!(event, ShareEvent::ShelfChanged(items) if items.len() == 1));
            let msg = protocol::read_frame(&mut remote).await.unwrap();
            let item = DataMsg::ShelfItem(ShelfContent::Text("item".into()));
            assert_eq!(msg, item);
        })
        .await;
    }

    #[tokio::test]
    async fn sending_files_without_a_peer_fails() {
        run_local(async {
            let mut t = Fixture::new();
            for to in [None, Some(PEER.to_owned())] {
                let paths = vec!["a.txt".into()];
                let command = ShareCmd::SendFiles { to, paths };
                t.data_plane.handle_command(command).await;
                let event = t.events.recv().await.unwrap();
                assert!(matches!(event, ShareEvent::FilesSendFailed(_)));
            }
        })
        .await;
    }
}
