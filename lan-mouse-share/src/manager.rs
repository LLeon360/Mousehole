//! [`ShareManager`] owns the data-plane: a TLS listener, outbound dialing,
//! per-peer reliable connections, and automatic clipboard synchronization.
//!
//! It runs as a single `spawn_local` task (the whole service is single-threaded,
//! see `main.rs`) and surfaces [`ShareEvent`]s that the service drains from its
//! `tokio::select!` loop, mirroring how `Capture`/`Emulation` are integrated.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::{ClientConfig, ServerConfig};
use tokio::sync::mpsc as bounded;
use tokio::task::{JoinHandle, spawn_local};

use crate::channel as transport;
use crate::channel::Connection;
use crate::clipboard::{Clipboard, Image};
use crate::clipboard_files::FileClipboardError;
use crate::protocol::{self, DataMsg, EdgePosition, ShelfContent};
use crate::shelf::{self, Shelf};
use crate::transfer::{self, IncomingBatch};

/// how often the local clipboard is polled for changes, and the tick on which
/// desired-but-unconnected peers are re-dialed (subject to per-peer backoff)
const POLL_INTERVAL: Duration = Duration::from_millis(700);
/// first delay after a failed dial before it is re-armed on a poll tick
const DIAL_BACKOFF_MIN: Duration = Duration::from_secs(1);
/// cap on the exponential per-peer dial backoff, so a peer that is simply
/// offline is retried at most this often (rather than giving up entirely)
const DIAL_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Grace window after a connection is registered during which a *more canonical*
/// duplicate may still replace it, so a simultaneous mutual dial converges onto
/// one socket. Once a connection has survived this long it is treated as the
/// live one and any later duplicate is dropped instead of tearing it down — this
/// is what stops the connect/disconnect flap.
const DEDUP_GRACE: Duration = Duration::from_millis(750);
/// A `Ping` is enqueued to every peer on each poll tick; if no frame (a `Pong`,
/// or any real traffic) is received from a peer within this window the
/// connection is declared dead and torn down, flipping status and driving a
/// reconnect. Comfortably larger than several `POLL_INTERVAL`s so a single
/// dropped ping doesn't cause a false disconnect.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(6);
/// how long a fully-received batch waits for the user's accept/decline in
/// `accept_files = prompt` mode before it is auto-declined and removed from
/// disk. Bounds the disk a peer can tie up while the prompt is unanswered (e.g.
/// the frontend is closed).
const HELD_BATCH_TTL: Duration = Duration::from_secs(120);

/// Whether local clipboard changes are broadcast to peers automatically.
///
/// In [`ClipboardSyncMode::Manual`] the local clipboard is still polled (so the
/// last-seen hashes stay current and switching back to `Auto` doesn't re-send
/// unchanged content), but changes are *not* transmitted until the user issues
/// an explicit [`ShareManager::sync_clipboard_now`]. Inbound clipboard from
/// peers is always applied regardless of this mode — it only gates *outbound*
/// sync. This is a privacy control: auto-sync silently leaks whatever you copy
/// (passwords, tokens) to every peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardSyncMode {
    /// broadcast every local clipboard change to peers (default)
    #[default]
    Auto,
    /// only broadcast on an explicit user action
    Manual,
}

/// Events surfaced to the service for logging / frontend notification.
#[derive(Debug, Clone)]
pub enum ShareEvent {
    /// a reliable channel to the peer with this fingerprint was established;
    /// `addr` is the peer's socket address (used to correlate a connected peer
    /// with a configured client for directed sends)
    PeerConnected {
        fingerprint: String,
        addr: SocketAddr,
    },
    /// the reliable channel to this peer was closed
    PeerDisconnected(String),
    /// remote clipboard text was applied locally
    ClipboardTextReceived,
    /// remote clipboard image was applied locally
    ClipboardImageReceived,
    /// a batch of files was received and written to disk
    FilesReceived(Vec<PathBuf>),
    /// a batch was fully received but is held pending the user's decision
    /// (`accept_files = prompt`); the frontend should prompt and answer via
    /// [`ShareManager::respond_to_file_offer`]
    IncomingFilesPending {
        fingerprint: String,
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    },
    /// an outbound batch finished streaming to peers (`count` files)
    FilesSent { count: usize },
    /// an outbound batch failed to stream (e.g. a file became unreadable)
    FilesSendFailed(String),
    /// a peer asked us to lock this machine's session
    LockRequested,
    /// the clipboard shelf changed (item pushed/removed/pinned, locally or from
    /// a peer). Carries a snapshot of the current entries, newest first.
    ShelfChanged(Vec<ShelfItemInfo>),
    /// the peer with this fingerprint told us where it wants to sit on our
    /// screen. The service applies `pos` to that peer's client without
    /// echoing it back, so both machines converge on the same shared edge.
    ReciprocalPositionReceived {
        fingerprint: String,
        pos: EdgePosition,
    },
    /// snapshot of the offers currently held awaiting the user's accept/decline
    /// decision (`accept_files = prompt`), in reply to [`ShareManager::list_file_offers`].
    /// Lets a headless responder enumerate what is pending.
    FileOffers(Vec<HeldOffer>),
}

/// A file offer held pending the user's accept/decline decision
/// (`accept_files = prompt`).
#[derive(Debug, Clone)]
pub struct HeldOffer {
    /// SHA-256 certificate fingerprint of the sending peer
    pub fingerprint: String,
    /// per-peer batch id identifying this offer
    pub batch: u64,
    /// the (sanitized) names of the files on offer
    pub files: Vec<String>,
    /// total declared size of the batch, in bytes
    pub total_bytes: u64,
}

/// Frontend-facing description of one shelf entry (never the raw image bytes).
#[derive(Debug, Clone)]
pub struct ShelfItemInfo {
    pub id: u64,
    /// `"text"` or `"image"`
    pub kind: String,
    /// short one-line preview
    pub preview: String,
    pub pinned: bool,
}

enum ShareCmd {
    /// ensure a reliable channel to `addr` exists (dial if necessary, and keep
    /// re-dialing with backoff until it does)
    EnsurePeer(SocketAddr),
    /// stop re-dialing `addr` (the client was deactivated / removed). Any live
    /// connection is left intact until it drops on its own.
    StopPeer(SocketAddr),
    /// rebind the inbound TCP listener to a new port (follows the input plane)
    ChangePort(u16),
    /// stream the given files to every connected peer
    SendFiles(Vec<PathBuf>),
    /// stream the given files only to the peer with this fingerprint
    SendFilesTo(String, Vec<PathBuf>),
    /// answer a held incoming file offer (`accept_files = prompt`)
    RespondToFileOffer {
        fingerprint: String,
        batch: u64,
        accept: bool,
    },
    /// snapshot the currently-held file offers back via [`ShareEvent::FileOffers`]
    ListOffers,
    /// broadcast a lock request to every connected peer
    LockAll,
    /// read the file list off the OS clipboard and stream it (`None` =>
    /// broadcast, `Some(fingerprint)` => directed). The blocking clipboard read
    /// runs on a worker thread so it never stalls the event loop.
    SendClipboardFiles { to: Option<String> },
    /// place already-received files back onto the OS clipboard for "paste as
    /// files" (the received-files tray Copy action). The blocking clipboard
    /// write runs on a worker thread.
    CopyFilesToClipboard { paths: Vec<PathBuf> },
    /// switch automatic vs on-demand outbound clipboard sync
    SetClipboardSyncMode(ClipboardSyncMode),
    /// broadcast the current clipboard contents now (on-demand trigger)
    SyncClipboardNow,
    /// push the current local clipboard contents onto the shelf and broadcast
    PushClipboardToShelf,
    /// place the shelf entry with this id onto the local clipboard
    ApplyShelfItem(u64),
    /// remove the shelf entry with this id
    RemoveShelfItem(u64),
    /// pin/unpin the shelf entry with this id (protect from eviction)
    PinShelfItem(u64, bool),
    /// clear all non-pinned shelf entries
    ClearShelf,
    /// tell the peer with this fingerprint where it should place us on its
    /// screen, so both sides agree on the shared edge
    SendReciprocalPosition(String, EdgePosition),
    /// shut the data plane down
    Shutdown,
}

/// Result of an outbound dial attempt or an accepted inbound connection.
enum Established {
    Conn(Connection, bool /* dialed by us */),
    DialFailed(SocketAddr),
}

/// Bound on a peer's outbound *bulk* writer queue (file chunks). Caps how much
/// encoded data may sit buffered for one (possibly slow) peer: a streaming file
/// send `await`s a full queue (backpressure onto the file reader) instead of
/// buffering the whole batch in memory.
/// 32 × 64 KiB chunks ≈ 2 MiB worst-case per peer.
const PEER_QUEUE_BOUND: usize = 32;
/// Bound on a peer's outbound *control* writer queue (clipboard). Kept small and
/// separate from the bulk file queue so latency-sensitive clipboard updates never
/// queue behind a multi-megabyte file transfer (head-of-line blocking). Clipboard
/// is latest-wins, so a tiny depth is plenty; broadcasts drop rather than block.
const CONTROL_QUEUE_BOUND: usize = 8;

