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
    /// a held offer (`accept_files = prompt`) was removed before the user
    /// answered — auto-declined at `HELD_BATCH_TTL` or dropped because the
    /// sending peer disconnected. Lets the frontend dismiss the stale accept
    /// prompt it raised from [`ShareEvent::IncomingFilesPending`].
    FileOfferExpired {
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    },
}

/// Why a held offer became unanswerable (see [`ShareEvent::FileOfferExpired`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOfferExpiredReason {
    /// unanswered past `HELD_BATCH_TTL`; auto-declined and removed from disk
    TimedOut,
    /// the sending peer disconnected, so the offer can no longer be accepted
    PeerDisconnected,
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

/// Bound on a single inbound batch's chunk hand-off queue, between the
/// data-plane loop and that batch's dedicated assembler task. Caps how
/// many 64 KiB chunks may sit buffered awaiting disk for one batch
/// (32 × 64 KiB ≈ 2 MiB), so a slow disk backpressures onto the peer (TCP)
/// rather than buffering the whole batch in memory — the receive-side mirror of
/// [`PEER_QUEUE_BOUND`].
const INBOUND_CHUNK_BOUND: usize = 32;

/// A message routed from the data-plane loop to one batch's assembler task.
///
/// Moving bulk chunk writes onto a per-batch task (instead of assembling inline
/// on the shared `select!` loop) is what stops a large transfer from
/// head-of-line-blocking clipboard/control traffic, and lets concurrent batches
/// assemble in parallel rather than serializing on the single loop.
enum AssemblerMsg {
    /// bytes for the file at `index`, in receive order
    Chunk { index: u32, bytes: Vec<u8> },
    /// terminator: all chunks sent, with the per-file SHA-256 to verify against
    End { hashes: Vec<[u8; 32]> },
}

/// The loop's handle to one in-flight inbound batch's assembler task: the
/// bounded channel feeding it chunks. Dropping it closes the channel, which
/// makes the task abort its staged `.part` files (see [`spawn_assembler`]).
struct Assembler {
    tx: bounded::Sender<AssemblerMsg>,
    /// monotonic id distinguishing this assembler from a later one that reuses
    /// the same `(fingerprint, batch)` key. A `BatchReport::Failed` only removes
    /// the map entry if its generation still matches, so a `Failed` from a
    /// superseded assembler can't tear down the fresh batch that replaced it.
    generation: u64,
}

/// Outcome an assembler task reports back to the loop once a batch stops
/// streaming. The fully-written [`IncomingBatch`] is handed *back* so the
/// existing verify + commit/hold logic — and the `held`/prompt machinery —
/// stays centralized on the loop (see [`finalize_batch`]).
enum BatchReport {
    /// every chunk was written and a `FileEnd` arrived; the loop verifies and
    /// then commits (or holds, in prompt mode)
    Assembled {
        batch: IncomingBatch,
        hashes: Vec<[u8; 32]>,
    },
    /// a chunk write failed; the task already aborted the batch (removed its
    /// staged `.part` dir). The loop just drops the handle and logs.
    Failed { reason: String },
}

