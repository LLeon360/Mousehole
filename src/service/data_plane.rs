//! The TCP connections to peers that carry the clipboard, files and requests to lock the screen.

use super::{Service, clients::from_edge_pos};
use crate::lock::lock_session;
use mousehole_ipc::{
    ClientHandle, DEFAULT_PORT, FileOffer, FileOfferExpiredReason, FrontendEvent, ShelfItem, Slot,
};
use mousehole_share::{FileOfferExpiredReason as ShareFileOfferExpiredReason, ShareEvent};
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

/// After locking for a peer, further requests are ignored for this long, because each one
/// starts a thread and a process.
const PEER_LOCK_COOLDOWN: Duration = Duration::from_secs(1);

/// What to check if files cannot be sent. A computer that does not authorize this one looks the
/// same from here as one that is turned off.
const NOT_CONNECTED_HINT: &str = "Check that Mousehole is running there, that the two computers \
     have authorized each other, and that no firewall blocks the connection";

impl Service {
    pub(super) fn handle_share_event(&mut self, event: ShareEvent) {
        match event {
            ShareEvent::PeerConnected { fingerprint, addr } => {
                log::info!("data connection opened: {fingerprint} ({addr})");
                self.share_peers.insert(fingerprint.clone(), addr.ip());
                self.update_data_connected();
                // The layout may have changed on either side while the two were apart. The shared
                // map goes first, so that the claim of a position does not come before what it is
                // derived from.
                self.refresh_desk();
                self.send_desk(&fingerprint);
                self.send_keyboard(&fingerprint);
                if let Some(handle) = self.client_of_share_peer(&fingerprint) {
                    self.send_position_claim(handle);
                }
                self.send_pointer_speeds(&fingerprint);
                self.send_shortcuts(&fingerprint);
                self.send_pointer_scale(&fingerprint);
            }
            ShareEvent::PeerDisconnected(fp) => {
                log::info!("data connection closed: {fp}");
                self.share_peers.remove(&fp);
                self.peer_speeds.remove(&fp);
                self.peer_shortcuts.remove(&fp);
                self.update_data_connected();
            }
            ShareEvent::ClipboardTextReceived => log::debug!("clipboard text synced from peer"),
            ShareEvent::ClipboardImageReceived => log::debug!("clipboard image synced from peer"),
            ShareEvent::FilesReceived(paths) => {
                log::info!("received {} file(s) from peer", paths.len());
                self.notify_frontend(FrontendEvent::IncomingFiles(paths));
            }
            ShareEvent::FilesReceiveFailed {
                fingerprint,
                reason,
            } => self.notify_frontend(FrontendEvent::FilesReceiveFailed {
                fingerprint,
                reason,
            }),
            ShareEvent::IncomingFilesPending {
                fingerprint,
                batch,
                files,
                total_bytes,
            } => {
                log::info!(
                    "{} file(s) from {fingerprint} held pending approval",
                    files.len()
                );
                self.notify_frontend(FrontendEvent::IncomingFilesPending {
                    fingerprint,
                    batch,
                    files,
                    total_bytes,
                });
            }
            ShareEvent::FilesSent { count, skipped } => {
                log::info!("sent {count} file(s) to peer(s)");
                self.notify_frontend(FrontendEvent::FilesSent { count, skipped });
            }
            ShareEvent::FilesSendFailed(reason) => {
                log::warn!("send-files failed: {reason}");
                self.notify_frontend(FrontendEvent::FilesSendFailed(reason));
            }
            ShareEvent::ClipboardFailed(message) => {
                self.notify_frontend(FrontendEvent::ClipboardFailed(message));
            }
            ShareEvent::LockRequested => self.lock_for_peer(),
            ShareEvent::ShelfChanged(items) => {
                let items = items.into_iter().map(|i| ShelfItem {
                    id: i.id,
                    kind: i.kind,
                    preview: i.preview,
                    pinned: i.pinned,
                });
                self.shelf = items.collect();
                self.notify_frontend(FrontendEvent::ShelfUpdated(self.shelf.clone()));
            }
            ShareEvent::PointerSpeedReceived {
                fingerprint,
                of_sender,
                percent,
                changed_at,
            } => self.apply_pointer_speed(&fingerprint, of_sender, percent, changed_at),
            ShareEvent::ShortcutReceived {
                fingerprint,
                of_sender,
                shortcut,
                changed_at,
            } => self.apply_shortcut(&fingerprint, of_sender, &shortcut, changed_at),
            ShareEvent::SystemLockReceived {
                fingerprint,
                choice,
                changed_at,
            } => self.apply_system_lock(&fingerprint, choice, changed_at),
            ShareEvent::PointerScaleReceived { fingerprint, scale } => {
                self.apply_pointer_scale(&fingerprint, scale)
            }
            ShareEvent::PositionClaimReceived {
                fingerprint,
                pos,
                changed_at,
            } => {
                let slot = Slot::adjacent(from_edge_pos(pos));
                self.apply_position_claim(&fingerprint, slot, changed_at)
            }
            ShareEvent::SlotClaimReceived {
                fingerprint,
                x,
                y,
                changed_at,
            } => self.apply_position_claim(&fingerprint, Slot::new(x, y), changed_at),
            ShareEvent::KeyTranslationReceived {
                fingerprint,
                from_mac,
                value,
                changed_at,
            } => self.apply_key_translation(&fingerprint, from_mac, value, changed_at),
            ShareEvent::DeskModeReceived {
                fingerprint,
                shared,
                changed_at,
            } => self.apply_desk_mode(&fingerprint, shared, changed_at),
            ShareEvent::DeskPlaceReceived {
                fingerprint,
                computer,
                x,
                y,
                changed_at,
            } => self.apply_desk_place(&fingerprint, computer, Slot::new(x, y), changed_at),
            ShareEvent::ReciprocalPositionReceived { fingerprint, pos } => {
                self.apply_position_from_peer(&fingerprint, pos);
            }
            ShareEvent::FileOffers(offers) => {
                let offers = offers.into_iter().map(|o| FileOffer {
                    fingerprint: o.fingerprint,
                    batch: o.batch,
                    files: o.files,
                    total_bytes: o.total_bytes,
                });
                self.notify_frontend(FrontendEvent::FileOffers(offers.collect()));
            }
            ShareEvent::FileOfferExpired {
                fingerprint,
                batch,
                reason,
            } => {
                let reason = match reason {
                    ShareFileOfferExpiredReason::TimedOut => FileOfferExpiredReason::TimedOut,
                    ShareFileOfferExpiredReason::PeerDisconnected => {
                        FileOfferExpiredReason::PeerDisconnected
                    }
                };
                log::debug!("held file offer {batch} from {fingerprint} expired ({reason:?})");
                self.notify_frontend(FrontendEvent::FileOfferExpired {
                    fingerprint,
                    batch,
                    reason,
                });
            }
        }
    }