/// Per-peer exponential backoff for re-dialing. Kept keyed by dial address in
/// the main loop; reset once a connection to that address establishes.
struct DialBackoff {
    /// earliest instant the next dial to this address may be started
    next_attempt: Instant,
    /// current delay, doubled on each consecutive failure up to `DIAL_BACKOFF_MAX`
    delay: Duration,
}

struct Peer {
    // Two priority classes share the peer's single TLS stream via separate
    // bounded queues, drained by one writer that prefers `control_tx`. This keeps
    // a clipboard update from waiting behind a large file transfer's chunks: it
    // overtakes at the next frame boundary instead of behind the whole batch.
    // Shared payloads (e.g. large clipboard images) are wrapped in `Arc` so a
    // broadcast to N peers clones the pointer, not the bytes.
    /// high-priority queue: clipboard / control messages
    control_tx: bounded::Sender<Arc<DataMsg>>,
    /// bulk queue: file-transfer messages (offer/chunk/end), backpressured
    bulk_tx: bounded::Sender<Arc<DataMsg>>,
    /// whether this connection was dialed by us (vs. accepted)
    dialed: bool,
    /// monotonic id distinguishing this connection from an earlier, superseded
    /// one to the same fingerprint, so a stale reader task can't tear down its
    /// replacement (see [`register_connection`]).
    id: u64,
    /// address we dialed for this peer, if any — used to avoid redundant dials
    /// to an already-connected peer.
    addr: Option<SocketAddr>,
    /// the peer's real IP (source IP of the socket, dialed or inbound). Used to
    /// suppress redundant outbound dials to a peer we already have a live
    /// connection to, even when that connection is inbound-only.
    remote_ip: IpAddr,
    /// when this connection was registered, for the dedup grace window.
    since: Instant,
    /// last instant any frame was received on this connection (incl. `Pong`).
    /// A connection with no inbound frame for `HEARTBEAT_TIMEOUT` is considered
    /// dead even if the socket never closed (silent peer death).
    last_seen: Instant,
    /// whether the peer negotiated the data-plane heartbeat ALPN, i.e. it
    /// understands `DataMsg::Ping`/`Pong`. Only such peers are probed and
    /// heartbeat-timed-out; an older peer (no ALPN) is never sent a `Ping` it
    /// couldn't decode, so mixed-version connections stay up.
    heartbeat_capable: bool,
}

/// Handle to the data-plane task. Cheap to construct; never fails the daemon
/// (clipboard / port-bind problems just disable the relevant capability).
pub struct ShareManager {
    cmd_tx: Sender<ShareCmd>,
    event_rx: Receiver<ShareEvent>,
    /// kept alive so [`ShareManager::event`] pends (instead of returning
    /// `None`) when the data plane is idle or disabled.
    _event_tx: Sender<ShareEvent>,
    _task: Option<JoinHandle<()>>,
}

impl ShareManager {
    /// Start the data plane on `port` (TCP). `fingerprint` is this device's own
    /// certificate fingerprint, used to break ties on simultaneous mutual dials.
    pub async fn new(
        port: u16,
        fingerprint: String,
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
        prompt_incoming: bool,
        clipboard_sync_mode: ClipboardSyncMode,
    ) -> Self {
        let (event_tx, event_rx) = channel::<ShareEvent>();
        let (cmd_tx, cmd_rx) = channel::<ShareCmd>();

        let clipboard = match Clipboard::new() {
            Ok(c) => Some(c),
            Err(e) => {
                log::warn!("clipboard sync disabled: {e}");
                None
            }
        };

        let task = spawn_local(run(
            port,
            fingerprint,
            server_config,
            client_config,
            clipboard,
            prompt_incoming,
            clipboard_sync_mode,
            cmd_rx,
            event_tx.clone(),
        ));

        Self {
            cmd_tx,
            event_rx,
            _event_tx: event_tx,
            _task: Some(task),
        }
    }

    /// Ensure a reliable channel to `addr` exists (dials if not already, and
    /// keeps re-dialing with backoff until one is established).
    pub fn ensure_peer(&self, addr: SocketAddr) {
        let _ = self.cmd_tx.send(ShareCmd::EnsurePeer(addr));
    }

    /// Stop re-dialing `addr` (e.g. its client was deactivated or removed). A
    /// live connection is left intact until it drops on its own.
    pub fn stop_peer(&self, addr: SocketAddr) {
        let _ = self.cmd_tx.send(ShareCmd::StopPeer(addr));
    }

    /// Stream `paths` to every currently connected peer. In the common
    /// one-to-one pairing this is the single peer you are sharing with.
    pub fn send_files(&self, paths: Vec<PathBuf>) {
        let _ = self.cmd_tx.send(ShareCmd::SendFiles(paths));
    }

    /// Stream `paths` only to the peer whose certificate fingerprint matches
    /// `fingerprint` (directed quickshare to a specific client).
    pub fn send_files_to(&self, fingerprint: String, paths: Vec<PathBuf>) {
        let _ = self.cmd_tx.send(ShareCmd::SendFilesTo(fingerprint, paths));
    }

    /// Answer a held incoming file offer (see
    /// [`ShareEvent::IncomingFilesPending`]). `accept = true` publishes the
    /// batch and surfaces it as [`ShareEvent::FilesReceived`]; `false` discards
    /// it, leaving nothing on disk.
    pub fn respond_to_file_offer(&self, fingerprint: String, batch: u64, accept: bool) {
        let _ = self.cmd_tx.send(ShareCmd::RespondToFileOffer {
            fingerprint,
            batch,
            accept,
        });
    }

    /// Request a snapshot of the offers currently held awaiting a decision
    /// (`accept_files = prompt`); it is delivered as a [`ShareEvent::FileOffers`].
    /// Used by headless responders to list what is pending.
    pub fn list_file_offers(&self) {
        let _ = self.cmd_tx.send(ShareCmd::ListOffers);
    }

    /// Broadcast a [`DataMsg::LockAll`] to every connected peer, asking each to
    /// lock its own session. Locking the *local* machine is the caller's
    /// responsibility (see `Service`), so this only covers the remote peers.
    pub fn lock_all(&self) {
        let _ = self.cmd_tx.send(ShareCmd::LockAll);
    }

    /// Read the files currently on the OS clipboard and stream them — to every
    /// connected peer when `to` is `None`, or to the peer with the given
    /// fingerprint otherwise ("copy files to send"). The clipboard read happens
    /// on the data-plane task (on a blocking worker thread), keeping the
    /// potentially-blocking syscall off the service's event loop.
    pub fn send_clipboard_files(&self, to: Option<String>) {
        let _ = self.cmd_tx.send(ShareCmd::SendClipboardFiles { to });
    }

    /// Place already-received files back onto the OS clipboard for "paste as
    /// files" in the native file manager (the received-files tray's Copy
    /// action). Reuses the verified [`clipboard_files::set_files`] path; the
    /// write runs on a blocking worker so the event loop is never stalled.
    pub fn copy_files_to_clipboard(&self, paths: Vec<PathBuf>) {
        let _ = self.cmd_tx.send(ShareCmd::CopyFilesToClipboard { paths });
    }

    /// Rebind the inbound TCP listener to `port`, keeping the data plane on the
    /// same port number as the input plane after a port change.
    pub fn change_port(&self, port: u16) {
        let _ = self.cmd_tx.send(ShareCmd::ChangePort(port));
    }

    /// Switch between automatic and on-demand outbound clipboard sync.
    pub fn set_clipboard_sync_mode(&self, mode: ClipboardSyncMode) {
        let _ = self.cmd_tx.send(ShareCmd::SetClipboardSyncMode(mode));
    }

    /// Broadcast the clipboard's current contents to all peers right now,
    /// regardless of the sync mode (the on-demand trigger).
    pub fn sync_clipboard_now(&self) {
        let _ = self.cmd_tx.send(ShareCmd::SyncClipboardNow);
    }

    /// Push the current local clipboard contents onto the shelf and broadcast
    /// the item to connected peers. The user-driven counterpart to live sync.
    pub fn push_clipboard_to_shelf(&self) {
        let _ = self.cmd_tx.send(ShareCmd::PushClipboardToShelf);
    }

    /// Place the shelf entry with `id` onto the local clipboard.
    pub fn apply_shelf_item(&self, id: u64) {
        let _ = self.cmd_tx.send(ShareCmd::ApplyShelfItem(id));
    }

    /// Remove the shelf entry with `id`.
    pub fn remove_shelf_item(&self, id: u64) {
        let _ = self.cmd_tx.send(ShareCmd::RemoveShelfItem(id));
    }

    /// Pin/unpin the shelf entry with `id` (pinned items survive eviction).
    pub fn pin_shelf_item(&self, id: u64, pinned: bool) {
        let _ = self.cmd_tx.send(ShareCmd::PinShelfItem(id, pinned));
    }

    /// Remove all non-pinned shelf entries.
    pub fn clear_shelf(&self) {
        let _ = self.cmd_tx.send(ShareCmd::ClearShelf);
    }

