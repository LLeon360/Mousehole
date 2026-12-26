//! [`ShareManager`], the handle through which the service uses this crate.
//!
//! Its methods queue a command and return at once. Results arrive as [`ShareEvent`]s.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::{ClientConfig, ServerConfig};
use tokio::task::{JoinHandle, spawn_local};
use tokio::time::timeout;

use crate::clipboard::Clipboard;
use crate::clipboard_sync::ClipboardSyncMode;
use crate::data_plane::{self, Settings};
use crate::protocol::{DataMsg, EdgePosition, PointerScale};

#[derive(Debug, Clone)]
pub enum ShareEvent {
    PeerConnected {
        fingerprint: String,
        addr: SocketAddr,
    },
    /// the connection to the peer with this fingerprint was closed
    PeerDisconnected(String),
    /// text from a peer was put on the clipboard
    ClipboardTextReceived,
    /// an image from a peer was put on the clipboard
    ClipboardImageReceived,
    /// files were received and are stored at these paths
    FilesReceived(Vec<PathBuf>),
    /// Files from the peer with this fingerprint could not be received, and none of them were
    /// kept. The reason is meant for the user.
    FilesReceiveFailed { fingerprint: String, reason: String },
    /// Files were received, but the user has to accept them first. Answer with
    /// [`ShareManager::respond_to_file_offer`].
    IncomingFilesPending {
        fingerprint: String,
        /// identifies the offer; chosen by this computer, not by the peer
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    },
    /// All files of one request were passed on to at least one peer. Whether the peer could save
    /// them is not known.
    FilesSent {
        count: usize,
        /// the chosen files that were not sent, with the reasons, for the user
        skipped: Option<String>,
    },
    /// files could not be sent, for this reason
    FilesSendFailed(String),
    /// The user asked for something to be done with the clipboard or the shelf, and it could not
    /// be done. A full sentence for the user.
    ClipboardFailed(String),
    /// a peer asked to lock this computer
    LockRequested,
    /// the shelf changed; has all entries, newest first
    ShelfChanged(Vec<ShelfItemInfo>),
    /// A peer said where it wants to sit on our screen. The position must not be sent back to it.
    ReciprocalPositionReceived {
        fingerprint: String,
        pos: EdgePosition,
    },
    /// the reply to [`ShareManager::list_file_offers`]
    FileOffers(Vec<HeldOffer>),
    /// A peer said where it wants to sit on our screen and when its user chose that. Unlike
    /// [`Self::ReciprocalPositionReceived`], it may be older than our own choice.
    PositionClaimReceived {
        fingerprint: String,
        pos: EdgePosition,
        changed_at: u64,
    },
    /// see [`DataMsg::SlotClaim`]
    SlotClaimReceived {
        fingerprint: String,
        x: i8,
        y: i8,
        changed_at: u64,
    },
    /// see [`DataMsg::DeskPlace`]
    DeskPlaceReceived {
        fingerprint: String,
        computer: String,
        x: i8,
        y: i8,
        changed_at: u64,
    },
    /// see [`DataMsg::KeyTranslation`]
    KeyTranslationReceived {
        fingerprint: String,
        from_mac: bool,
        /// layout, whether system shortcuts are on, and the groups that are off
        value: (u8, bool, u32),
        changed_at: u64,
    },
    /// see [`DataMsg::DeskMode`]
    DeskModeReceived {
        fingerprint: String,
        shared: bool,
        changed_at: u64,
    },
    /// see [`DataMsg::PointerSpeed`]
    PointerSpeedReceived {
        fingerprint: String,
        of_sender: bool,
        percent: u16,
        changed_at: u64,
    },
    /// see [`DataMsg::SystemLock`]
    SystemLockReceived {
        fingerprint: String,
        choice: u8,
        changed_at: u64,
    },
    /// see [`DataMsg::Shortcut`]
    ShortcutReceived {
        fingerprint: String,
        of_sender: bool,
        shortcut: String,
        changed_at: u64,
    },
    /// see [`DataMsg::PointerScale`]
    PointerScaleReceived {
        fingerprint: String,
        scale: PointerScale,
    },
    /// a batch from [`ShareEvent::IncomingFilesPending`] can no longer be accepted
    FileOfferExpired {
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOfferExpiredReason {
    /// the user did not answer in time
    TimedOut,
    PeerDisconnected,
}

/// Received files that wait for the user to accept them.
#[derive(Debug, Clone)]
pub struct HeldOffer {
    /// the peer that sent them
    pub fingerprint: String,
    /// the number from [`ShareEvent::IncomingFilesPending`]
    pub batch: u64,
    pub files: Vec<String>,
    pub total_bytes: u64,
}

/// Describes one shelf entry to frontends.
#[derive(Debug, Clone)]
pub struct ShelfItemInfo {
    pub id: u64,
    /// `"text"` or `"image"`
    pub kind: String,
    /// one line
    pub preview: String,
    pub pinned: bool,
}

/// What the methods of [`ShareManager`] ask the data plane to do.
pub enum ShareCmd {
    EnsurePeer(SocketAddr),
    StopPeer(SocketAddr),
    DisconnectPeer(String),
    ChangePort(u16),
    /// `to` is a fingerprint, or `None` for all peers
    SendFiles {
        to: Option<String>,
        paths: Vec<PathBuf>,
    },
    SendClipboardFiles {
        to: Option<String>,
    },
    CopyFilesToClipboard {
        paths: Vec<PathBuf>,
    },
    RespondToFileOffer {
        fingerprint: String,
        batch: u64,
        accept: bool,
    },
    ListOffers,
    LockAll,
    SetClipboardSyncMode(ClipboardSyncMode),
    SyncClipboardNow,
    PushClipboardToShelf,
    ApplyShelfItem(u64),
    RemoveShelfItem(u64),
    PinShelfItem(u64, bool),
    ClearShelf,
    /// send a small message to one peer, or drop it if the peer is not connected
    SendTo(String, DataMsg),
    Shutdown,
}

/// How long quitting may wait for files that are still being written.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub struct ShareManager {
    commands: Sender<ShareCmd>,
    events: Receiver<ShareEvent>,
    task: JoinHandle<()>,
}

impl ShareManager {
    /// Start listening on TCP `port`. If the port or the clipboard is not available, that is
    /// logged and everything else still works.
    ///
    /// `fingerprint` is the one of this computer's certificate. With `prompt_incoming`, received
    /// files are only saved after the user accepted them.
    pub async fn new(
        port: u16,
        fingerprint: String,
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
        prompt_incoming: bool,
        clipboard_sync_mode: ClipboardSyncMode,
    ) -> Self {
        let clipboard = Clipboard::new()
            .inspect_err(|e| log::warn!("clipboard sync disabled: {e}"))
            .ok();
        let settings = Settings {
            port,
            fingerprint,
            server_config,
            client_config,
            prompt_incoming,
            clipboard_sync_mode,
        };
        Self::start(settings, clipboard)
    }