/// A [`BatchReport`] tagged with the batch it concerns, delivered from an
/// assembler task to the data-plane loop.
struct Report {
    fp: String,
    batch: u64,
    /// generation of the assembler that produced this report (see
    /// [`Assembler::generation`]); lets the loop ignore a stale `Failed`.
    generation: u64,
    report: BatchReport,
}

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
    // channel carrying per-batch assembler outcomes back to this loop (a batch
    // finished streaming, or its write failed). Assembly of bulk file bytes runs
    // on a dedicated task per batch so it never blocks this loop.
    let (report_tx, mut report_rx) = channel::<Report>();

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
    // in-progress inbound file transfers, keyed by (peer fingerprint, batch id).
    // Each entry owns the bounded channel to that batch's dedicated assembler
    // task; the task (not this loop) does the disk writes.
    let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
    // monotonic source of assembler generations, so a stale `BatchReport::Failed`
    // can't remove a fresh assembler that reused the same `(fp, batch)` key.
    let mut next_assembler_gen: u64 = 0;
    // fully-received, verified batches awaiting the user's accept/decision in
    // `accept_files = prompt` mode; keyed identically to `assemblers`. The
    // `Instant` is the receipt time, used to expire unanswered prompts.
    //
    // Cleanup happens at exactly three sites, all via the idempotent
    // `held.remove(&key)` (single-threaded `spawn_local`, so no races): (1) the
    // user's `RespondToFileOffer` (accept → `commit`, decline → `abort`),
    // (2) TTL expiry in the `poll.tick()` branch, and (3) peer teardown in
    // `abort_peer_transfers`. A new cleanup path MUST also drop/`abort` the held
    // batch so its staged `.part` files don't leak. Sites (2) and (3) also emit
    // `ShareEvent::FileOfferExpired` so the frontend can dismiss the stale
    // accept prompt (site (1) is the user's own answer, so there is nothing to
    // dismiss).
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
                        abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx).await;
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
                        abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx).await;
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
                                    abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx)
                                        .await;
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
                                abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx)
                                    .await;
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
                                route_file_msg(
                                    &fp, file_msg, &mut assemblers, &mut held,
                                    &dest_dir, &report_tx, &mut next_assembler_gen,
                                )
                                .await
                            }
                            }
                        }
                    }
                }
            },
            report = report_rx.recv() => if let Some(Report { fp, batch, generation, report }) = report {
                match report {
                    // the batch finished streaming: verify + commit (or hold),
                    // reusing the same path the inline assembler used before.
                    // Guarded by generation like `Failed`, so a report from a
                    // superseded assembler (its key reused by a newer `FileOffer`
                    // drained ahead of this report) is discarded, not finalized
                    // over the fresh batch.
                    BatchReport::Assembled { batch: b, hashes } => {
                        finalize_or_discard(
                            &fp, batch, generation, b, &hashes, prompt_incoming,
                            &assemblers, &mut held, &event_tx,
                        )
                        .await;
                    }
                    // a chunk write failed mid-transfer: the task already aborted
                    // and cleaned up its staged files; drop the (defunct) handle.
                    // Only if it's still the *same* assembler generation — a
                    // superseding `FileOffer` for this key may have been drained
                    // ahead of this report and installed a fresh batch, which
                    // this stale `Failed` must not tear down.
                    BatchReport::Failed { reason } => {
                        log::warn!("file transfer from {fp} aborted: {reason}");
                        drop_failed_assembler(&mut assemblers, (fp, batch), generation);
                    }
                }
            },
            _ = poll.tick() => {
                // expire held offers the user never answered, so a peer can't
                // tie up disk indefinitely behind an unanswered prompt; each
                // expiry also tells the frontend to dismiss the stale prompt
                expire_held_offers(&mut held, Instant::now(), &event_tx).await;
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
                    abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx).await;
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
                    abort_peer_transfers(&fp, &mut assemblers, &mut held, &event_tx).await;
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