    /// Tell the peer with `fingerprint` where it should place *us* on its
    /// screen, so both machines agree on their shared edge. Best-effort:
    /// if the peer is not connected the update is simply dropped (each side's
    /// own position still applies locally). Callers pass the *opposite* of the
    /// position they just set for that peer.
    pub fn send_reciprocal_position(&self, fingerprint: String, pos: EdgePosition) {
        let _ = self
            .cmd_tx
            .send(ShareCmd::SendReciprocalPosition(fingerprint, pos));
    }

    /// Await the next data-plane event (pends forever when idle/disabled).
    pub async fn event(&mut self) -> ShareEvent {
        match self.event_rx.recv().await {
            Some(e) => e,
            None => std::future::pending().await,
        }
    }

    /// Request shutdown of the data-plane task.
    pub fn terminate(&self) {
        let _ = self.cmd_tx.send(ShareCmd::Shutdown);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    port: u16,
    our_fingerprint: String,
    server_config: Arc<ServerConfig>,
    client_config: Arc<ClientConfig>,
    clipboard: Option<Clipboard>,
    prompt_incoming: bool,
    clipboard_sync_mode: ClipboardSyncMode,
    mut cmd_rx: Receiver<ShareCmd>,
    event_tx: Sender<ShareEvent>,
) {
    // channel carrying established/failed connections back to this loop
    let (conn_tx, mut conn_rx) = channel::<Established>();
    // channel carrying inbound frames, tagged with the connection id that
    // produced them (None == that connection closed)
    let (inbound_tx, mut inbound_rx) = channel::<(String, u64, Option<DataMsg>)>();

    // (re)bindable accept loop; `None` while no listener could be bound
    let mut accept_task = spawn_accept(port, server_config.clone(), conn_tx.clone()).await;

    let mut peers: HashMap<String, Peer> = HashMap::new();
    // addresses with an in-flight dial
    let mut connecting: HashSet<SocketAddr> = HashSet::new();
    // addresses of peers we already dialed and connected to
    let mut connected: HashSet<SocketAddr> = HashSet::new();
    // addresses we want to keep a data-plane connection to: re-dialed on each
    // poll tick (with per-address backoff) until connected, so a peer that was
    // offline at startup or dropped later reconnects without an app restart
    let mut desired: HashSet<SocketAddr> = HashSet::new();
    // per-address exponential backoff for those re-dials
    let mut backoff: HashMap<SocketAddr, DialBackoff> = HashMap::new();
    // per-representation hashes of the last clipboard content sent or received,
    // to avoid echoing
    let mut clip = ClipHashes::default();
    // whether local clipboard changes are auto-broadcast (vs. on-demand only)
    let mut clip_mode = clipboard_sync_mode;
    // the explicit-push clipboard shelf (see `crate::shelf`)
    let mut shelf = Shelf::default();
    // monotonic source of per-connection ids
    let mut next_id: u64 = 0;
    // in-progress inbound file transfers, keyed by (peer fingerprint, batch id)
    let mut batches: HashMap<(String, u64), IncomingBatch> = HashMap::new();
    // fully-received, verified batches awaiting the user's accept/decision in
    // `accept_files = prompt` mode; keyed identically to `batches`. The
    // `Instant` is the receipt time, used to expire unanswered prompts.
    //
    // Cleanup happens at exactly three sites, all via the idempotent
    // `held.remove(&key)` (single-threaded `spawn_local`, so no races): (1) the
    // user's `RespondToFileOffer` (accept → `commit`, decline → `abort`),
    // (2) TTL expiry in the `poll.tick()` branch, and (3) peer teardown in
    // `abort_peer_transfers`. A new cleanup path MUST also drop/`abort` the held
    // batch so its staged `.part` files don't leak.
    let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
    // base directory received files are written into
    let dest_dir = transfer::received_dir();
    // monotonic source of outbound batch ids
    let mut next_batch: u64 = 0;

    // results of `SendClipboardFiles` clipboard reads, sent back from a blocking
    // worker thread (so a `tokio` channel, not the loop-local one)
    let (clip_read_tx, mut clip_read_rx) =
        bounded::unbounded_channel::<(Option<String>, Result<Vec<PathBuf>, FileClipboardError>)>();

    let mut poll = tokio::time::interval(POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(ShareCmd::EnsurePeer(addr)) => {
                    desired.insert(addr);
                    maybe_dial(
                        addr,
                        &mut connecting,
                        &connected,
                        &peers,
                        &mut backoff,
                        &client_config,
                        &conn_tx,
                        Instant::now(),
                    );
                }
                Some(ShareCmd::StopPeer(addr)) => {
                    desired.remove(&addr);
                    backoff.remove(&addr);
                }
                Some(ShareCmd::ChangePort(new_port)) => {
                    if let Some(task) = accept_task.take() {
                        task.abort();
                    }
                    accept_task =
                        spawn_accept(new_port, server_config.clone(), conn_tx.clone()).await;
                }
                Some(ShareCmd::SendFiles(paths)) => {
                    dispatch_send(None, paths, &peers, &mut next_batch, &event_tx);
                }
                Some(ShareCmd::SendFilesTo(fp, paths)) => {
                    dispatch_send(Some(fp), paths, &peers, &mut next_batch, &event_tx);
                }
                Some(ShareCmd::SendClipboardFiles { to }) => {
                    // read the clipboard on a blocking worker (the Linux helpers
                    // shell out to wl-paste/xclip) and hand the result back to
                    // this loop, which owns `peers`, via `clip_read_tx`.
                    let clip_read_tx = clip_read_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = clip_read_tx.send((to, crate::clipboard_files::get_files()));
                    });
                }
                Some(ShareCmd::CopyFilesToClipboard { paths }) => {
                    // re-publish already-received files for "paste as files";
                    // reuses the same best-effort, off-loop write as the
                    // on-completion clipboard placement.
                    place_received_files(&paths);
                }
                Some(ShareCmd::RespondToFileOffer { fingerprint, batch, accept }) => {
                    let key = (fingerprint, batch);
                    match held.remove(&key) {
                        Some((b, _)) => {
                            if accept {
                                match b.commit().await {
                                    Ok(paths) => {
                                        log::info!(
                                            "accepted {} held file(s) from {}",
                                            paths.len(), key.0,
                                        );
                                        place_received_files(&paths);
                                        let _ = event_tx.send(ShareEvent::FilesReceived(paths));
                                    }
                                    Err(e) => log::warn!(
                                        "accepted file offer from {} failed to commit: {e}",
                                        key.0,
                                    ),
                                }
                            } else {
                                log::info!("declined file offer {} from {}", key.1, key.0);
                                b.abort().await;
                            }
                        }
                        None => log::debug!(
                            "response for unknown/expired file offer {} from {}",
                            key.1, key.0,
                        ),
                    }
                }
                Some(ShareCmd::ListOffers) => {
                    let mut offers: Vec<HeldOffer> = held
                        .iter()
                        .map(|((fingerprint, batch), (b, _))| HeldOffer {
                            fingerprint: fingerprint.clone(),
                            batch: *batch,
                            files: b.file_names(),
                            total_bytes: b.total_bytes(),
                        })
                        .collect();
                    // `held` is a HashMap (non-deterministic iteration); sort so
                    // repeated `accept-files list` calls show a stable order.
                    offers.sort_by(|a, b| {
                        (&a.fingerprint, a.batch).cmp(&(&b.fingerprint, b.batch))
                    });
                    let _ = event_tx.send(ShareEvent::FileOffers(offers));
                }
                Some(ShareCmd::LockAll) => {
                    if peers.is_empty() {
                        log::warn!("lock-all: no connected peer to notify");
                    } else {
                        log::info!("lock-all: broadcasting lock to {} peer(s)", peers.len());
                        // `LockAll` is a one-shot command with no re-sync (unlike
                        // clipboard), so we must not drop it when a peer's queue is
                        // momentarily full (e.g. mid file-transfer). Use the
                        // high-priority control queue and `await` each send on a
                        // spawned task — this applies backpressure instead of
                        // dropping, and never blocks the service loop. A closed
                        // peer just errors out.
                        let msg = Arc::new(DataMsg::LockAll);
                        let targets: Vec<bounded::Sender<Arc<DataMsg>>> =
                            peers.values().map(|p| p.control_tx.clone()).collect();
                        spawn_local(async move {
                            for t in &targets {
                                let _ = t.send(Arc::clone(&msg)).await;
                            }
                        });
                    }
                }
                Some(ShareCmd::SetClipboardSyncMode(mode)) => {
                    if clip_mode != mode {
                        log::info!("clipboard sync mode -> {mode:?}");
                        clip_mode = mode;
                    }
                }
                Some(ShareCmd::SyncClipboardNow) => {
                    let mut dead = Vec::new();
                    sync_clipboard_now(
                        &clipboard,
                        &mut peers,
                        &mut connected,
                        &mut clip,
                        &event_tx,
                        &mut dead,
                    )
                    .await;
                    for fp in dead {
                        abort_peer_transfers(&fp, &mut batches, &mut held).await;
                    }
                }
                Some(ShareCmd::PushClipboardToShelf) => {
                    let mut dead = Vec::new();
                    push_clipboard_to_shelf(
                        &clipboard,
                        &mut shelf,
                        &mut peers,
                        &mut connected,
                        &mut clip,
                        &event_tx,
                        &mut dead,
                    )
                    .await;
                    for fp in dead {
                        abort_peer_transfers(&fp, &mut batches, &mut held).await;
                    }
                }
                Some(ShareCmd::ApplyShelfItem(id)) => {
                    apply_shelf_item(&clipboard, &shelf, &mut clip, id).await
                }
                Some(ShareCmd::RemoveShelfItem(id)) => {
                    if shelf.remove(id) {
                        emit_shelf_changed(&shelf, &event_tx);
                    }
                }
                Some(ShareCmd::PinShelfItem(id, pinned)) => {
                    if shelf.set_pinned(id, pinned) {
                        emit_shelf_changed(&shelf, &event_tx);
                    }
                }
                Some(ShareCmd::ClearShelf) => {
                    if shelf.clear() {
                        emit_shelf_changed(&shelf, &event_tx);
                    }
                }
                Some(ShareCmd::SendReciprocalPosition(fp, pos)) => {
                    // Directed control message: goes on the peer's high-priority
                    // control queue (never behind file chunks). Best-effort —
                    // an unconnected/full/dead peer simply misses it and re-syncs
                    // on the next local position change.
                    match peers.get(&fp) {
                        Some(peer) => {
                            let msg = Arc::new(DataMsg::ReciprocalPosition(pos));
                            match peer.control_tx.try_send(msg) {
                                Ok(()) => {}
                                Err(bounded::error::TrySendError::Full(_)) => log::debug!(
                                    "peer {fp} control queue full; dropping position update"
                                ),
                                Err(bounded::error::TrySendError::Closed(_)) => {
                                    // Writer task gone → socket dead; drop the peer
                                    // (the poll-tick re-dial will reconnect it) and
                                    // discard its in-flight/held transfers so staged
                                    // `.part` files don't linger until the TTL, as
                                    // every other `remove_peer` site does.
                                    remove_peer(&fp, &mut peers, &mut connected, &event_tx);
                                    abort_peer_transfers(&fp, &mut batches, &mut held).await;
                                }
                            }
                        }
                        None => log::debug!("reciprocal-position: peer {fp} not connected"),
                    }
                }
                Some(ShareCmd::Shutdown) | None => break,
            },
            clip_read = clip_read_rx.recv() => if let Some((to, result)) = clip_read {
                match result {
                    Ok(paths) => dispatch_send(to, paths, &peers, &mut next_batch, &event_tx),
                    Err(e) => {
                        log::warn!("copy-files-to-send: {e}");
                        let _ = event_tx.send(ShareEvent::FilesSendFailed(format!(
                            "no files on the clipboard to send ({e})"
                        )));
                    }
                }
            },
            established = conn_rx.recv() => match established {
                Some(Established::Conn(conn, dialed)) => {
                    connecting.remove(&conn.peer);
                    // a connection to this address (or the peer behind it) now
                    // exists — reset its dial backoff
                    backoff.remove(&conn.peer);
                    let id = next_id;
                    next_id += 1;
                    register_connection(
                        conn, dialed, id, &our_fingerprint,
                        &mut peers, &mut connected, &inbound_tx, &event_tx,
                        Instant::now(),
                    );
                }
                Some(Established::DialFailed(addr)) => {
                    connecting.remove(&addr);
                    // arm/extend the backoff so the poll-tick re-dial waits
                    // increasingly long for a peer that's simply offline,
                    // rather than either giving up or hammering it.
                    bump_backoff(&mut backoff, addr, Instant::now());
                }
                None => {}
            },
            inbound = inbound_rx.recv() => {
                if let Some((fp, id, msg)) = inbound {
                    match msg {
                        None => {
                            // only act on a disconnect from the *current* connection;
                            // a superseded connection's reader is ignored.
                            if peers.get(&fp).is_some_and(|p| p.id == id) {
                                // reconnect (for peers we dialed) is handled by
                                // the poll-tick re-dial via `desired`.
                                remove_peer(&fp, &mut peers, &mut connected, &event_tx);
                                // drop this peer's in-flight and held inbound
                                // batches; a FileEnd can no longer arrive on the
                                // dead connection and the user can't accept a
                                // held offer from a gone sender.
                                abort_peer_transfers(&fp, &mut batches, &mut held).await;
                            }
                        }
                        Some(msg) => {
                            // any frame from the current connection proves it is
                            // still alive — refresh the heartbeat deadline.
                            if let Some(p) = peers.get_mut(&fp) {
                                if p.id == id {
                                    p.last_seen = Instant::now();
                                }
                            }
                            match msg {
                            DataMsg::Ping => {
                                // answer liveness probes on the priority queue so
                                // they aren't starved behind a large file transfer
                                if let Some(p) = peers.get(&fp) {
                                    let _ = p.control_tx.try_send(Arc::new(DataMsg::Pong));
                                }
                            }
                            // `Pong` needs no handling beyond the `last_seen`
                            // refresh above.
                            DataMsg::Pong => {}
                            DataMsg::ClipboardText(_) | DataMsg::ClipboardImage { .. } => {
                                apply_inbound(msg, &clipboard, &mut clip, &event_tx).await
                            }
                            DataMsg::LockAll => {
                                log::info!("lock-all: peer {fp} requested session lock");
                                let _ = event_tx.send(ShareEvent::LockRequested);
                            }
                            DataMsg::ShelfItem(content) => {
                                // validate at ingestion so a malformed peer image
                                // never even reaches the shelf (let alone the
                                // clipboard backend on a later apply).
                                if content.valid_dims() {
                                    shelf.push(&content);
                                    emit_shelf_changed(&shelf, &event_tx);
                                } else {
                                    log::warn!(
                                        "dropping shelf item with mismatched image dimensions"
                                    );
                                }
                            }
                            DataMsg::ReciprocalPosition(pos) => {
                                // The peer told us where it wants to sit on our
                                // screen. Hand it to the service to apply to that
                                // peer's client; we never echo it back (the
                                // service applies it via a non-broadcasting path),
                                // so there is no feedback loop.
                                let _ = event_tx.send(ShareEvent::ReciprocalPositionReceived {
                                    fingerprint: fp.clone(),
                                    pos,
                                });
                            }
                            file_msg => {
                                handle_file_msg(
                                    &fp, file_msg, &mut batches, &mut held,
                                    prompt_incoming, &dest_dir, &event_tx,
                                )
                                .await
                            }
                            }
                        }
                    }
                }
            },
            _ = poll.tick() => {
                // expire held offers the user never answered, so a peer can't
                // tie up disk indefinitely behind an unanswered prompt
                let expired: Vec<_> = held
                    .iter()
                    .filter(|(_, (_, t))| t.elapsed() >= HELD_BATCH_TTL)
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in expired {
                    if let Some((b, _)) = held.remove(&key) {
                        log::info!("file offer {} from {} expired unanswered; discarding", key.1, key.0);
                        b.abort().await;
                    }
                }
                // re-dial any desired peer we don't have a live connection to,
                // subject to its backoff — the reconnect engine.
                let now = Instant::now();
                for addr in &desired {
                    maybe_dial(
                        *addr,
                        &mut connecting,
                        &connected,
                        &peers,
                        &mut backoff,
                        &client_config,
                        &conn_tx,
                        now,
                    );
                }
                // data-plane heartbeat: probe every peer, then tear down
                // any whose last inbound frame is older than the timeout. A
                // silently-dead peer (power-off / cable pull, no TCP FIN) is
                // detected here rather than lingering "connected" forever; the
                // resulting `remove_peer` flips status and, for peers we dialed,
                // the `desired` re-dial above reconnects when it returns.
                for peer in peers.values() {
                    if peer.heartbeat_capable {
                        let _ = peer.control_tx.try_send(Arc::new(DataMsg::Ping));
                    }
                }
                // only time out peers we actually probe; an older peer without
                // heartbeat support relies on TCP-level close detection.
                let hb_dead: Vec<String> = peers
                    .iter()
                    .filter(|(_, p)| {
                        p.heartbeat_capable
                            && now.duration_since(p.last_seen) > HEARTBEAT_TIMEOUT
                    })
                    .map(|(fp, _)| fp.clone())
                    .collect();
                for fp in hb_dead {
                    log::warn!("data-plane peer {fp} heartbeat timed out; disconnecting");
                    remove_peer(&fp, &mut peers, &mut connected, &event_tx);
                    // a timed-out peer can no longer complete or accept transfers
                    abort_peer_transfers(&fp, &mut batches, &mut held).await;
                }
                let mut dead = Vec::new();
                poll_clipboard(
                    &clipboard,
                    &mut peers,
                    &mut connected,
                    &mut clip,
                    clip_mode,
                    &event_tx,
                    &mut dead,
                )
                .await;
                for fp in dead {
                    abort_peer_transfers(&fp, &mut batches, &mut held).await;
                }
            }
        }
    }

    if let Some(task) = accept_task.take() {
        task.abort();
    }
}