    /// Dial the current addresses of a client, and stop dialing those it no longer has.
    pub(super) fn ensure_share_peer(&mut self, handle: ClientHandle) {
        let current = self.share_addrs(handle);
        let previous = self.share_dialed.remove(&handle).unwrap_or_default();
        for addr in previous.difference(&current) {
            self.share.stop_peer(*addr);
        }
        for addr in &current {
            self.share.ensure_peer(*addr);
        }
        if !current.is_empty() {
            self.share_dialed.insert(handle, current);
        }
    }

    /// Stop dialing a client. A connection that is already open stays open.
    pub(super) fn stop_share_peer(&mut self, handle: ClientHandle) {
        for addr in self.share_dialed.remove(&handle).unwrap_or_default() {
            self.share.stop_peer(addr);
        }
    }

    /// All addresses the client may have. Not only the one where it takes input at the moment,
    /// because nothing would dial the others when it moves to one of them.
    fn share_addrs(&self, handle: ClientHandle) -> HashSet<SocketAddr> {
        let port = self.client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let ips = self.client_manager.get_ips(handle).unwrap_or_default();
        ips.into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect()
    }

    /// Tell the frontends which clients have a connection. Has to be called whenever a
    /// connection, the list of clients or the addresses of a client change.
    pub(super) fn update_data_connected(&mut self) {
        let changed = self.client_manager.update_data_connected(&self.share_peers);
        for &handle in &changed {
            self.broadcast_client(handle);
        }
        self.adopt_known_peer_speeds(&changed);
        self.adopt_known_peer_shortcuts(&changed);
        if !changed.is_empty() {
            self.refresh_desk();
        }
        self.update_pointer_suggestions();
    }