    /// Like [`ShareManager::new`], but never touches the clipboard of this computer. For tests
    /// that run whole daemons.
    pub fn without_clipboard(
        port: u16,
        fingerprint: String,
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
    ) -> Self {
        let settings = Settings {
            port,
            fingerprint,
            server_config,
            client_config,
            prompt_incoming: false,
            clipboard_sync_mode: ClipboardSyncMode::default(),
        };
        Self::start(settings, None)
    }

    fn start(settings: Settings, clipboard: Option<Clipboard>) -> Self {
        let (event_tx, events) = channel();
        let (commands, command_rx) = channel();
        let task = spawn_local(data_plane::run(settings, clipboard, command_rx, event_tx));
        Self {
            commands,
            events,
            task,
        }
    }

    fn send(&self, command: ShareCmd) {
        let _ = self.commands.send(command);
    }

    /// Connect to `addr`, and reconnect whenever the connection is lost.
    pub fn ensure_peer(&self, addr: SocketAddr) {
        self.send(ShareCmd::EnsurePeer(addr));
    }

    /// Stop dialing `addr`. A connection that already exists stays open.
    pub fn stop_peer(&self, addr: SocketAddr) {
        self.send(ShareCmd::StopPeer(addr));
    }

    /// Close the connection to a peer whose authorization was withdrawn. If there is one,
    /// [`ShareEvent::PeerDisconnected`] follows.
    ///
    /// Withdraw the authorization first. The peer may try to connect again right away, and only
    /// the certificate check in the TLS configs keeps it out.
    pub fn disconnect_peer(&self, fingerprint: String) {
        self.send(ShareCmd::DisconnectPeer(fingerprint));
    }