/// Resolve the send targets for a file batch and spawn the streaming task.
/// `to == None` broadcasts to every connected peer; `Some(fingerprint)` sends to
/// that peer only. A send with no reachable target is surfaced to the frontend
/// as a [`ShareEvent::FilesSendFailed`] rather than a silent no-op. Shared by
/// the directed/broadcast file commands and the clipboard-files command.
fn dispatch_send(
    to: Option<String>,
    paths: Vec<PathBuf>,
    peers: &HashMap<String, Peer>,
    next_batch: &mut u64,
    event_tx: &Sender<ShareEvent>,
) {
    let targets: Vec<bounded::Sender<Arc<DataMsg>>> = match &to {
        // files use the bulk queue so they don't starve clipboard updates
        None => peers.values().map(|p| p.bulk_tx.clone()).collect(),
        Some(fp) => match peers.get(fp) {
            Some(peer) => vec![peer.bulk_tx.clone()],
            None => {
                log::warn!("send-files: peer {fp} is not connected");
                let _ = event_tx.send(ShareEvent::FilesSendFailed(format!(
                    "peer {fp} is not connected"
                )));
                return;
            }
        },
    };
    if targets.is_empty() {
        // surface this to the frontend; otherwise a send with no paired machine
        // looks like a silent no-op (no toast).
        log::warn!("send-files: no connected peer to send to");
        let _ = event_tx.send(ShareEvent::FilesSendFailed(
            "no connected peer to send to".into(),
        ));
        return;
    }
    let batch = *next_batch;
    *next_batch += 1;
    spawn_send_batch(batch, paths, targets, event_tx.clone());
}