    /// The certificate fingerprint of the client, if it is connected.
    pub(super) fn share_peer(&self, handle: ClientHandle) -> Option<String> {
        self.client_manager
            .peer_of_client(handle, &self.share_peers)
    }

    /// Like [`Self::share_peer`], but tells the user that the files cannot be sent if there is
    /// no connection. They must not go to the other peers instead.
    fn share_peer_for_files(&mut self, handle: ClientHandle) -> Option<String> {
        let peer = self.share_peer(handle);
        if peer.is_none() {
            log::warn!("cannot send files: client {handle} not connected on the data plane");
            self.notify_frontend(FrontendEvent::FilesSendFailed(format!(
                "that computer is not connected. {NOT_CONNECTED_HINT}"
            )));
        }
        peer
    }

    /// Whether any peer is connected. Tells the user that files cannot be sent if not.
    fn any_peer_for_files(&mut self) -> bool {
        let connected = !self.share_peers.is_empty();
        if !connected {
            log::warn!("cannot send files: no computer connected on the data plane");
            self.notify_frontend(FrontendEvent::FilesSendFailed(format!(
                "no other computer is connected. {NOT_CONNECTED_HINT}"
            )));
        }
        connected
    }

    /// Send files to all connected peers.
    pub(super) fn send_files(&mut self, paths: Vec<PathBuf>) {
        if self.any_peer_for_files() {
            self.share.send_files(paths);
        }
    }

    pub(super) fn send_clipboard_files(&mut self) {
        if self.any_peer_for_files() {
            self.share.send_clipboard_files(None);
        }
    }

    pub(super) fn send_files_to(&mut self, handle: ClientHandle, paths: Vec<PathBuf>) {
        if let Some(fp) = self.share_peer_for_files(handle) {
            self.share.send_files_to(fp, paths);
        }
    }

    pub(super) fn send_clipboard_files_to(&mut self, handle: ClientHandle) {
        if let Some(fp) = self.share_peer_for_files(handle) {
            self.share.send_clipboard_files(Some(fp));
        }
    }

    /// Lock the screen of this computer and of all connected peers.
    pub(super) fn lock_all(&self) {
        log::info!("lock-all requested: locking peers and this machine");
        self.share.lock_all();
        spawn_blocking(lock_session);
    }

    /// Lock the screen of one client.
    pub(super) fn lock_client(&self, handle: ClientHandle) {
        match self.share_peer(handle) {
            Some(peer) => self.share.lock_peer(peer),
            None => log::warn!("cannot lock client {handle}: not connected on the data plane"),
        }
    }

    fn lock_for_peer(&mut self) {
        if self
            .last_peer_lock
            .is_some_and(|t| t.elapsed() < PEER_LOCK_COOLDOWN)
        {
            log::debug!("lock-all: ignoring peer lock within cooldown");
            return;
        }
        self.last_peer_lock = Some(Instant::now());
        log::info!("lock-all: peer requested lock; locking this machine");
        spawn_blocking(lock_session);
    }
}