/// Route an inbound file-transfer message to its batch's dedicated assembler
/// task. On `FileOffer` a fresh [`IncomingBatch`] is created and an
/// assembler task spawned; `FileChunk`/`FileEnd` are forwarded to that task over
/// its bounded channel. The heavy disk work (chunk writes) therefore runs off
/// this loop, so bulk bytes never head-of-line-block clipboard/control traffic
/// and concurrent batches assemble in parallel. Batches are keyed by
/// `(peer fingerprint, batch id)` so transfers from different peers (or reused
/// ids after completion) never collide.
///
/// This may briefly `await` on `FileChunk` when a batch's bounded queue is full
/// — that is the intended backpressure onto the (slow) peer via TCP, bounded by
/// [`INBOUND_CHUNK_BOUND`] so it can never buffer the whole batch in memory. It
/// never awaits disk directly.
async fn route_file_msg(
    fp: &str,
    msg: DataMsg,
    assemblers: &mut HashMap<(String, u64), Assembler>,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    dest_dir: &Path,
    report_tx: &Sender<Report>,
    next_generation: &mut u64,
) {
    match msg {
        DataMsg::FileOffer { batch, files } => {
            let key = (fp.to_string(), batch);
            // a resent offer for the same id supersedes the old one, whether it
            // is still streaming or already held awaiting approval; clean it up.
            // Dropping the assembler handle closes its channel, so the old task
            // aborts its staged `.part` files on its own.
            assemblers.remove(&key);
            if let Some((old, _)) = held.remove(&key) {
                old.abort().await;
            }
            // bound the number of batches a peer can hold open, counting both
            // in-progress and held-for-approval batches so prompt mode can't be
            // abused to pin unbounded disk behind unanswered prompts
            let inflight = assemblers.keys().filter(|(f, _)| f == fp).count()
                + held.keys().filter(|(f, _)| f == fp).count();
            if inflight >= transfer::MAX_INFLIGHT_BATCHES_PER_PEER {
                log::warn!("too many in-flight batches from {fp}; rejecting offer {batch}");
                return;
            }
            match IncomingBatch::new(dest_dir, batch, &files).await {
                Ok(b) => {
                    let generation = *next_generation;
                    *next_generation += 1;
                    let assembler =
                        spawn_assembler(fp.to_string(), batch, generation, b, report_tx.clone());
                    assemblers.insert(key, assembler);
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
            if let Some(a) = assemblers.get(&key) {
                // Backpressure: awaits only when this batch's bounded queue is
                // full (throttling the peer via TCP), never on the disk write
                // itself. A closed channel means the task already ended (a write
                // error it reported via `report_tx`); drop the stale handle.
                if a.tx
                    .send(AssemblerMsg::Chunk { index, bytes })
                    .await
                    .is_err()
                {
                    assemblers.remove(&key);
                }
            }
        }
        DataMsg::FileEnd { batch, hashes } => {
            let key = (fp.to_string(), batch);
            // hand the terminator to the task and drop our handle: no more chunks
            // will arrive for this batch. The task assembles the final bytes and
            // reports back (`BatchReport::Assembled`) for verify + commit/hold.
            if let Some(a) = assemblers.remove(&key) {
                let _ = a.tx.send(AssemblerMsg::End { hashes }).await;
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

/// Spawn the dedicated assembler task for one inbound batch. It owns the
/// [`IncomingBatch`] and applies every chunk write **off** the data-plane loop,
/// so a large (multi-GiB) transfer never stalls clipboard/control handling and
/// concurrent batches make progress in parallel.
///
/// - `AssemblerMsg::Chunk` → append to disk; a write error aborts the batch
///   (removing its staged files) and reports [`BatchReport::Failed`].
/// - `AssemblerMsg::End` → hand the fully-written batch back to the loop via
///   [`BatchReport::Assembled`] for verify + commit/hold (keeping all `held`/
///   prompt logic on the loop, unchanged).
/// - channel closed before `End` (peer disconnect, superseding offer, heartbeat
///   timeout — all drop the loop's handle) → abort the batch so no `.part`
///   files leak, matching the previous inline cleanup guarantees.
fn spawn_assembler(
    fp: String,
    batch: u64,
    generation: u64,
    mut incoming: IncomingBatch,
    report_tx: Sender<Report>,
) -> Assembler {
    let (tx, mut rx) = bounded::channel::<AssemblerMsg>(INBOUND_CHUNK_BOUND);
    spawn_local(async move {
        loop {
            match rx.recv().await {
                Some(AssemblerMsg::Chunk { index, bytes }) => {
                    if let Err(e) = incoming.write_chunk(index, &bytes).await {
                        incoming.abort().await;
                        let _ = report_tx.send(Report {
                            fp,
                            batch,
                            generation,
                            report: BatchReport::Failed {
                                reason: e.to_string(),
                            },
                        });
                        return;
                    }
                }
                Some(AssemblerMsg::End { hashes }) => {
                    let _ = report_tx.send(Report {
                        fp,
                        batch,
                        generation,
                        report: BatchReport::Assembled {
                            batch: incoming,
                            hashes,
                        },
                    });
                    return;
                }
                // the loop dropped our handle before a `FileEnd`: the transfer
                // was interrupted, so nothing should linger on disk.
                None => {
                    incoming.abort().await;
                    return;
                }
            }
        }
    });
    Assembler { tx, generation }
}

/// Whether a `BatchReport` for `key`/`generation` has been *superseded*: a
/// different-generation assembler now occupies the same `(fingerprint, batch)`
/// key. This happens when a resent `FileOffer` for the key is drained from the
/// data-plane loop *ahead* of a still-in-flight report from the old assembler
/// (the offer and the report arrive on separate `select!` arms). A superseded
/// report must not act on the fresh batch — neither evict it (`Failed`) nor
/// finalize the stale one over it (`Assembled`).
fn report_superseded(
    assemblers: &HashMap<(String, u64), Assembler>,
    key: &(String, u64),
    generation: u64,
) -> bool {
    assemblers
        .get(key)
        .is_some_and(|a| a.generation != generation)
}

/// Drop the assembler handle for `key` in response to a `BatchReport::Failed`,
/// unless it has been superseded by a fresh assembler (see [`report_superseded`]).
fn drop_failed_assembler(
    assemblers: &mut HashMap<(String, u64), Assembler>,
    key: (String, u64),
    generation: u64,
) {
    if !report_superseded(assemblers, &key, generation) {
        assemblers.remove(&key);
    }
}

/// Handle a `BatchReport::Assembled`: finalize the fully-received batch
/// (verify + commit/hold via [`finalize_batch`]) unless it has been superseded
/// by a resent `FileOffer` for the same key (see [`report_superseded`]). A
/// superseded batch is aborted so its staged `.part` files don't leak and its
/// data can't be committed/held over the fresh transfer that replaced it.
#[allow(clippy::too_many_arguments)]
async fn finalize_or_discard(
    fp: &str,
    batch: u64,
    generation: u64,
    b: IncomingBatch,
    hashes: &[[u8; 32]],
    prompt_incoming: bool,
    assemblers: &HashMap<(String, u64), Assembler>,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    event_tx: &Sender<ShareEvent>,
) {
    if report_superseded(assemblers, &(fp.to_string(), batch), generation) {
        log::debug!("discarding superseded batch {batch} from {fp}");
        b.abort().await;
        return;
    }
    finalize_batch(fp, batch, b, hashes, prompt_incoming, held, event_tx).await;
}

/// Verify a fully-assembled batch and either commit it (surfacing
/// [`ShareEvent::FilesReceived`]) or, in `accept_files = prompt` mode, hold it
/// uncommitted for the user's decision (surfacing
/// [`ShareEvent::IncomingFilesPending`]). Runs on the data-plane loop — the
/// heavy chunk writes already happened on the assembler task, so this only does
/// the cheap finalize (hasher finalize + flush + atomic renames).
async fn finalize_batch(
    fp: &str,
    batch: u64,
    mut b: IncomingBatch,
    hashes: &[[u8; 32]],
    prompt_incoming: bool,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    event_tx: &Sender<ShareEvent>,
) {
    if let Err(e) = b.verify(hashes).await {
        log::warn!("file transfer from {fp} rejected: {e}");
        b.abort().await;
        return;
    }
    if prompt_incoming {
        // hold the verified-but-uncommitted batch; the final files only appear
        // once the user accepts (see `RespondToFileOffer`). The `.part` files
        // stay quarantined meanwhile and are removed on decline / timeout /
        // disconnect, so nothing leaks.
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
        held.insert((fp.to_string(), batch), (b, Instant::now()));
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

/// Remove and `abort` every held offer whose receipt time is older than
/// `HELD_BATCH_TTL` relative to `now`, so a peer can't pin disk behind an
/// unanswered prompt. Each removal emits `ShareEvent::FileOfferExpired`
/// (`TimedOut`) so the frontend can dismiss the stale accept prompt.
/// `now` is a parameter (rather than `Instant::now()` inside) so the expiry is
/// unit-testable without waiting out the real TTL.
async fn expire_held_offers(
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    now: Instant,
    event_tx: &Sender<ShareEvent>,
) {
    let expired: Vec<_> = held
        .iter()
        .filter(|(_, (_, t))| now.duration_since(*t) >= HELD_BATCH_TTL)
        .map(|(k, _)| k.clone())
        .collect();
    for key in expired {
        if let Some((b, _)) = held.remove(&key) {
            log::info!(
                "file offer {} from {} expired unanswered; discarding",
                key.1,
                key.0
            );
            b.abort().await;
            let _ = event_tx.send(ShareEvent::FileOfferExpired {
                fingerprint: key.0.clone(),
                batch: key.1,
                reason: FileOfferExpiredReason::TimedOut,
            });
        }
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
    assemblers: &mut HashMap<(String, u64), Assembler>,
    held: &mut HashMap<(String, u64), (IncomingBatch, Instant)>,
    event_tx: &Sender<ShareEvent>,
) {
    // drop any in-flight inbound transfers from this peer; a FileEnd can no
    // longer arrive on the dead connection. Dropping the assembler handle closes
    // its channel, so each task aborts its own staged `.part` files.
    assemblers.retain(|(f, _), _| f != fp);
    // also drop any held (awaiting-approval) batches; the user can no longer
    // usefully accept files from a disconnected sender. Each held batch had an
    // accept prompt raised for it, so tell the frontend to dismiss it.
    let stale_held: Vec<_> = held.keys().filter(|(f, _)| f == fp).cloned().collect();
    for key in stale_held {
        if let Some((b, _)) = held.remove(&key) {
            b.abort().await;
            let _ = event_tx.send(ShareEvent::FileOfferExpired {
                fingerprint: key.0.clone(),
                batch: key.1,
                reason: FileOfferExpiredReason::PeerDisconnected,
            });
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

    /// A unique scratch directory under the system temp dir (mirrors the helper
    /// in `transfer`'s tests, so no extra dev-dependency is needed).
    fn unique_base() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mh-manager-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Build a held, verified batch so the expiry/abort tests can populate
    /// `held` without a real transfer.
    async fn make_held_batch(name: &str) -> IncomingBatch {
        let offer = [protocol::FileMeta {
            name: name.to_string(),
            size: 0,
        }];
        IncomingBatch::new(&unique_base(), 0, &offer).await.unwrap()
    }

    // a held offer left unanswered past `HELD_BATCH_TTL` is discarded AND
    // reported to the frontend (so it can dismiss the stale accept prompt),
    // while a still-fresh offer is left untouched with no event.
    #[tokio::test]
    async fn ttl_expiry_emits_file_offer_expired() {
        let (event_tx, mut event_rx) = channel::<ShareEvent>();
        let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
        let batch = make_held_batch("a.txt").await;
        let t0 = Instant::now();
        held.insert(("peerfp".to_string(), 7), (batch, t0));

        // still within the TTL: nothing expires, nothing is emitted.
        expire_held_offers(&mut held, t0, &event_tx).await;
        assert_eq!(held.len(), 1, "fresh offer must not be expired");

        // past the TTL: the offer is removed and a TimedOut event is emitted.
        expire_held_offers(
            &mut held,
            t0 + HELD_BATCH_TTL + Duration::from_secs(1),
            &event_tx,
        )
        .await;
        assert!(held.is_empty(), "expired offer must be removed");

        drop(event_tx);
        let mut events = Vec::new();
        while let Some(e) = event_rx.recv().await {
            events.push(e);
        }
        assert_eq!(events.len(), 1, "exactly one expiry event");
        assert!(matches!(
            &events[0],
            ShareEvent::FileOfferExpired { fingerprint, batch, reason: FileOfferExpiredReason::TimedOut }
                if fingerprint == "peerfp" && *batch == 7
        ));
    }

    // tearing down a peer drops its held offer and reports it as
    // `PeerDisconnected` so the frontend dismisses the stale prompt. An
    // unrelated peer's held offer is left alone.
    #[tokio::test]
    async fn abort_peer_transfers_emits_file_offer_expired() {
        let (event_tx, mut event_rx) = channel::<ShareEvent>();
        let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
        let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();

        let gone = make_held_batch("a.txt").await;
        let other = make_held_batch("b.txt").await;
        held.insert(("gone".to_string(), 1), (gone, Instant::now()));
        held.insert(("other".to_string(), 2), (other, Instant::now()));

        abort_peer_transfers("gone", &mut assemblers, &mut held, &event_tx).await;

        assert!(!held.contains_key(&("gone".to_string(), 1)), "dropped");
        assert!(
            held.contains_key(&("other".to_string(), 2)),
            "unrelated peer untouched"
        );

        drop(event_tx);
        let mut events = Vec::new();
        while let Some(e) = event_rx.recv().await {
            events.push(e);
        }
        assert_eq!(events.len(), 1, "only the disconnected peer's offer");
        assert!(matches!(
            &events[0],
            ShareEvent::FileOfferExpired { fingerprint, batch, reason: FileOfferExpiredReason::PeerDisconnected }
                if fingerprint == "gone" && *batch == 1
        ));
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

    // ---- per-batch assembler / head-of-line-blocking tests ----------

    use crate::protocol::FileMeta;
    use sha2::{Digest, Sha256};

    fn unique_dst() -> PathBuf {
        std::env::temp_dir().join(format!(
            "mh-manager-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// Head-of-line: routing a `FileChunk` hands it to the batch's dedicated
    /// assembler task instead of writing it inline on the loop, so bulk bytes do
    /// not block control traffic. We assert (a) the byte is *not* on disk right
    /// after routing (the write is offloaded, not done on the routing path) and
    /// (b) a clipboard frame is still applied while the chunk write is pending —
    /// i.e. control is not serialized behind the batch — then (c) the batch
    /// still commits correctly once driven to completion.
    #[tokio::test]
    async fn assembler_offloads_writes_and_keeps_control_responsive() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (report_tx, mut report_rx) = channel::<Report>();
                let (event_tx, mut event_rx) = channel::<ShareEvent>();
                let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
                let mut generation: u64 = 0;
                let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
                let mut clip = ClipHashes::default();
                let dst = unique_dst();
                let fp = "peerA";

                route_file_msg(
                    fp,
                    DataMsg::FileOffer {
                        batch: 1,
                        files: vec![FileMeta {
                            name: "big.bin".into(),
                            size: 4,
                        }],
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;

                route_file_msg(
                    fp,
                    DataMsg::FileChunk {
                        batch: 1,
                        index: 0,
                        bytes: b"data".to_vec(),
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;

                // The routing path only hands the chunk to the task's queue; it
                // must not perform the disk write itself. The `.part` file exists
                // (created on the offer) but is still empty because the assembler
                // task has not been polled yet.
                let part = dst.join("batch-1").join(".big.bin.part");
                let len = std::fs::metadata(&part).expect("staged .part file").len();
                assert_eq!(len, 0, "chunk must not be written inline on the loop path");

                // Meanwhile a control message (clipboard) is applied immediately,
                // not stuck behind the batch's bulk write.
                apply_inbound(
                    DataMsg::ClipboardText("hi".into()),
                    &None,
                    &mut clip,
                    &event_tx,
                )
                .await;
                assert!(
                    matches!(
                        event_rx.recv().await,
                        Some(ShareEvent::ClipboardTextReceived)
                    ),
                    "clipboard must be handled while the bulk write is still pending"
                );

                // Now finish the batch and drive it to completion.
                let hash: [u8; 32] = Sha256::digest(b"data").into();
                route_file_msg(
                    fp,
                    DataMsg::FileEnd {
                        batch: 1,
                        hashes: vec![hash],
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;

                let report = report_rx.recv().await.expect("assembler report");
                let (b, hashes) = match report.report {
                    BatchReport::Assembled { batch, hashes } => (batch, hashes),
                    BatchReport::Failed { reason } => panic!("unexpected failure: {reason}"),
                };
                finalize_batch(fp, report.batch, b, &hashes, false, &mut held, &event_tx).await;

                match event_rx.recv().await {
                    Some(ShareEvent::FilesReceived(paths)) => {
                        assert_eq!(paths.len(), 1);
                        assert_eq!(tokio::fs::read(&paths[0]).await.unwrap(), b"data");
                    }
                    other => panic!("expected FilesReceived, got {other:?}"),
                }

                tokio::fs::remove_dir_all(&dst).await.ok();
            })
            .await;
    }

    /// Concurrent batches must not serialize behind each other: a second batch
    /// that finishes streaming completes (verify + commit) while the first is
    /// still in flight, because each assembles on its own task.
    #[tokio::test]
    async fn concurrent_batches_do_not_serialize() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (report_tx, mut report_rx) = channel::<Report>();
                let (event_tx, _event_rx) = channel::<ShareEvent>();
                let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
                let mut generation: u64 = 0;
                let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
                let dst = unique_dst();
                let fp = "peerA";

                let offer = |batch: u64, name: &str| DataMsg::FileOffer {
                    batch,
                    files: vec![FileMeta {
                        name: name.into(),
                        size: 1,
                    }],
                };

                for (batch, name) in [(1u64, "a.bin"), (2u64, "b.bin")] {
                    route_file_msg(
                        fp,
                        offer(batch, name),
                        &mut assemblers,
                        &mut held,
                        &dst,
                        &report_tx,
                        &mut generation,
                    )
                    .await;
                }

                // interleave the two batches' chunks, then finish batch 2 first
                for (batch, byte) in [(1u64, b'A'), (2u64, b'B')] {
                    route_file_msg(
                        fp,
                        DataMsg::FileChunk {
                            batch,
                            index: 0,
                            bytes: vec![byte],
                        },
                        &mut assemblers,
                        &mut held,
                        &dst,
                        &report_tx,
                        &mut generation,
                    )
                    .await;
                }
                route_file_msg(
                    fp,
                    DataMsg::FileEnd {
                        batch: 2,
                        hashes: vec![Sha256::digest(b"B").into()],
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;

                // batch 2 reports and commits while batch 1 is still streaming
                let report = report_rx.recv().await.expect("report");
                assert_eq!(report.batch, 2, "batch 2 must finish without waiting on 1");
                assert!(
                    assemblers.contains_key(&(fp.to_string(), 1)),
                    "batch 1 must still be in flight (not serialized behind batch 2)"
                );
                let (b, hashes) = match report.report {
                    BatchReport::Assembled { batch, hashes } => (batch, hashes),
                    BatchReport::Failed { reason } => panic!("unexpected failure: {reason}"),
                };
                finalize_batch(fp, report.batch, b, &hashes, false, &mut held, &event_tx).await;

                // now finish batch 1 too
                route_file_msg(
                    fp,
                    DataMsg::FileEnd {
                        batch: 1,
                        hashes: vec![Sha256::digest(b"A").into()],
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;
                let report = report_rx.recv().await.expect("report");
                assert_eq!(report.batch, 1);

                tokio::fs::remove_dir_all(&dst).await.ok();
            })
            .await;
    }

    /// An interrupted transfer (peer disconnect via `abort_peer_transfers`) must
    /// leave nothing staged on disk: dropping the assembler handle closes its
    /// channel, and the task removes its `.part` directory before exiting.
    #[tokio::test]
    async fn interrupted_transfer_leaves_no_staged_files() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (report_tx, _report_rx) = channel::<Report>();
                let (event_tx, _event_rx) = channel::<ShareEvent>();
                let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
                let mut generation: u64 = 0;
                let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
                let dst = unique_dst();
                let fp = "peerA";

                route_file_msg(
                    fp,
                    DataMsg::FileOffer {
                        batch: 5,
                        files: vec![FileMeta {
                            name: "partial.bin".into(),
                            size: 8,
                        }],
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;
                route_file_msg(
                    fp,
                    DataMsg::FileChunk {
                        batch: 5,
                        index: 0,
                        bytes: b"half".to_vec(),
                    },
                    &mut assemblers,
                    &mut held,
                    &dst,
                    &report_tx,
                    &mut generation,
                )
                .await;

                let dir = dst.join("batch-5");
                assert!(dir.exists(), "staging dir should exist mid-transfer");

                // peer drops: abort all its in-flight batches
                abort_peer_transfers(fp, &mut assemblers, &mut held, &event_tx).await;
                assert!(assemblers.is_empty());

                // let the assembler task observe the closed channel and clean up
                for _ in 0..1000 {
                    if !dir.exists() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(
                    !dir.exists(),
                    "interrupted transfer must leave nothing on disk"
                );

                tokio::fs::remove_dir_all(&dst).await.ok();
            })
            .await;
    }

    /// A full multi-chunk, multi-file round trip through the routing + assembler
    /// + finalize path preserves the receive-side guarantees (sanitize, size,
    /// sha256 verify, atomic rename) end to end via the real message stream.
    #[tokio::test]
    async fn assembler_round_trip_preserves_guarantees() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // build the wire messages with the real sender
                let src = unique_dst();
                tokio::fs::create_dir_all(&src).await.unwrap();
                let a = src.join("a.txt");
                let b = src.join("b.bin");
                tokio::fs::write(&a, b"hello world").await.unwrap();
                tokio::fs::write(&b, vec![9u8; protocol::FILE_CHUNK_SIZE * 2 + 3])
                    .await
                    .unwrap();
                let mut msgs = Vec::new();
                transfer::stream_files(7, &[a, b], |m| {
                    msgs.push(m);
                    std::future::ready(Ok(()))
                })
                .await
                .unwrap();

                let (report_tx, mut report_rx) = channel::<Report>();
                let (event_tx, mut event_rx) = channel::<ShareEvent>();
                let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
                let mut generation: u64 = 0;
                let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
                let dst = unique_dst();
                let fp = "peerA";

                for m in msgs {
                    route_file_msg(
                        fp,
                        m,
                        &mut assemblers,
                        &mut held,
                        &dst,
                        &report_tx,
                        &mut generation,
                    )
                    .await;
                }
                let report = report_rx.recv().await.expect("report");
                let (batch, hashes) = match report.report {
                    BatchReport::Assembled { batch, hashes } => (batch, hashes),
                    BatchReport::Failed { reason } => panic!("unexpected failure: {reason}"),
                };
                finalize_batch(
                    fp,
                    report.batch,
                    batch,
                    &hashes,
                    false,
                    &mut held,
                    &event_tx,
                )
                .await;

                match event_rx.recv().await {
                    Some(ShareEvent::FilesReceived(paths)) => {
                        assert_eq!(paths.len(), 2);
                        assert_eq!(tokio::fs::read(&paths[0]).await.unwrap(), b"hello world");
                        assert_eq!(
                            tokio::fs::read(&paths[1]).await.unwrap().len(),
                            protocol::FILE_CHUNK_SIZE * 2 + 3
                        );
                        // final names published, no `.part` left behind
                        assert!(paths.iter().all(|p| p.exists()));
                    }
                    other => panic!("expected FilesReceived, got {other:?}"),
                }

                tokio::fs::remove_dir_all(&src).await.ok();
                tokio::fs::remove_dir_all(&dst).await.ok();
            })
            .await;
    }

    /// A `BatchReport::Failed` from a *superseded* assembler must not evict the
    /// fresh assembler that reused the same `(fingerprint, batch)` key. The
    /// generation guard distinguishes them; a `Failed` for the live generation
    /// still evicts. (Regression for the ordering race across the two select
    /// arms.)
    #[test]
    fn stale_failed_report_does_not_evict_superseding_batch() {
        let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
        let key = ("peerA".to_string(), 1u64);

        // generation 1 is the currently-installed (fresh) assembler for the key
        let (tx, _rx) = bounded::channel::<AssemblerMsg>(1);
        assemblers.insert(key.clone(), Assembler { tx, generation: 1 });

        // a stale Failed from the superseded generation 0 must be ignored
        drop_failed_assembler(&mut assemblers, key.clone(), 0);
        assert!(
            assemblers.contains_key(&key),
            "stale Failed must not evict the fresh batch"
        );

        // a Failed matching the live generation does evict the handle
        drop_failed_assembler(&mut assemblers, key.clone(), 1);
        assert!(
            !assemblers.contains_key(&key),
            "Failed for the live generation must evict the handle"
        );
    }

    /// Symmetric to the `Failed` guard: a `BatchReport::Assembled` from a
    /// *superseded* assembler (its `(fingerprint, batch)` key reused by a newer
    /// `FileOffer` before the report is drained) must be discarded — its staged
    /// files aborted, nothing committed or held — not finalized over the fresh
    /// batch. A report for the live generation still finalizes normally.
    ///
    #[tokio::test]
    async fn stale_assembled_report_is_discarded_not_committed() {
        let (event_tx, mut event_rx) = channel::<ShareEvent>();
        let mut held: HashMap<(String, u64), (IncomingBatch, Instant)> = HashMap::new();
        let dst = unique_dst();
        let fp = "peerA";
        let meta = |name: &str| FileMeta {
            name: name.into(),
            size: 4,
        };

        // a fully-staged batch from the old (generation 0) transfer
        let stale = IncomingBatch::new(&dst, 1, &[meta("f.bin")]).await.unwrap();
        let stale_dir = dst.join("batch-1");
        assert!(stale_dir.exists());

        // a resent FileOffer already installed a fresh assembler (generation 1)
        // under the same key before the stale report is drained
        let mut assemblers: HashMap<(String, u64), Assembler> = HashMap::new();
        let (tx, _rx) = bounded::channel::<AssemblerMsg>(1);
        assemblers.insert((fp.to_string(), 1), Assembler { tx, generation: 1 });

        // the stale (generation 0) report is discarded: aborted, not finalized
        finalize_or_discard(
            fp,
            1,
            0,
            stale,
            &[[0u8; 32]],
            false,
            &assemblers,
            &mut held,
            &event_tx,
        )
        .await;
        assert!(held.is_empty(), "superseded batch must not be held");
        assert!(
            !stale_dir.exists(),
            "superseded batch's staging dir must be removed, not leaked"
        );

        // a report for the live generation (no superseding assembler) finalizes:
        // the key is unoccupied (its assembler completed), so the batch commits.
        assemblers.clear();
        let mut good = IncomingBatch::new(&dst, 2, &[meta("g.bin")]).await.unwrap();
        good.write_chunk(0, b"data").await.unwrap();
        let hash: [u8; 32] = Sha256::digest(b"data").into();
        finalize_or_discard(
            fp,
            2,
            5,
            good,
            &[hash],
            false,
            &assemblers,
            &mut held,
            &event_tx,
        )
        .await;
        match event_rx.recv().await {
            Some(ShareEvent::FilesReceived(paths)) => {
                assert_eq!(paths.len(), 1);
                assert_eq!(tokio::fs::read(&paths[0]).await.unwrap(), b"data");
            }
            other => panic!("live-generation report must finalize, got {other:?}"),
        }

        tokio::fs::remove_dir_all(&dst).await.ok();
    }
}