/// Spawn a task that streams `paths` as `batch` to the given peer writer
/// queues, framing each message once and fanning it out (cloning the `Arc`, not
/// the bytes). Used for both broadcast and directed sends.
///
/// Each peer queue is bounded, so awaiting `send` applies backpressure onto the
/// file reader: a slow peer can't make us buffer the whole batch in RAM, and a
/// closed peer errors immediately and is skipped. We track whether at least one
/// chunk reached at least one peer so we don't report success if every peer
/// dropped mid-transfer (the local stream still completes).
fn spawn_send_batch(
    batch: u64,
    paths: Vec<PathBuf>,
    targets: Vec<bounded::Sender<Arc<DataMsg>>>,
    event_tx: Sender<ShareEvent>,
) {
    let delivered = std::rc::Rc::new(std::cell::Cell::new(false));
    let delivered_emit = delivered.clone();
    spawn_local(async move {
        let res = transfer::stream_files(batch, &paths, |m| {
            let m = Arc::new(m);
            let targets = targets.clone();
            let delivered_emit = delivered_emit.clone();
            async move {
                for t in &targets {
                    if t.send(Arc::clone(&m)).await.is_ok() {
                        delivered_emit.set(true);
                    }
                }
                Ok::<(), std::io::Error>(())
            }
        })
        .await;
        match res {
            Ok(n) if delivered.get() => {
                log::info!("send-files: streamed {n} file(s)");
                let _ = event_tx.send(ShareEvent::FilesSent { count: n });
            }
            Ok(_) => {
                log::warn!("send-files: all peers disconnected mid-transfer");
                let _ = event_tx.send(ShareEvent::FilesSendFailed(
                    "all peers disconnected during transfer".into(),
                ));
            }
            Err(e) => {
                log::warn!("send-files failed: {e}");
                let _ = event_tx.send(ShareEvent::FilesSendFailed(e.to_string()));
            }
        }
    });
}

/// Bind a TCP listener on `port` and spawn its accept loop, forwarding accepted
/// (inbound) connections to the main loop. Returns `None` (and logs) if the port
/// cannot be bound, leaving the rest of the data plane operational.
async fn spawn_accept(
    port: u16,
    server_config: Arc<ServerConfig>,
    conn_tx: Sender<Established>,
) -> Option<JoinHandle<()>> {
    match transport::bind(port).await {
        Ok(listener) => Some(spawn_local(async move {
            loop {
                match transport::accept(&listener, server_config.clone()).await {
                    Ok(conn) => {
                        if conn_tx.send(Established::Conn(conn, false)).is_err() {
                            break;
                        }
                    }
                    Err(e) => log::debug!("data-plane accept failed: {e}"),
                }
            }
        })),
        Err(e) => {
            log::warn!("clipboard/data-plane listener disabled: cannot bind tcp/{port}: {e}");
            None
        }
    }
}

/// Register a freshly established connection, deduplicating against an existing
/// connection to the same peer.
///
/// On a simultaneous mutual dial both peers briefly hold two TCP connections.
/// We pick a single one deterministically so both ends keep the *same* physical
/// socket. Within a short grace window ([`DEDUP_GRACE`]) after the existing
/// connection registered, the canonical connection — the one *dialed by the
/// peer with the smaller fingerprint* — wins; both ends evaluate the identical
/// rule and converge. Once the existing connection has outlived the grace
/// window it is treated as the live one and any later duplicate is dropped
/// rather than replacing it, which is what stops the connect/disconnect flap
/// seen when redials keep arriving.
///
/// This assumes peers have *distinct* fingerprints, which holds because every
/// device generates its own key pair. The strict `<` tie-break is undefined for
/// two peers sharing one certificate (a misconfiguration / test-only case) and
/// dedup may then keep both sockets.
#[allow(clippy::too_many_arguments)]
fn register_connection(
    conn: Connection,
    dialed: bool,
    id: u64,
    our_fingerprint: &str,
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    inbound_tx: &Sender<(String, u64, Option<DataMsg>)>,
    event_tx: &Sender<ShareEvent>,
    now: Instant,
) {
    let fp = conn.fingerprint.clone();
    let addr = conn.peer;
    let heartbeat = conn.heartbeat;

    if let Some(existing) = peers.get(&fp) {
        let existing_addr = existing.addr;
        let existing_settled = now.duration_since(existing.since) >= DEDUP_GRACE;
        if keep_existing_connection(
            our_fingerprint,
            &fp,
            dialed,
            existing.dialed,
            existing_settled,
        ) {
            // keep the existing connection; drop the new one (closes its socket)
            if dialed {
                // We dialed this peer but are keeping an existing (canonical
                // inbound) connection. If the kept peer has no dial address yet
                // (the common simultaneous-mutual-dial case), adopt this one so it
                // can be redialed after a drop, and track it in `connected`.
                //
                // We only insert into `connected` when we actually adopt the
                // address, so every `connected` entry is owned by a peer's `addr`
                // and removed on disconnect. A *different* extra address (e.g. a
                // multi-homed peer reachable at several IPs) is deliberately left
                // untracked rather than leaked into `connected`: it may be redialed
                // and deduped again, which is mildly wasteful but cannot get stuck.
                if let Some(kept) = peers.get_mut(&fp) {
                    if kept.addr.is_none() {
                        kept.addr = Some(addr);
                        connected.insert(addr);
                    }
                }
            }
            log::debug!("dropping duplicate data-plane connection to {fp}");
            return;
        }
        // new connection is canonical and the existing one is not: replace it.
        // The replaced connection's writer stops when its queues are dropped below;
        // its reader keeps running until its socket closes, but its disconnect
        // signal is tagged with the old id and therefore ignored.
        log::debug!("replacing data-plane connection to {fp} with canonical one");
        if let Some(old_addr) = existing_addr {
            connected.remove(&old_addr);
        }
    }

    if dialed {
        connected.insert(addr);
    }

    let (control_tx, mut control_rx) = bounded::channel::<Arc<DataMsg>>(CONTROL_QUEUE_BOUND);
    let (bulk_tx, mut bulk_rx) = bounded::channel::<Arc<DataMsg>>(PEER_QUEUE_BOUND);
    peers.insert(
        fp.clone(),
        Peer {
            control_tx,
            bulk_tx,
            dialed,
            id,
            addr: dialed.then_some(addr),
            remote_ip: addr.ip(),
            since: now,
            last_seen: now,
            heartbeat_capable: heartbeat,
        },
    );

    // writer task: drains both per-peer queues onto the single wire, preferring
    // the control queue (clipboard) so it overtakes queued file chunks at the
    // next frame boundary. `biased` makes the preference deterministic; a closed
    // queue disables its branch, and the writer stops once both are closed (all
    // `Peer` senders dropped) or a write fails.
    let mut write = conn.write;
    spawn_local(async move {
        loop {
            let msg = tokio::select! {
                biased;
                Some(m) = control_rx.recv() => m,
                Some(m) = bulk_rx.recv() => m,
                else => break,
            };
            if let Err(e) = protocol::write_frame(&mut write, &msg).await {
                log::debug!("data-plane write error: {e}");
                break;
            }
        }
    });

    // reader task: forwards inbound frames (and a final `None` on close),
    // tagging every message with this connection's id
    let mut read = conn.read;
    let inbound_tx = inbound_tx.clone();
    let reader_fp = fp.clone();
    spawn_local(async move {
        loop {
            match protocol::read_frame(&mut read).await {
                Ok(msg) => {
                    if inbound_tx.send((reader_fp.clone(), id, Some(msg))).is_err() {
                        break;
                    }
                }
                // forward-compat: a decode failure means the peer sent a
                // frame we can't understand — almost always a message variant a
                // newer build appended. The frame's bytes were fully consumed
                // before decoding, so the stream is still aligned; skip this one
                // frame and keep the connection (and all working features) alive
                // instead of tearing it down and reconnect-looping.
                Err(e) if e.is_recoverable() => {
                    log::warn!(
                        "data-plane: skipping undecodable frame from {reader_fp} \
                         (likely an unknown/newer message variant): {e}"
                    );
                }
                Err(e) => {
                    log::debug!("data-plane connection to {reader_fp} closed: {e}");
                    let _ = inbound_tx.send((reader_fp.clone(), id, None));
                    break;
                }
            }
        }
    });

    let _ = event_tx.send(ShareEvent::PeerConnected {
        fingerprint: fp,
        addr,
    });
}

