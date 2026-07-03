//! [`ShareManager`] owns the data-plane: a TLS listener, outbound dialing,
//! per-peer reliable connections, and automatic clipboard synchronization.
//!
//! It runs as a single `spawn_local` task (the whole service is single-threaded,
//! see `main.rs`) and surfaces [`ShareEvent`]s that the service drains from its
//! `tokio::select!` loop, mirroring how `Capture`/`Emulation` are integrated.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use local_channel::mpsc::{Receiver, Sender, channel};
use rustls::{ClientConfig, ServerConfig};
use tokio::sync::mpsc as bounded;
use tokio::task::{JoinHandle, spawn_local};

use crate::channel as transport;
use crate::channel::Connection;
use crate::clipboard::{Clipboard, Image};
use crate::protocol::{self, DataMsg, ShelfContent};
use crate::shelf::{self, Shelf};
use crate::transfer::{self, IncomingBatch};

/// how often the local clipboard is polled for changes
const POLL_INTERVAL: Duration = Duration::from_millis(700);
/// delay between outbound dial attempts
const RETRY_DELAY: Duration = Duration::from_secs(3);
/// number of dial attempts before giving up (peer may simply be offline)
const DIAL_ATTEMPTS: usize = 5;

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
    /// an outbound batch finished streaming to peers (`count` files)
    FilesSent { count: usize },
    /// an outbound batch failed to stream (e.g. a file became unreadable)
    FilesSendFailed(String),
    /// the clipboard shelf changed (item pushed/removed/pinned, locally or from
    /// a peer). Carries a snapshot of the current entries, newest first.
    ShelfChanged(Vec<ShelfItemInfo>),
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
    /// ensure a reliable channel to `addr` exists (dial if necessary)
    EnsurePeer(SocketAddr),
    /// rebind the inbound TCP listener to a new port (follows the input plane)
    ChangePort(u16),
    /// stream the given files to every connected peer
    SendFiles(Vec<PathBuf>),
    /// stream the given files only to the peer with this fingerprint
    SendFilesTo(String, Vec<PathBuf>),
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

    /// Ensure a reliable channel to `addr` exists (dials if not already).
    pub fn ensure_peer(&self, addr: SocketAddr) {
        let _ = self.cmd_tx.send(ShareCmd::EnsurePeer(addr));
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
    // base directory received files are written into
    let dest_dir = transfer::received_dir();
    // monotonic source of outbound batch ids
    let mut next_batch: u64 = 0;

    let mut poll = tokio::time::interval(POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(ShareCmd::EnsurePeer(addr)) => {
                    if !connecting.contains(&addr) && !connected.contains(&addr) {
                        connecting.insert(addr);
                        let client_config = client_config.clone();
                        let conn_tx = conn_tx.clone();
                        spawn_local(async move {
                            let _ = conn_tx.send(dial_with_retry(addr, client_config).await);
                        });
                    }
                }
                Some(ShareCmd::ChangePort(new_port)) => {
                    if let Some(task) = accept_task.take() {
                        task.abort();
                    }
                    accept_task =
                        spawn_accept(new_port, server_config.clone(), conn_tx.clone()).await;
                }
                Some(ShareCmd::SendFiles(paths)) => {
                    // snapshot every connected peer's bulk queue; the stream task
                    // pushes each framed message to all of them. Files use the
                    // bulk queue so they don't starve clipboard updates.
                    let targets: Vec<bounded::Sender<Arc<DataMsg>>> =
                        peers.values().map(|p| p.bulk_tx.clone()).collect();
                    if targets.is_empty() {
                        // surface this to the frontend; otherwise a send with no
                        // paired machine looks like a silent no-op (no toast).
                        log::warn!("send-files: no connected peer to send to");
                        let _ = event_tx.send(ShareEvent::FilesSendFailed(
                            "no connected peer to send to".into(),
                        ));
                    } else {
                        let batch = next_batch;
                        next_batch += 1;
                        spawn_send_batch(batch, paths, targets, event_tx.clone());
                    }
                }
                Some(ShareCmd::SendFilesTo(fp, paths)) => match peers.get(&fp) {
                    Some(peer) => {
                        let batch = next_batch;
                        next_batch += 1;
                        spawn_send_batch(batch, paths, vec![peer.bulk_tx.clone()], event_tx.clone());
                    }
                    None => {
                        log::warn!("send-files: peer {fp} is not connected");
                        let _ = event_tx.send(ShareEvent::FilesSendFailed(format!(
                            "peer {fp} is not connected"
                        )));
                    }
                },
                Some(ShareCmd::SetClipboardSyncMode(mode)) => {
                    if clip_mode != mode {
                        log::info!("clipboard sync mode -> {mode:?}");
                        clip_mode = mode;
                    }
                }
                Some(ShareCmd::SyncClipboardNow) => {
                    sync_clipboard_now(
                        &clipboard,
                        &mut peers,
                        &mut connecting,
                        &mut connected,
                        &client_config,
                        &conn_tx,
                        &mut clip,
                        &event_tx,
                    )
                    .await
                }
                Some(ShareCmd::PushClipboardToShelf) => {
                    push_clipboard_to_shelf(
                        &clipboard,
                        &mut shelf,
                        &mut peers,
                        &mut connecting,
                        &mut connected,
                        &client_config,
                        &conn_tx,
                        &mut clip,
                        &event_tx,
                    )
                    .await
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
                Some(ShareCmd::Shutdown) | None => break,
            },
            established = conn_rx.recv() => match established {
                Some(Established::Conn(conn, dialed)) => {
                    connecting.remove(&conn.peer);
                    let id = next_id;
                    next_id += 1;
                    register_connection(
                        conn, dialed, id, &our_fingerprint,
                        &mut peers, &mut connected, &inbound_tx, &event_tx,
                    );
                }
                Some(Established::DialFailed(addr)) => { connecting.remove(&addr); }
                None => {}
            },
            inbound = inbound_rx.recv() => {
                if let Some((fp, id, msg)) = inbound {
                    match msg {
                        None => {
                            // only act on a disconnect from the *current* connection;
                            // a superseded connection's reader is ignored.
                            if peers.get(&fp).is_some_and(|p| p.id == id) {
                                handle_disconnect(
                                    &fp,
                                    &mut peers,
                                    &mut connecting,
                                    &mut connected,
                                    &client_config,
                                    &conn_tx,
                                    &event_tx,
                                );
                                // drop any in-flight inbound transfers from this peer;
                                // a FileEnd can no longer arrive on the dead connection
                                let stale: Vec<_> = batches
                                    .keys()
                                    .filter(|(f, _)| *f == fp)
                                    .cloned()
                                    .collect();
                                for key in stale {
                                    if let Some(b) = batches.remove(&key) {
                                        b.abort().await;
                                    }
                                }
                            }
                        }
                        Some(msg) => match msg {
                            DataMsg::ClipboardText(_) | DataMsg::ClipboardImage { .. } => {
                                apply_inbound(msg, &clipboard, &mut clip, &event_tx).await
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
                            file_msg => {
                                handle_file_msg(
                                    &fp, file_msg, &mut batches, &dest_dir, &event_tx,
                                )
                                .await
                            }
                        },
                    }
                }
            },
            _ = poll.tick() => {
                poll_clipboard(
                    &clipboard,
                    &mut peers,
                    &mut connecting,
                    &mut connected,
                    &client_config,
                    &conn_tx,
                    &mut clip,
                    clip_mode,
                    &event_tx,
                )
                .await
            }
        }
    }

    if let Some(task) = accept_task.take() {
        task.abort();
    }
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
/// We pick a single canonical one deterministically: the connection *dialed by
/// the peer with the smaller fingerprint*. Both ends evaluate the same rule and
/// therefore keep the same physical socket.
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
) {
    let fp = conn.fingerprint.clone();
    let addr = conn.peer;
    // the canonical connection is the one dialed by the smaller fingerprint:
    // if our fingerprint is smaller we keep the one we dialed, else the inbound.
    let we_should_keep_dialed = our_fingerprint < fp.as_str();
    let is_canonical = dialed == we_should_keep_dialed;

    if let Some(existing) = peers.get(&fp) {
        let existing_is_canonical = existing.dialed == we_should_keep_dialed;
        let existing_addr = existing.addr;
        if existing_is_canonical || !is_canonical {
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
        // file and shelf messages are routed elsewhere, never here
        DataMsg::ShelfItem(_)
        | DataMsg::FileOffer { .. }
        | DataMsg::FileChunk { .. }
        | DataMsg::FileEnd { .. } => {}
    }
}

/// Route an inbound file-transfer message into its batch: open files on
/// `FileOffer`, append bytes on `FileChunk`, and verify + surface paths on
/// `FileEnd`. Batches are keyed by `(peer fingerprint, batch id)` so transfers
/// from different peers (or reused ids after completion) never collide.
async fn handle_file_msg(
    fp: &str,
    msg: DataMsg,
    batches: &mut HashMap<(String, u64), IncomingBatch>,
    dest_dir: &Path,
    event_tx: &Sender<ShareEvent>,
) {
    match msg {
        DataMsg::FileOffer { batch, files } => {
            let key = (fp.to_string(), batch);
            // a resent offer for the same id supersedes the old one; clean it up
            if let Some(old) = batches.remove(&key) {
                old.abort().await;
            }
            // bound the number of incomplete batches a peer can hold open
            let inflight = batches.keys().filter(|(f, _)| f == fp).count();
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
            if let Some(b) = batches.remove(&(fp.to_string(), batch)) {
                match b.finish(&hashes).await {
                    Ok(paths) => {
                        log::info!("received {} file(s) from {fp}", paths.len());
                        // offer them for "paste as files" in the native file
                        // manager; best-effort, never fails the transfer. Run on
                        // a blocking thread so the subprocess/clipboard syscalls
                        // never stall the single-threaded event loop.
                        let for_clipboard = paths.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) = crate::clipboard_files::set_files(&for_clipboard) {
                                log::debug!("could not place received files on clipboard: {e}");
                            }
                        });
                        let _ = event_tx.send(ShareEvent::FilesReceived(paths));
                    }
                    Err(e) => log::warn!("file transfer from {fp} rejected: {e}"),
                }
            }
        }
        // clipboard and shelf messages are handled elsewhere
        DataMsg::ClipboardText(_) | DataMsg::ClipboardImage { .. } | DataMsg::ShelfItem(_) => {}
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
#[allow(clippy::too_many_arguments)]
async fn push_clipboard_to_shelf(
    clipboard: &Option<Clipboard>,
    shelf: &mut Shelf,
    peers: &mut HashMap<String, Peer>,
    connecting: &mut HashSet<SocketAddr>,
    connected: &mut HashSet<SocketAddr>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    clip: &mut ClipHashes,
    event_tx: &Sender<ShareEvent>,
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
        connecting,
        connected,
        client_config,
        conn_tx,
        DataMsg::ShelfItem(content),
        event_tx,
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

/// Poll the local clipboard and broadcast any change to all connected peers.
///
/// In [`ClipboardSyncMode::Manual`] the last-seen hashes are still advanced (so
/// returning to `Auto` does not re-broadcast content that changed while in
/// manual mode), but nothing is transmitted — only [`sync_clipboard_now`] sends.
#[allow(clippy::too_many_arguments)]
async fn poll_clipboard(
    clipboard: &Option<Clipboard>,
    peers: &mut HashMap<String, Peer>,
    connecting: &mut HashSet<SocketAddr>,
    connected: &mut HashSet<SocketAddr>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    clip: &mut ClipHashes,
    mode: ClipboardSyncMode,
    event_tx: &Sender<ShareEvent>,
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
                        connecting,
                        connected,
                        client_config,
                        conn_tx,
                        DataMsg::ClipboardText(text),
                        event_tx,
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
                    connecting,
                    connected,
                    client_config,
                    conn_tx,
                    DataMsg::ClipboardImage {
                        width: img.width,
                        height: img.height,
                        rgba: img.rgba,
                    },
                    event_tx,
                );
            }
        }
    }
}