    pub fn change_port(&self, port: u16) {
        self.send(ShareCmd::ChangePort(port));
    }

    /// Send files to all connected peers.
    pub fn send_files(&self, paths: Vec<PathBuf>) {
        self.send(ShareCmd::SendFiles { to: None, paths });
    }

    /// Send files to the peer with this fingerprint.
    pub fn send_files_to(&self, fingerprint: String, paths: Vec<PathBuf>) {
        let to = Some(fingerprint);
        self.send(ShareCmd::SendFiles { to, paths });
    }

    /// Send the files that the user copied in a file manager to the peer with this fingerprint,
    /// or to all peers.
    pub fn send_clipboard_files(&self, to: Option<String>) {
        self.send(ShareCmd::SendClipboardFiles { to });
    }

    /// Put files on the clipboard, so that they can be pasted in a file manager.
    pub fn copy_files_to_clipboard(&self, paths: Vec<PathBuf>) {
        self.send(ShareCmd::CopyFilesToClipboard { paths });
    }

    /// Save or delete the files from a [`ShareEvent::IncomingFilesPending`]. Saved ones are
    /// reported as [`ShareEvent::FilesReceived`].
    pub fn respond_to_file_offer(&self, fingerprint: String, batch: u64, accept: bool) {
        self.send(ShareCmd::RespondToFileOffer {
            fingerprint,
            batch,
            accept,
        });
    }

    /// Request a [`ShareEvent::FileOffers`] with all files that wait for the user.
    pub fn list_file_offers(&self) {
        self.send(ShareCmd::ListOffers);
    }

    /// Ask all connected peers to lock. This computer is not locked.
    pub fn lock_all(&self) {
        self.send(ShareCmd::LockAll);
    }

    /// Lock the screen of one peer. It is the same message as for all of them.
    pub fn lock_peer(&self, fingerprint: String) {
        self.send(ShareCmd::SendTo(fingerprint, DataMsg::LockAll));
    }

    pub fn set_clipboard_sync_mode(&self, mode: ClipboardSyncMode) {
        self.send(ShareCmd::SetClipboardSyncMode(mode));
    }

    /// Send the clipboard to all peers, whatever the sync mode is.
    pub fn sync_clipboard_now(&self) {
        self.send(ShareCmd::SyncClipboardNow);
    }

    /// Add the clipboard contents to the shelf of this computer and of all connected peers.
    pub fn push_clipboard_to_shelf(&self) {
        self.send(ShareCmd::PushClipboardToShelf);
    }

    /// Put a shelf entry on the clipboard.
    pub fn apply_shelf_item(&self, id: u64) {
        self.send(ShareCmd::ApplyShelfItem(id));
    }

    pub fn remove_shelf_item(&self, id: u64) {
        self.send(ShareCmd::RemoveShelfItem(id));
    }

    /// Pinned entries stay when the shelf is full or cleared.
    pub fn pin_shelf_item(&self, id: u64, pinned: bool) {
        self.send(ShareCmd::PinShelfItem(id, pinned));
    }

    /// Remove all shelf entries that are not pinned.
    pub fn clear_shelf(&self) {
        self.send(ShareCmd::ClearShelf);
    }

    /// Tell a peer where to place this computer on its screen, which is the
    /// [opposite](EdgePosition::opposite) of where that peer sits on ours. A peer that is not
    /// connected does not learn about it later.
    pub fn send_reciprocal_position(&self, fingerprint: String, pos: EdgePosition) {
        self.send(ShareCmd::SendTo(
            fingerprint,
            DataMsg::ReciprocalPosition(pos),
        ));
    }