/// Remove a peer from the map, clean up its dialed-address bookkeeping, and emit
/// a single [`ShareEvent::PeerDisconnected`].
fn remove_peer(
    fp: &str,
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    event_tx: &Sender<ShareEvent>,
) {
    if let Some(peer) = peers.remove(fp) {
        if let Some(addr) = peer.addr {
            connected.remove(&addr);
        }
        let _ = event_tx.send(ShareEvent::PeerDisconnected(fp.to_string()));
    }
}

/// Last-seen content hash for each clipboard representation. Text and image are
/// tracked independently so a new image is not masked by unchanged text (and vice
/// versa) on clipboards that expose both representations simultaneously, while
/// still suppressing re-broadcasts and send/apply echo loops.
#[derive(Default)]
struct ClipHashes {
    text: Option<u64>,
    image: Option<u64>,
}

/// Apply an inbound clipboard message locally, unless it merely echoes content
/// we already have (loop prevention via content hashing).
async fn apply_inbound(
    msg: DataMsg,
    clipboard: &Option<Clipboard>,
    clip: &mut ClipHashes,
    event_tx: &Sender<ShareEvent>,
) {
    match msg {
        DataMsg::ClipboardText(text) => {
            let h = hash_text(&text);
            if clip.text != Some(h) {
                clip.text = Some(h);
                if let Some(cb) = clipboard {
                    cb.set_text(text);
                    // adopt the image currently on the clipboard as already-seen
                    // so applying text doesn't make the next poll re-broadcast a
                    // surviving local image (mirrors the send path in
                    // `poll_clipboard`). The worker processes commands FIFO, so
                    // this reads the clipboard state after `set_text` landed.
                    clip.image = cb
                        .get_image()
                        .await
                        .map(|img| hash_image(img.width, img.height, &img.rgba));
                }
                let _ = event_tx.send(ShareEvent::ClipboardTextReceived);
            }
        }
        DataMsg::ClipboardImage {
            width,
            height,
            rgba,
        } => {
            // a peer is authenticated but not trusted to be bug-free: enforce the
            // `rgba.len() == width * height * 4` invariant (with checked
            // arithmetic, since `width * height * 4` can overflow `usize` on
            // 32-bit) before handing the buffer to the clipboard backend, which
            // may otherwise panic or read out of bounds.
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4));
            if expected != Some(rgba.len()) {
                log::warn!(
                    "dropping clipboard image with mismatched dimensions: {width}x{height} \
                     implies {expected:?} bytes but received {}",
                    rgba.len()
                );
                return;
            }
            let h = hash_image(width, height, &rgba);
            if clip.image != Some(h) {
                clip.image = Some(h);
                if let Some(cb) = clipboard {
                    cb.set_image(Image {
                        width,
                        height,
                        rgba,
                    });
                }
                let _ = event_tx.send(ShareEvent::ClipboardImageReceived);
            }
        }
        // file, shelf, heartbeat, and position messages are routed elsewhere,
        // never here; `LockAll` is handled inline in the main loop, never here
        DataMsg::ShelfItem(_)
        | DataMsg::FileOffer { .. }
        | DataMsg::FileChunk { .. }
        | DataMsg::FileEnd { .. }
        | DataMsg::Ping
        | DataMsg::Pong
        | DataMsg::ReciprocalPosition(_)
        | DataMsg::LockAll => {}
    }
}

/// Route an inbound file-transfer message into its batch: open files on
/// `FileOffer`, append bytes on `FileChunk`, and verify + surface paths on
/// `FileEnd`. Batches are keyed by `(peer fingerprint, batch id)` so transfers
/// from different peers (or reused ids after completion) never collide.
#[allow(clippy::too_many_arguments)]
async fn handle_file_msg(
    fp: &str,
    msg: DataMsg,
    batches: &mut HashMap<(String, u64), IncomingBatch>,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    prompt_incoming: bool,
    dest_dir: &Path,
    event_tx: &Sender<ShareEvent>,
) {
    match msg {
        DataMsg::FileOffer { batch, files } => {
            let key = (fp.to_string(), batch);
            // a resent offer for the same id supersedes the old one, whether it
            // is still streaming or already held awaiting approval; clean it up
            if let Some(old) = batches.remove(&key) {
                old.abort().await;
            }
            if let Some((old, _)) = held.remove(&key) {
                old.abort().await;
            }
            // bound the number of batches a peer can hold open, counting both
            // in-progress and held-for-approval batches so prompt mode can't be
            // abused to pin unbounded disk behind unanswered prompts
            let inflight = batches.keys().filter(|(f, _)| f == fp).count()
                + held.keys().filter(|(f, _)| f == fp).count();
            if inflight >= transfer::MAX_INFLIGHT_BATCHES_PER_PEER {
                log::warn!("too many in-flight batches from {fp}; rejecting offer {batch}");
                return;
            }
            match IncomingBatch::new(dest_dir, batch, &files).await {
                Ok(b) => {
                    batches.insert(key, b);
                }
                Err(e) => log::warn!("rejecting file offer from {fp}: {e}"),
            }
        }
        DataMsg::FileChunk {
            batch,
            index,
            bytes,
        } => {
            let key = (fp.to_string(), batch);
            if let Some(b) = batches.get_mut(&key) {
                if let Err(e) = b.write_chunk(index, &bytes).await {
                    log::warn!("file transfer from {fp} aborted: {e}");
                    if let Some(b) = batches.remove(&key) {
                        b.abort().await;
                    }
                }
            }
        }
        DataMsg::FileEnd { batch, hashes } => {
            let key = (fp.to_string(), batch);
            let Some(mut b) = batches.remove(&key) else {
                return;
            };
            if let Err(e) = b.verify(&hashes).await {
                log::warn!("file transfer from {fp} rejected: {e}");
                b.abort().await;
                return;
            }
            if prompt_incoming {
                // hold the verified-but-uncommitted batch; the final files only
                // appear once the user accepts (see `RespondToFileOffer`). The
                // `.part` files stay quarantined meanwhile and are removed on
                // decline / timeout / disconnect, so nothing leaks.
                log::info!(
                    "holding {} file(s) from {fp} pending user approval",
                    b.file_count(),
                );
                let _ = event_tx.send(ShareEvent::IncomingFilesPending {
                    fingerprint: fp.to_string(),
                    batch,
                    files: b.file_names(),
                    total_bytes: b.total_bytes(),
                });
                held.insert(key, (b, Instant::now()));
            } else {
                match b.commit().await {
                    Ok(paths) => {
                        log::info!("received {} file(s) from {fp}", paths.len());
                        place_received_files(&paths);
                        let _ = event_tx.send(ShareEvent::FilesReceived(paths));
                    }
                    Err(e) => log::warn!("file transfer from {fp} rejected: {e}"),
                }
            }
        }
        // clipboard, shelf, heartbeat, and position messages are handled
        // elsewhere; `LockAll` is handled inline in the main loop
        DataMsg::ClipboardText(_)
        | DataMsg::ClipboardImage { .. }
        | DataMsg::ShelfItem(_)
        | DataMsg::Ping
        | DataMsg::Pong
        | DataMsg::ReciprocalPosition(_)
        | DataMsg::LockAll => {}
    }
}

/// Send a snapshot of the current shelf to the service for the frontend.
fn emit_shelf_changed(shelf: &Shelf, event_tx: &Sender<ShareEvent>) {
    let items = shelf
        .entries()
        .map(|e| ShelfItemInfo {
            id: e.id,
            kind: e.kind().to_string(),
            preview: e.preview(),
            pinned: e.pinned,
        })
        .collect();
    let _ = event_tx.send(ShareEvent::ShelfChanged(items));
}