/// Broadcast the clipboard's current contents to every connected peer right
/// now, independent of the sync mode (the on-demand trigger). Updates the
/// last-seen hashes so a subsequent `Auto` poll does not immediately re-send the
/// same content.
#[allow(clippy::too_many_arguments)]
async fn sync_clipboard_now(
    clipboard: &Option<Clipboard>,
    peers: &mut HashMap<String, Peer>,
    connecting: &mut HashSet<SocketAddr>,
    connected: &mut HashSet<SocketAddr>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    clip: &mut ClipHashes,
    event_tx: &Sender<ShareEvent>,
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
                connecting,
                connected,
                client_config,
                conn_tx,
                DataMsg::ClipboardText(text),
                event_tx,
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
                connecting,
                connected,
                client_config,
                conn_tx,
                DataMsg::ClipboardImage {
                    width: img.width,
                    height: img.height,
                    rgba: img.rgba,
                },
                event_tx,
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

#[allow(clippy::too_many_arguments)]
fn broadcast(
    peers: &mut HashMap<String, Peer>,
    connecting: &mut HashSet<SocketAddr>,
    connected: &mut HashSet<SocketAddr>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    msg: DataMsg,
    event_tx: &Sender<ShareEvent>,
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
    // A dead writer means the socket is gone; route through the same disconnect
    // path as a reader-detected close so dialed peers are transparently redialed
    // (the reader's later `None` is then a no-op — the peer is already removed).
    for fp in dead {
        handle_disconnect(
            &fp,
            peers,
            connecting,
            connected,
            client_config,
            conn_tx,
            event_tx,
        );
    }
}

/// Remove a disconnected peer and, if we originally dialed it, transparently
/// re-establish the channel so clipboard sync survives transient network drops.
/// Inbound-only peers have no known dial address, so the remote side (which
/// dialed us) is responsible for redialing them. Used by both the reader-detected
/// close path and `broadcast`'s dead-writer cleanup.
#[allow(clippy::too_many_arguments)]
fn handle_disconnect(
    fp: &str,
    peers: &mut HashMap<String, Peer>,
    connecting: &mut HashSet<SocketAddr>,
    connected: &mut HashSet<SocketAddr>,
    client_config: &Arc<ClientConfig>,
    conn_tx: &Sender<Established>,
    event_tx: &Sender<ShareEvent>,
) {
    let redial = peers.get(fp).and_then(|p| p.addr);
    remove_peer(fp, peers, connected, event_tx);
    if let Some(addr) = redial {
        // `connecting` guard avoids a double dial if both the writer and reader
        // observe the same drop.
        if connecting.insert(addr) {
            let client_config = client_config.clone();
            let conn_tx = conn_tx.clone();
            spawn_local(async move {
                let _ = conn_tx.send(dial_with_retry(addr, client_config).await);
            });
        }
    }
}

async fn dial_with_retry(addr: SocketAddr, client_config: Arc<ClientConfig>) -> Established {
    for attempt in 1..=DIAL_ATTEMPTS {
        match transport::dial(addr, client_config.clone()).await {
            Ok(conn) => return Established::Conn(conn, true),
            Err(e) => {
                log::debug!(
                    "data-plane dial {addr} failed (attempt {attempt}/{DIAL_ATTEMPTS}): {e}"
                );
                if attempt < DIAL_ATTEMPTS {
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        }
    }
    Established::DialFailed(addr)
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
}