    /// Tell a connected peer where this computer wants to sit on its screen, and when that was
    /// chosen. Does nothing for a peer that is not connected: the claim is sent again when it
    /// connects.
    pub fn send_position_claim(&self, fingerprint: String, pos: EdgePosition, changed_at: u64) {
        let msg = DataMsg::PositionClaim {
            edge: pos,
            changed_at,
        };
        self.send(ShareCmd::SendTo(fingerprint, msg));
    }

    /// Send one of the messages about the arrangement to a connected peer:
    /// [`DataMsg::SlotClaim`], [`DataMsg::DeskPlace`] or [`DataMsg::DeskMode`].
    pub fn send_layout(&self, fingerprint: String, msg: DataMsg) {
        self.send(ShareCmd::SendTo(fingerprint, msg));
    }

    /// Tell a connected peer the pointer speed of this computer (`of_sender`) or its own one.
    pub fn send_pointer_speed(
        &self,
        fingerprint: String,
        of_sender: bool,
        percent: u16,
        changed_at: u64,
    ) {
        let msg = DataMsg::PointerSpeed {
            of_sender,
            percent,
            changed_at,
        };
        self.send(ShareCmd::SendTo(fingerprint, msg));
    }

    /// Tell a connected peer which system lock keys lock all computers.
    pub fn send_system_lock(&self, fingerprint: String, choice: u8, changed_at: u64) {
        let msg = DataMsg::SystemLock { choice, changed_at };
        self.send(ShareCmd::SendTo(fingerprint, msg));
    }

    /// Tell a connected peer the shortcut for this computer (`of_sender`) or for itself.
    pub fn send_shortcut(
        &self,
        fingerprint: String,
        of_sender: bool,
        shortcut: String,
        changed_at: u64,
    ) {
        let msg = DataMsg::Shortcut {
            of_sender,
            shortcut,
            changed_at,
        };
        self.send(ShareCmd::SendTo(fingerprint, msg));
    }

    /// Tell a connected peer how this computer measures pointer movement.
    pub fn send_pointer_scale(&self, fingerprint: String, scale: PointerScale) {
        self.send(ShareCmd::SendTo(fingerprint, DataMsg::PointerScale(scale)));
    }

    /// Wait for the next event. Never returns after [`Self::terminate`].
    pub async fn event(&mut self) -> ShareEvent {
        match self.events.recv().await {
            Some(event) => event,
            None => std::future::pending().await,
        }
    }

    /// Close all connections and delete received files that were not accepted.
    pub async fn terminate(&mut self) {
        self.send(ShareCmd::Shutdown);
        if timeout(SHUTDOWN_TIMEOUT, &mut self.task).await.is_err() {
            log::warn!("clipboard and file transfer did not stop in time");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel;
    use crate::protocol::read_frame;
    use crate::testing::TlsIdentity;
    use tokio::task::LocalSet;

    #[tokio::test]
    async fn disconnect_peer_closes_a_tls_connection() {
        let test = async {
            let identity = TlsIdentity::generate();
            let peer = channel::bind(0).await.unwrap();
            let port = peer.local_addr().unwrap().port();
            let settings = Settings {
                port: 0,
                fingerprint: "ours".into(),
                server_config: identity.server_config.clone(),
                client_config: identity.client_config,
                prompt_incoming: false,
                clipboard_sync_mode: ClipboardSyncMode::Auto,
            };
            let mut manager = ShareManager::start(settings, None);

            manager.ensure_peer(([127, 0, 0, 1], port).into());
            let accept = channel::accept(&peer, identity.server_config);
            let (conn, event) = tokio::join!(accept, manager.event());
            let mut conn = conn.unwrap();
            let ShareEvent::PeerConnected { fingerprint, .. } = event else {
                panic!("unexpected event: {event:?}");
            };

            manager.disconnect_peer(fingerprint.clone());
            let event = manager.event().await;
            assert!(matches!(event, ShareEvent::PeerDisconnected(fp) if fp == fingerprint));
            while read_frame(&mut conn.read).await.is_ok() {}
        };
        let local = LocalSet::new();
        tokio::time::timeout(Duration::from_secs(10), local.run_until(test))
            .await
            .expect("the connection must be closed");
    }
}