/// Read the current local clipboard, push it onto the shelf, and broadcast the
/// item to connected peers. Text takes precedence over an image when both are
/// present (mirrors the live-sync precedence).
async fn push_clipboard_to_shelf(
    clipboard: &Option<Clipboard>,
    shelf: &mut Shelf,
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    clip: &mut ClipHashes,
    event_tx: &Sender<ShareEvent>,
    dead_peers: &mut Vec<String>,
) {
    let Some(cb) = clipboard else {
        log::warn!("cannot push to shelf: clipboard unavailable");
        return;
    };
    let content = if let Some(text) = cb.get_text().await.filter(|t| !t.is_empty()) {
        ShelfContent::Text(text)
    } else if let Some(img) = cb.get_image().await {
        shelf::image_content(img)
    } else {
        log::info!("shelf push: clipboard is empty");
        return;
    };
    // keep the validate-on-send/validate-on-receive symmetry: never shelve or
    // broadcast a malformed image, even from a buggy local clipboard backend.
    if !content.valid_dims() {
        log::warn!("shelf push: clipboard image has mismatched dimensions; skipping");
        return;
    }
    // adopt the just-read clipboard content as already-seen so the next poll
    // tick doesn't *also* re-broadcast it as a live clipboard change (which
    // would send the same payload twice — notable for large images).
    match &content {
        ShelfContent::Text(text) => {
            clip.text = Some(hash_text(text));
            clip.image = cb
                .get_image()
                .await
                .map(|img| hash_image(img.width, img.height, &img.rgba));
        }
        ShelfContent::Image {
            width,
            height,
            rgba,
        } => {
            clip.image = Some(hash_image(*width, *height, rgba));
        }
    }
    shelf.push(&content);
    emit_shelf_changed(shelf, event_tx);
    // propagate to peers; best-effort like a clipboard broadcast (a peer mid
    // large transfer may miss it — re-pushing re-delivers).
    broadcast(
        peers,
        connected,
        DataMsg::ShelfItem(content),
        event_tx,
        dead_peers,
    );
}

/// Place the shelf entry with `id` onto the local clipboard. The clipboard
/// echo-hashes are updated so the poll loop doesn't re-broadcast it as a fresh
/// live-clipboard change.
async fn apply_shelf_item(
    clipboard: &Option<Clipboard>,
    shelf: &Shelf,
    clip: &mut ClipHashes,
    id: u64,
) {
    let Some(cb) = clipboard else {
        log::warn!("cannot apply shelf item: clipboard unavailable");
        return;
    };
    let Some(content) = shelf.get(id) else {
        log::warn!("shelf apply: no entry with id {id}");
        return;
    };
    match content {
        ShelfContent::Text(text) => {
            clip.text = Some(hash_text(text));
            cb.set_text(text.clone());
            // adopt the image currently on the clipboard as already-seen so
            // applying text doesn't make the next poll re-broadcast a surviving
            // local image (mirrors apply_inbound / poll_clipboard).
            clip.image = cb
                .get_image()
                .await
                .map(|img| hash_image(img.width, img.height, &img.rgba));
        }
        ShelfContent::Image {
            width,
            height,
            rgba,
        } => {
            // defense in depth: entries are validated at ingestion, but never
            // hand an image with a mismatched buffer to the clipboard backend
            // (it may panic / read out of bounds).
            if !content.valid_dims() {
                log::warn!("shelf apply: dropping image with mismatched dimensions");
                return;
            }
            clip.image = Some(hash_image(*width, *height, rgba));
            cb.set_image(Image {
                width: *width,
                height: *height,
                rgba: rgba.clone(),
            });
        }
    }
}

/// Offer received files for "paste as files" in the native file manager.
/// Best-effort and never fails the transfer; runs on a blocking thread so the
/// subprocess/clipboard syscalls never stall the single-threaded event loop.
fn place_received_files(paths: &[PathBuf]) {
    let for_clipboard = paths.to_vec();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = crate::clipboard_files::set_files(&for_clipboard) {
            log::debug!("could not place received files on clipboard: {e}");
        }
    });
}

/// Poll the local clipboard and broadcast any change to all connected peers.
///
/// In [`ClipboardSyncMode::Manual`] the last-seen hashes are still advanced (so
/// returning to `Auto` does not re-broadcast content that changed while in
/// manual mode), but nothing is transmitted — only [`sync_clipboard_now`] sends.
async fn poll_clipboard(
    clipboard: &Option<Clipboard>,
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    clip: &mut ClipHashes,
    mode: ClipboardSyncMode,
    event_tx: &Sender<ShareEvent>,
    dead_peers: &mut Vec<String>,
) {
    let Some(cb) = clipboard else { return };
    if peers.is_empty() {
        return;
    }
    let auto = matches!(mode, ClipboardSyncMode::Auto);
    // Text takes precedence when both representations change in the same tick, but
    // *unchanged* text must not mask a new image, so each is tracked separately.
    if let Some(text) = cb.get_text().await {
        if !text.is_empty() {
            let h = hash_text(&text);
            if clip.text != Some(h) {
                clip.text = Some(h);
                // adopt the current image as already-seen so a single rich copy
                // (text + image set together) doesn't also re-broadcast the image
                clip.image = cb
                    .get_image()
                    .await
                    .map(|img| hash_image(img.width, img.height, &img.rgba));
                if auto {
                    broadcast(
                        peers,
                        connected,
                        DataMsg::ClipboardText(text),
                        event_tx,
                        dead_peers,
                    );
                }
                return;
            }
        }
    }
    if let Some(img) = cb.get_image().await {
        let h = hash_image(img.width, img.height, &img.rgba);
        if clip.image != Some(h) {
            clip.image = Some(h);
            if auto {
                broadcast(
                    peers,
                    connected,
                    DataMsg::ClipboardImage {
                        width: img.width,
                        height: img.height,
                        rgba: img.rgba,
                    },
                    event_tx,
                    dead_peers,
                );
            }
        }
    }
}

/// Broadcast the clipboard's current contents to every connected peer right
/// now, independent of the sync mode (the on-demand trigger). Updates the
/// last-seen hashes so a subsequent `Auto` poll does not immediately re-send the
/// same content.
async fn sync_clipboard_now(
    clipboard: &Option<Clipboard>,
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    clip: &mut ClipHashes,
    event_tx: &Sender<ShareEvent>,
    dead_peers: &mut Vec<String>,
) {
    let Some(cb) = clipboard else { return };
    if peers.is_empty() {
        log::warn!("sync-clipboard: no connected peer to send to");
        return;
    }
    let mut sent = false;
    if let Some(text) = cb.get_text().await {
        if !text.is_empty() {
            clip.text = Some(hash_text(&text));
            broadcast(
                peers,
                connected,
                DataMsg::ClipboardText(text),
                event_tx,
                dead_peers,
            );
            sent = true;
        }
    }
    // Text takes precedence over image, mirroring `poll_clipboard` and
    // `push_clipboard_to_shelf`: sending both would make the image overwrite the
    // text on the receiver (messages apply in order). Only fall back to the
    // image when no text was sent.
    if !sent {
        if let Some(img) = cb.get_image().await {
            clip.image = Some(hash_image(img.width, img.height, &img.rgba));
            broadcast(
                peers,
                connected,
                DataMsg::ClipboardImage {
                    width: img.width,
                    height: img.height,
                    rgba: img.rgba,
                },
                event_tx,
                dead_peers,
            );
            sent = true;
        }
    } else {
        // Text was sent; adopt the current image as already-seen so a subsequent
        // `Auto` poll does not re-broadcast it (mirrors `poll_clipboard`). Assign
        // unconditionally — including `None` when there is no image — so a stale
        // hash from a prior image can't suppress a later re-copy of that image.
        clip.image = cb
            .get_image()
            .await
            .map(|img| hash_image(img.width, img.height, &img.rgba));
    }
    if !sent {
        log::info!("sync-clipboard: clipboard is empty, nothing to send");
    }
}

/// Abort every in-flight and held (awaiting-approval) inbound batch from a
/// disconnected peer, deleting their staged `.part` files immediately rather
/// than waiting for the held-batch TTL. Shared by the reader-detected
/// disconnect path and `broadcast`'s dead-writer path so both free disk
/// promptly (the latter pre-removes the peer, which would otherwise make the
/// reader's later `None` a no-op and skip this cleanup).
async fn abort_peer_transfers(
    fp: &str,
    batches: &mut HashMap<(String, u64), IncomingBatch>,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
) {
    // drop any in-flight inbound transfers from this peer; a FileEnd can no
    // longer arrive on the dead connection
    let stale: Vec<_> = batches.keys().filter(|(f, _)| f == fp).cloned().collect();
    for key in stale {
        if let Some(b) = batches.remove(&key) {
            b.abort().await;
        }
    }
    // also drop any held (awaiting-approval) batches; the user can no longer
    // usefully accept files from a disconnected sender
    let stale_held: Vec<_> = held.keys().filter(|(f, _)| f == fp).cloned().collect();
    for key in stale_held {
        if let Some((b, _)) = held.remove(&key) {
            b.abort().await;
        }
    }
}

/// Broadcast `msg` to every connected peer. Any peer whose writer is gone (dead
/// socket) is disconnected here and its fingerprint pushed onto `dead_peers` so
/// the async caller can free that peer's staged inbound batches via
/// [`abort_peer_transfers`] (this fn is sync and can't `await`).
fn broadcast(
    peers: &mut HashMap<String, Peer>,
    connected: &mut HashSet<SocketAddr>,
    msg: DataMsg,
    event_tx: &Sender<ShareEvent>,
    dead_peers: &mut Vec<String>,
) {
    let msg = Arc::new(msg);
    let mut dead = Vec::new();
    for (fp, peer) in peers.iter() {
        // non-blocking on purpose: broadcast runs on the service loop, so we must
        // not `await` here. Clipboard goes on the dedicated control queue (never
        // shared with file chunks), so a *full* queue here means clipboard
        // updates are arriving faster than they drain; drop this one rather than
        // stalling the loop (latest-wins, the value re-syncs on the next change).
        // A *closed* queue means the writer (and so both queues, they share one
        // writer task) is gone — the socket is dead.
        match peer.control_tx.try_send(Arc::clone(&msg)) {
            Ok(()) => {}
            Err(bounded::error::TrySendError::Closed(_)) => dead.push(fp.clone()),
            Err(bounded::error::TrySendError::Full(_)) => {
                log::debug!("peer {fp} control queue full; dropping clipboard broadcast")
            }
        }
    }
    // A dead writer means the socket is gone; remove the peer (the reader's
    // later `None` is then a no-op). If we dialed it, its address stays in
    // `desired` and the poll-tick re-dial re-establishes the channel.
    for fp in dead {
        remove_peer(&fp, peers, connected, event_tx);
        // surface the dead peer so the async caller can free its staged
        // inbound batches; we removed it from `peers` above, so the reader's
        // later `None` won't (it's gated on the peer still being present).
        dead_peers.push(fp);
    }
}

/// Decide whether an already-registered connection to a peer should be kept in
/// favour of a freshly established duplicate. Pure so it can be unit-tested.
///
/// Once the existing connection has outlived the dedup grace window
/// (`existing_settled`) it is always kept: a live connection is never torn down
/// for a late/duplicate dial, which is what stops the connect/disconnect flap
///. Within the grace window we keep the *canonical* connection — the one
/// dialed by the peer with the smaller fingerprint — so both ends of a
/// simultaneous mutual dial converge onto the same socket.
fn keep_existing_connection(
    our_fingerprint: &str,
    peer_fingerprint: &str,
    new_dialed: bool,
    existing_dialed: bool,
    existing_settled: bool,
) -> bool {
    if existing_settled {
        return true;
    }
    let we_should_keep_dialed = our_fingerprint < peer_fingerprint;
    let new_is_canonical = new_dialed == we_should_keep_dialed;
    let existing_is_canonical = existing_dialed == we_should_keep_dialed;
    existing_is_canonical || !new_is_canonical
}

/// Start a single dial to `addr` unless we're already connecting to it, already
/// connected to it, already have a live connection to the peer behind that IP
/// (e.g. an inbound-only connection — this is what stops the redial storm that
/// fed the flap), or its backoff hasn't elapsed yet. The result is
/// delivered back to the main loop via `conn_tx`.
#[allow(clippy::too_many_arguments)]
fn maybe_dial(
    addr: SocketAddr,
    connecting: &mut HashSet<SocketAddr>,
    connected: &HashSet<SocketAddr>,
    peers: &HashMap<String, Peer>,
    backoff: &mut HashMap<SocketAddr, DialBackoff>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    now: Instant,
) {
    if connecting.contains(&addr) || connected.contains(&addr) {
        return;
    }
    if peers.values().any(|p| p.remote_ip == addr.ip()) {
        return;
    }
    if backoff.get(&addr).is_some_and(|b| now < b.next_attempt) {
        return;
    }
    connecting.insert(addr);
    let client_config = client_config.clone();
    let conn_tx = conn_tx.clone();
    spawn_local(async move {
        let established = match transport::dial(addr, client_config).await {
            Ok(conn) => Established::Conn(conn, true),
            Err(e) => {
                log::debug!("data-plane dial {addr} failed: {e}");
                Established::DialFailed(addr)
            }
        };
        let _ = conn_tx.send(established);
    });
}

/// Arm (or extend) the exponential backoff for a failed dial to `addr`, capping
/// at `DIAL_BACKOFF_MAX` so an offline peer is still retried periodically.
fn bump_backoff(backoff: &mut HashMap<SocketAddr, DialBackoff>, addr: SocketAddr, now: Instant) {
    let entry = backoff.entry(addr).or_insert(DialBackoff {
        next_attempt: now,
        delay: DIAL_BACKOFF_MIN,
    });
    entry.next_attempt = now + entry.delay;
    entry.delay = (entry.delay * 2).min(DIAL_BACKOFF_MAX);
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    0u8.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

fn hash_image(width: u32, height: u32, rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    1u8.hash(&mut hasher);
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    rgba.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A peer-supplied image whose byte length contradicts its declared
    // dimensions must be dropped (not applied) so the clipboard backend never
    // sees an out-of-bounds buffer; a well-formed image is accepted.
    #[tokio::test]
    async fn inbound_image_dimension_mismatch_is_dropped() {
        let (event_tx, mut event_rx) = channel::<ShareEvent>();
        let mut clip = ClipHashes::default();

        // 2x2 RGBA needs 16 bytes; offer only 4 → reject.
        apply_inbound(
            DataMsg::ClipboardImage {
                width: 2,
                height: 2,
                rgba: vec![0u8; 4],
            },
            &None,
            &mut clip,
            &event_tx,
        )
        .await;
        assert_eq!(clip.image, None, "mismatched image must not be recorded");

        // correct 2x2 RGBA (16 bytes) → accepted.
        apply_inbound(
            DataMsg::ClipboardImage {
                width: 2,
                height: 2,
                rgba: vec![0u8; 16],
            },
            &None,
            &mut clip,
            &event_tx,
        )
        .await;
        assert!(clip.image.is_some(), "valid image must be recorded");

        // drop the sender, then drain: exactly one event — for the valid image,
        // none for the dropped one.
        drop(event_tx);
        let mut events = Vec::new();
        while let Some(e) = event_rx.recv().await {
            events.push(e);
        }
        assert_eq!(events.len(), 1, "only the valid image should emit an event");
        assert!(matches!(events[0], ShareEvent::ClipboardImageReceived));
    }

    // on a simultaneous mutual dial (both ends within the grace window),
    // both peers must converge onto the *same* physical socket — the connection
    // dialed by the peer with the smaller fingerprint. "small" and "big" are the
    // two ends; evaluating the rule from each side must pick the same socket.
    #[test]
    fn dedup_converges_on_canonical_within_grace() {
        let small = "aaaa";
        let big = "bbbb";

        // The canonical socket is the one dialed by `small`. From `small`'s
        // point of view that is its *outbound* (dialed) connection; from `big`'s
        // point of view it is its *inbound* (accepted) connection. Each side,
        // when a duplicate arrives, keeps the canonical one.

        // small already holds its inbound (non-canonical); its own dial arrives:
        // it must replace (keep the new canonical dialed one).
        assert!(!keep_existing_connection(small, big, true, false, false));
        // small already holds its (canonical) dialed conn; a later inbound
        // duplicate arrives: keep the existing canonical one.
        assert!(keep_existing_connection(small, big, false, true, false));

        // big already holds its outbound (non-canonical) dial; small's dial
        // arrives inbound (canonical): replace with the canonical inbound.
        assert!(!keep_existing_connection(big, small, false, true, false));
        // big already holds its (canonical) inbound; a later outbound duplicate:
        // keep the canonical inbound.
        assert!(keep_existing_connection(big, small, true, false, false));
    }

    // once the existing connection has outlived the grace window it is the
    // live one and any later duplicate (even a "more canonical" one) is dropped
    // rather than tearing it down — this is what stops the connect/disconnect
    // flap fed by repeated redials.
    #[test]
    fn dedup_keeps_settled_connection_regardless_of_canonicality() {
        // existing is non-canonical but settled; a canonical duplicate arrives.
        // Within grace this would replace (see test above); settled → keep.
        assert!(keep_existing_connection("aaaa", "bbbb", true, false, true));
        assert!(keep_existing_connection("bbbb", "aaaa", false, true, true));
    }

    // the dial backoff grows exponentially from the floor and is capped, so
    // an offline peer keeps being retried (never permanently given up on) but is
    // not hammered.
    #[test]
    fn dial_backoff_is_exponential_and_capped() {
        let mut backoff = HashMap::new();
        let addr: SocketAddr = "127.0.0.1:4242".parse().unwrap();
        let t0 = Instant::now();

        bump_backoff(&mut backoff, addr, t0);
        let first = backoff.get(&addr).unwrap();
        assert_eq!(first.next_attempt, t0 + DIAL_BACKOFF_MIN);

        // each subsequent failure at least doubles the wait, until the cap.
        let mut prev = DIAL_BACKOFF_MIN;
        for _ in 0..10 {
            let before = backoff.get(&addr).unwrap().delay;
            bump_backoff(&mut backoff, addr, t0);
            let after = backoff.get(&addr).unwrap().delay;
            assert!(after >= before, "delay must not shrink");
            assert!(after <= DIAL_BACKOFF_MAX, "delay must be capped");
            prev = after;
        }
        assert_eq!(prev, DIAL_BACKOFF_MAX, "delay must reach the cap");
    }
}
