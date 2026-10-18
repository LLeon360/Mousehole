use crate::{
    capture::{Capture, CaptureType, ICaptureEvent},
    client::ClientManager,
    config::{AcceptFiles, Config, ConfigClient},
    connect::LanMouseConnection,
    crypto,
    discovery::{Discovery, DiscoveryEvent},
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    listen::{LanMouseListener, ListenerCreationError},
};
use futures::StreamExt;
use lan_mouse_ipc::{
    AsyncFrontendListener, ClientHandle, DEFAULT_PORT, FileOffer, FileOfferExpiredReason,
    FrontendEvent, FrontendRequest, IpcError, IpcListenerCreationError, Position, ShelfItem,
    Status,
};
use lan_mouse_share::{
    ClipboardSyncMode, EdgePosition, FileOfferExpiredReason as ShareFileOfferExpiredReason,
    ShareEvent, ShareManager,
};
use local_channel::mpsc::{Receiver, channel};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify};

/// how often to re-resolve active clients that still have no address.
const RESOLVE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Map the persisted `clipboard_auto_sync` boolean to the data-plane mode.
fn clipboard_sync_mode(auto: bool) -> ClipboardSyncMode {
    if auto {
        ClipboardSyncMode::Auto
    } else {
        ClipboardSyncMode::Manual
    }
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// reliable data-plane side-channel (clipboard / file transfer)
    share: ShareManager,
    /// dns resolver
    resolver: DnsResolver,
    /// mDNS peer discovery on the local network
    discovery: Discovery,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// our (D)TLS certificate, retained so we can fire one-shot pairing probes
    /// at a discovered peer without going through an active client
    cert: webrtc_dtls::crypto::Certificate,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// whether edge switching is enabled (`false` = suspended)
    switching_enabled: bool,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    /// fingerprint -> remote ip of currently connected data-plane peers, used to
    /// route a directed file send to the client at that address
    share_peers: HashMap<String, IpAddr>,
    /// when we last locked in response to a *peer* `LockAll`, used to debounce
    /// a peer spamming lock requests (each would otherwise spawn a thread +
    /// child process). `None` until the first peer-triggered lock.
    last_peer_lock: Option<Instant>,
    /// latest clipboard-shelf snapshot, cached so a (re)connecting frontend can
    /// be synced its current state in `sync_frontend`
    shelf: Vec<ShelfItem>,
    /// the client control is currently on, if any (pointer/keyboard has crossed
    /// to it). Cached so a (re)connecting frontend and a live config toggle can
    /// be synced the control-location indicator state.
    active_control: Option<ClientHandle>,
    /// data-plane addresses we've asked the share manager to keep dialing, per
    /// client. Tracked so a DNS re-resolution (or deactivation) can `StopPeer`
    /// the addresses that are no longer current instead of leaving them to be
    /// re-dialed forever after the client's ip set changed.
    share_desired: HashMap<ClientHandle, HashSet<SocketAddr>>,
    /// receives a client handle whenever its pong `alive`
    /// (emulation-availability) flag flips, so the per-client "controllable"
    /// indicator can be rebroadcast to the frontend.
    alive_rx: local_channel::mpsc::Receiver<ClientHandle>,
    /// fingerprints of peers we refused to connect to
    rejected_peers: Receiver<String>,
}

/// Minimum spacing between peer-triggered locks; further `LockAll`s from peers
/// within this window are ignored (the OS lock is idempotent anyway).
const PEER_LOCK_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        // notifies the service loop when a client's pong `alive` flag
        // flips, so the "controllable" indicator is rebroadcast
        let (alive_tx, alive_rx) = local_channel::mpsc::channel();
        let (rejected_tx, rejected_peers) = channel();
        let conn = LanMouseConnection::new(
            cert.clone(),
            client_manager.clone(),
            authorized_keys.clone(),
            rejected_tx,
            alive_tx,
        );

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::new(
            capture_backend,
            conn,
            config.release_bind(),
            config.return_bind(),
        );
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(emulation_backend, listener);

        // reliable data-plane side-channel (clipboard / file transfer), reusing
        // the same certificate + fingerprint authorization as the input plane
        let share_server_config = crypto::rustls_server_config(&cert, authorized_keys.clone())?;
        let share_client_config = crypto::rustls_client_config(&cert, authorized_keys.clone())?;
        let share = ShareManager::new(
            config.port(),
            public_key_fingerprint.clone(),
            share_server_config,
            share_client_config,
            config.accept_files() == AcceptFiles::Prompt,
            clipboard_sync_mode(config.clipboard_auto_sync()),
        )
        .await;

        // create dns resolver
        let resolver = DnsResolver::new()?;

        // advertise + browse for peers on the local network. mDNS being
        // unavailable (e.g. a sandbox without multicast) must not be fatal —
        // fall back to manual client setup.
        let instance_name = gethostname::gethostname().to_string_lossy().to_string();
        let discovery = match Discovery::new(
            config.port(),
            public_key_fingerprint.clone(),
            &instance_name,
        ) {
            Ok(discovery) => discovery,
            Err(e) => {
                log::warn!("mDNS discovery unavailable: {e}");
                Discovery::disabled()
            }
        };

        let port = config.port();
        let service = Self {
            config,
            capture,
            emulation,
            share,
            frontend_listener,
            resolver,
            discovery,
            authorized_keys,
            public_key_fingerprint,
            cert,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            switching_enabled: true,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            share_peers: Default::default(),
            last_peer_lock: None,
            shelf: Default::default(),
            active_control: None,
            share_desired: Default::default(),
            alive_rx,
            rejected_peers,
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        // periodically re-resolve active clients that still have no address, so
        // a name that failed to resolve at activation (e.g. a `.local` peer not
        // yet up, or a transient Windows mDNS "no such host") is retried on an
        // interval instead of never — pairs with the capture-side cross backoff
        // so an unresolved active client neither busy-loops nor stays stuck.
        let mut resolve_retry = tokio::time::interval(RESOLVE_RETRY_INTERVAL);
        resolve_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                event = self.share.event() => self.handle_share_event(event),
                handle = self.alive_rx.recv() => self.broadcast_client(handle.expect("channel closed")),
                event = self.resolver.event() => self.handle_resolver_event(event),
                event = self.discovery.event() => self.handle_discovery_event(event),
                _ = resolve_retry.tick() => self.retry_unresolved_clients(),
                fingerprint = self.rejected_peers.recv() => {
                    let fingerprint = fingerprint.expect("channel closed");
                    self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
                }
                _ = self.config.changed() => self.handle_config_change(),
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
            }
        }

        log::info!("terminating service ...");
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;
        log::debug!("terminating mDNS discovery ...");
        self.discovery.terminate();
        log::debug!("terminating data-plane ...");
        self.share.terminate();

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                if self.update_pos(handle, pos) {
                    self.save_config();
                }
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook)
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook)
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::SendFiles(paths) => self.share.send_files(paths),
            FrontendRequest::SendFilesTo(handle, paths) => self.send_files_to(handle, paths),
            FrontendRequest::SetSwitchingEnabled(enabled) => {
                self.set_switching_enabled(enabled);
            }
            FrontendRequest::RespondToFileOffer {
                fingerprint,
                batch,
                accept,
            } => self.share.respond_to_file_offer(fingerprint, batch, accept),
            FrontendRequest::ListFileOffers => self.share.list_file_offers(),
            FrontendRequest::LockAll => {
                log::info!("lock-all requested: locking peers and this machine");
                self.share.lock_all();
                // fork+exec off the single-threaded event loop so it never
                // stalls input/clipboard handling
                tokio::task::spawn_blocking(crate::lock::lock_session);
            }
            FrontendRequest::CopyFilesToClipboard(paths) => {
                self.share.copy_files_to_clipboard(paths)
            }
            FrontendRequest::SendClipboardFiles => self.send_clipboard_files(None),
            FrontendRequest::SendClipboardFilesTo(handle) => {
                self.send_clipboard_files(Some(handle))
            }
            FrontendRequest::SetClipboardAutoSync(auto) => {
                self.config.set_clipboard_auto_sync(auto);
                self.share
                    .set_clipboard_sync_mode(clipboard_sync_mode(auto));
                self.save_config();
            }
            FrontendRequest::SyncClipboard => self.share.sync_clipboard_now(),
            // Echo the nonce back so the sender can prove this connection's
            // request stream was read up to here (delivery guarantee).
            FrontendRequest::Ping(nonce) => self.notify_frontend(FrontendEvent::Pong(nonce)),
            FrontendRequest::ShelfPush => self.share.push_clipboard_to_shelf(),
            FrontendRequest::ShelfApply(id) => self.share.apply_shelf_item(id),
            FrontendRequest::ShelfRemove(id) => self.share.remove_shelf_item(id),
            FrontendRequest::ShelfPin(id, pinned) => self.share.pin_shelf_item(id, pinned),
            FrontendRequest::ShelfClear => self.share.clear_shelf(),
            FrontendRequest::AddDiscovered {
                name,
                fingerprint,
                addrs,
                port,
            } => {
                self.add_discovered(name, fingerprint, addrs, port);
                self.save_config();
            }
            FrontendRequest::InitiatePairing {
                fingerprint,
                addrs,
                port,
            } => self.initiate_pairing(fingerprint, addrs, port),
        }
    }

    /// Fire a one-shot dial at a discovered peer so it observes our fingerprint
    /// and can display the matching SAS pairing code. Authorizes nothing:
    /// the peer's fingerprint is only added once the user confirms the code.
    fn initiate_pairing(&self, fingerprint: String, addrs: Vec<IpAddr>, port: u16) {
        log::info!("initiating SAS pairing probe to {fingerprint} ({addrs:?}:{port})");
        crate::connect::spawn_pairing_probe(self.cert.clone(), addrs, port);
    }

    /// Trigger a "copy files to send": the data-plane task reads the OS
    /// clipboard (on a blocking worker, so the event loop never stalls) and
    /// streams the files — to every peer when `to` is `None`, or to a single
    /// client otherwise. An empty/unsupported clipboard is reported to the
    /// frontend by the manager rather than failing silently.
    fn send_clipboard_files(&mut self, to: Option<ClientHandle>) {
        match to {
            None => self.share.send_clipboard_files(None),
            Some(handle) => match self.peer_fingerprint_for(handle) {
                Some(fp) => self.share.send_clipboard_files(Some(fp)),
                None => {
                    log::warn!(
                        "send-clipboard-files: client {handle} not connected on the data plane"
                    );
                    self.notify_frontend(FrontendEvent::FilesSendFailed(
                        "target client is not connected on the data plane".into(),
                    ));
                }
            },
        }
    }

    /// Resolve a client handle to the certificate fingerprint of its connected
    /// data-plane peer, if any. A directed send matches by fingerprint so the
    /// bytes always reach the right machine.
    fn peer_fingerprint_for(&self, handle: ClientHandle) -> Option<String> {
        let mut ips: HashSet<IpAddr> = HashSet::new();
        if let Some(addr) = self.client_manager.active_addr(handle) {
            ips.insert(addr.ip());
        }
        if let Some(client_ips) = self.client_manager.get_ips(handle) {
            ips.extend(client_ips);
        }
        self.share_peers
            .iter()
            .find(|(_, ip)| ips.contains(ip))
            .map(|(fp, _)| fp.clone())
    }

    /// Route a directed file send to the data-plane peer that matches the given
    /// client's address. If the client is not currently reachable on the data
    /// plane the send fails (reported to the frontend) rather than broadcasting
    /// — a directed send must never leak files to other connected peers.
    ///
    /// Resolution is by fingerprint, so the bytes always reach the right
    /// machine; if two configured clients share one fingerprint (the same peer
    /// added twice) the match is by arbitrary IP order, but that only affects
    /// which logical row is credited, not which machine receives the files.
    fn send_files_to(&mut self, handle: ClientHandle, paths: Vec<PathBuf>) {
        match self.peer_fingerprint_for(handle) {
            Some(fp) => self.share.send_files_to(fp, paths),
            None => {
                log::warn!("send-files: client {handle} not connected on the data plane");
                self.notify_frontend(FrontendEvent::FilesSendFailed(
                    "target client is not connected on the data plane".into(),
                ));
            }
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        let return_bind = self.config.return_bind();
        self.capture.set_return_bind(return_bind);
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.share
            .set_clipboard_sync_mode(clipboard_sync_mode(self.config.clipboard_auto_sync()));
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    fn handle_share_event(&mut self, event: ShareEvent) {
        match event {
            ShareEvent::PeerConnected { fingerprint, addr } => {
                log::info!("data-plane connected: {fingerprint} ({addr})");
                self.share_peers.insert(fingerprint, addr.ip());
                // reflect real reachability in the status indicator
                if let Some(handle) = self
                    .client_manager
                    .set_data_connected_by_ip(addr.ip(), true)
                {
                    self.broadcast_client(handle);
                }
            }
            ShareEvent::PeerDisconnected(fp) => {
                log::info!("data-plane disconnected: {fp}");
                if let Some(ip) = self.share_peers.remove(&fp) {
                    // status green -> not-connected the moment the socket closes
                    // or the heartbeat times out
                    if let Some(handle) = self.client_manager.set_data_connected_by_ip(ip, false) {
                        self.broadcast_client(handle);
                    }
                }
            }
            ShareEvent::ClipboardTextReceived => log::debug!("clipboard text synced from peer"),
            ShareEvent::ClipboardImageReceived => log::debug!("clipboard image synced from peer"),
            ShareEvent::FilesReceived(paths) => {
                log::info!("received {} file(s) from peer", paths.len());
                self.notify_frontend(FrontendEvent::IncomingFiles(paths));
            }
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
            ShareEvent::FilesSent { count } => {
                log::info!("sent {count} file(s) to peer(s)");
                self.notify_frontend(FrontendEvent::FilesSent { count });
            }
            ShareEvent::FilesSendFailed(reason) => {
                log::warn!("send-files failed: {reason}");
                self.notify_frontend(FrontendEvent::FilesSendFailed(reason));
            }
            ShareEvent::LockRequested => {
                // debounce: a buggy/compromised peer spamming LockAll would
                // otherwise spawn a blocking thread + child process per message
                if self
                    .last_peer_lock
                    .is_some_and(|t| t.elapsed() < PEER_LOCK_COOLDOWN)
                {
                    log::debug!("lock-all: ignoring peer lock within cooldown");
                    return;
                }
                self.last_peer_lock = Some(Instant::now());
                log::info!("lock-all: peer requested lock; locking this machine");
                // fork+exec off the single-threaded event loop so it never
                // stalls input/clipboard handling
                tokio::task::spawn_blocking(crate::lock::lock_session);
            }
            ShareEvent::ShelfChanged(items) => {
                self.shelf = items
                    .into_iter()
                    .map(|i| ShelfItem {
                        id: i.id,
                        kind: i.kind,
                        preview: i.preview,
                        pinned: i.pinned,
                    })
                    .collect();
                self.notify_frontend(FrontendEvent::ShelfUpdated(self.shelf.clone()));
            }
            ShareEvent::ReciprocalPositionReceived { fingerprint, pos } => {
                self.apply_reciprocal_position(&fingerprint, from_edge_pos(pos));
            }
            ShareEvent::FileOffers(offers) => {
                let offers = offers
                    .into_iter()
                    .map(|o| FileOffer {
                        fingerprint: o.fingerprint,
                        batch: o.batch,
                        files: o.files,
                        total_bytes: o.total_bytes,
                    })
                    .collect();
                self.notify_frontend(FrontendEvent::FileOffers(offers));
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

    /// Apply a position a peer asked us to place it at. Resolves the peer
    /// (by data-plane ip) to its client and updates that client's position
    /// locally — reactivating capture if needed and persisting the config — but
    /// deliberately does NOT re-broadcast, so two machines converge in one hop
    /// instead of ping-ponging forever.
    fn apply_reciprocal_position(&mut self, fingerprint: &str, pos: Position) {
        let Some(&ip) = self.share_peers.get(fingerprint) else {
            log::debug!("reciprocal-position from unknown peer {fingerprint}");
            return;
        };
        let Some(handle) = self.client_manager.handle_for_ip(ip) else {
            log::debug!("reciprocal-position: no client for peer {fingerprint} ({ip})");
            return;
        };
        // Nothing to do if the peer already sits where we have it — avoids
        // pointless config writes / frontend churn on a redundant update.
        if self.client_manager.get_pos(handle) == Some(pos) {
            return;
        }
        // NOTE: `set_pos` returns whether *capture* must be rebuilt (i.e. the
        // client is active), NOT whether the position changed — so only the
        // capture rebuild is gated on it. Persist + notify unconditionally,
        // otherwise a change to an *inactive* client would be lost on restart
        // and the two machines would disagree on the edge again.
        let needs_capture_rebuild = self.client_manager.set_pos(handle, pos);
        log::info!("peer {fingerprint} set its position to {pos}");
        if needs_capture_rebuild {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
        self.save_config();
    }

    /// The data-plane addresses we currently want dialed for a client: its
    /// active address if known, otherwise all of its resolved/fixed ips, each
    /// at the configured port.
    fn share_peer_addrs(&self, handle: ClientHandle) -> HashSet<SocketAddr> {
        let port = self.client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        if let Some(addr) = self.client_manager.active_addr(handle) {
            HashSet::from([SocketAddr::new(addr.ip(), port)])
        } else if let Some(ips) = self.client_manager.get_ips(handle) {
            ips.into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect()
        } else {
            HashSet::new()
        }
    }

    /// Ensure a reliable data-plane channel exists to the given client, using
    /// its known ip(s) and configured port (same port number as the input
    /// plane, but over TCP). Best-effort: the channel is also established by
    /// whichever side dials first, so only one peer needs to succeed.
    fn ensure_share_peer(&mut self, handle: ClientHandle) {
        let target = self.share_peer_addrs(handle);
        let previous = self.share_desired.remove(&handle).unwrap_or_default();
        // stop dialing any address that dropped out of the target set (e.g. a
        // DNS re-resolution replaced the client's ips) so it isn't re-dialed
        // forever, then (re)arm the current ones.
        for addr in previous.difference(&target) {
            self.share.stop_peer(*addr);
        }
        for addr in &target {
            self.share.ensure_peer(*addr);
        }
        if !target.is_empty() {
            self.share_desired.insert(handle, target);
        }
    }

    /// Stop the data plane from (re)dialing a client that is no longer active
    /// (deactivated / removed). Any live connection is left intact until it
    /// drops on its own — this only cancels the auto-reconnect so a
    /// deactivated peer isn't re-dialed forever. Uses the tracked desired set so
    /// stale addresses from earlier resolutions are cleaned up too, not just the
    /// client's current ips.
    fn stop_share_peer(&mut self, handle: ClientHandle) {
        let mut addrs = self.share_desired.remove(&handle).unwrap_or_default();
        // union in the currently-known addresses in case the desired set was
        // never populated (defensive; normally a superset already).
        addrs.extend(self.share_peer_addrs(handle));
        for addr in addrs {
            self.share.stop_peer(addr);
        }
    }

    fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    let changed = self.port != port;
                    self.port = port;
                    // keep the data-plane listener on the same port as the input plane
                    self.share.change_port(port);
                    // and re-advertise so peers discover the new port over mDNS
                    self.discovery.change_port(port);
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                    // keep a port set in the window across restarts
                    if changed {
                        self.config.set_port(port);
                        self.save_config();
                    }
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Connected { addr, fingerprint } => {
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Enter);
                self.active_control = Some(handle);
                self.emit_control_status();
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Leave);
                self.active_control = None;
                self.emit_control_status();
            }
            ICaptureEvent::ActiveClientLost(handle, reason) => {
                let client = self
                    .client_manager
                    .get_hostname(handle)
                    .unwrap_or_else(|| format!("device {handle}"));
                log::warn!("active device {client} lost ({reason:?}); released capture");
                self.notify_frontend(FrontendEvent::ActiveDeviceLost { client, reason });
            }
        }
    }

    /// Emit the current control-location state to the frontend, honoring
    /// the `show_control_indicator` config flag. When the flag is off we still
    /// emit a "control is home" event so any indicator already showing is
    /// dismissed — e.g. the user toggled the flag off (config reload) while
    /// control was on a remote machine.
    fn emit_control_status(&mut self) {
        let active_client = self
            .active_control
            .filter(|_| self.config.show_control_indicator());
        // Name the dedicated snap-back bind when one is configured —
        // it is the shortcut we want users to reach for — otherwise fall back
        // to the emergency release bind.
        let release_bind = active_client.map(|_| {
            let return_bind = self.config.return_bind();
            if return_bind.is_empty() {
                format_release_bind(&self.config.release_bind())
            } else {
                format_release_bind(&return_bind)
            }
        });
        self.notify_frontend(FrontendEvent::ControlStatus {
            active_client,
            release_bind,
        });
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                match ips {
                    Ok(ips) => self.client_manager.set_dns_ips(handle, ips),
                    // Keep the last-known-good addresses on a resolve failure
                    // instead of wiping them. Windows intermittently returns
                    // "no such host" for `.local` names its OS otherwise
                    // resolves; clearing the ips there would drop a working
                    // connection and (for an active client) start the
                    // unreachable busy-loop. Falling back to the cached ip lets
                    // the existing/backing-off dial keep the peer reachable
                    // across a transient resolve hiccup.
                    Err(e) => log::warn!(
                        "could not resolve {hostname}: {e}; keeping last-known-good address(es)"
                    ),
                }
                // dial the data-plane peer only once the addresses are known, and
                // only for active clients — this catches the activation-time race
                // where IPs arrive after `activate_client`, without dialing on
                // unrelated resolves (hostname changes / manual resolve requests)
                // for inactive clients.
                if self.client_manager.active(handle) {
                    self.ensure_share_peer(handle);
                }
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn handle_discovery_event(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Found {
                name,
                fingerprint,
                addrs,
                port,
            } => {
                // don't re-surface a peer that's already authorized — it has
                // been added (it lives under Connections); re-listing it in
                // "Nearby Devices" would let a second Add create a duplicate
                // client when mDNS re-resolves it.
                if self
                    .authorized_keys
                    .read()
                    .expect("lock")
                    .contains_key(&fingerprint)
                {
                    log::debug!(
                        "ignoring already-authorized discovered peer {name} ({fingerprint})"
                    );
                    return;
                }
                log::info!("discovered peer {name} ({fingerprint}) at {addrs:?}:{port}");
                self.notify_frontend(FrontendEvent::DiscoveredPeer {
                    name,
                    fingerprint,
                    addrs,
                    port,
                });
            }
            DiscoveryEvent::Lost { fingerprint } => {
                log::info!("discovered peer lost: {fingerprint}");
                self.notify_frontend(FrontendEvent::DiscoveredPeerLost { fingerprint });
            }
        }
    }

    /// Authorize a discovered peer's fingerprint and create an (inactive)
    /// client pre-filled with its advertised address(es)/port, so a single
    /// click pairs without typing an IP or copying a fingerprint. The peer is
    /// left inactive — the user decides when/where to steer it, matching the
    /// normal `Create` flow.
    fn add_discovered(&mut self, name: String, fingerprint: String, addrs: Vec<IpAddr>, port: u16) {
        self.add_authorized_key(name.clone(), fingerprint);
        let config_client = ConfigClient {
            ips: addrs.into_iter().collect(),
            hostname: Some(name),
            port,
            pos: Position::default(),
            active: false,
            enter_hook: None,
            leave_hook: None,
        };
        let handle = self.client_manager.add_with_config(config_client);
        log::info!("added discovered client {handle}");
        if let Some((c, s)) = self.client_manager.get_state(handle) {
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    /// Re-resolve every active client that currently has no known address.
    /// Skips clients already resolving and those with an address (fixed or
    /// last-known-good), so a name that was unresolvable at activation gets a
    /// fresh attempt on each interval rather than being stuck until the user
    /// manually re-resolves or restarts.
    fn retry_unresolved_clients(&self) {
        for handle in self.client_manager.active_clients() {
            let has_addr = self
                .client_manager
                .get_ips(handle)
                .is_some_and(|ips| !ips.is_empty());
            if has_addr || self.client_manager.resolving(handle) {
                continue;
            }
            log::debug!("retrying dns resolution for unresolved active client {handle}");
            self.resolve(handle);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::SwitchingEnabled(self.switching_enabled));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
        self.notify_frontend(FrontendEvent::ShelfUpdated(self.shelf.clone()));
        // reflect the current control-location so a (re)connecting frontend
        // shows the indicator if control is remote, and a config reload that
        // flipped `show_control_indicator` off dismisses a stale one
        self.emit_control_status();
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        self.authorized_keys.write().expect("lock").remove(&fp);
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_switching_enabled(&mut self, enabled: bool) {
        if self.switching_enabled == enabled {
            return;
        }
        self.switching_enabled = enabled;
        log::info!(
            "edge switching {}",
            if enabled { "resumed" } else { "suspended" }
        );
        self.capture.set_switching_enabled(enabled);
        self.notify_frontend(FrontendEvent::SwitchingEnabled(enabled));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.stop_share_peer(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");

            /* establish the reliable data-plane channel (clipboard / files) */
            self.ensure_share_peer(handle);
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        // stop re-dialing the data plane before dropping the client's state
        // (its addresses are needed to address the stop).
        self.stop_share_peer(handle);
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    /// Returns whether the position actually changed, so the caller can skip a
    /// redundant `save_config` on a no-op update.
    fn update_pos(&mut self, handle: ClientHandle, pos: Position) -> bool {
        // No actual change → skip the capture rebuild, the frontend broadcast, and
        // the reciprocal wire message. (`set_pos` returns whether capture must be
        // rebuilt, not whether the position changed, so gate on `get_pos` instead.)
        if self.client_manager.get_pos(handle) == Some(pos) {
            return false;
        }
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
        // Keep both machines' edge geometry in agreement: tell the peer to
        // place *us* on the opposite edge. This is the local, user-initiated path
        // (`FrontendRequest::UpdatePosition`); the inbound apply path deliberately
        // does not call this, so there is no echo loop.
        self.send_reciprocal_position(handle, pos);
        true
    }

    /// Tell the data-plane peer backing `handle` where it should place us, so a
    /// local position change reciprocally updates the peer's own configuration
    ///. No-op if the client is not connected on the data plane.
    fn send_reciprocal_position(&self, handle: ClientHandle, pos: Position) {
        if let Some(fp) = self.fingerprint_for_client(handle) {
            self.share
                .send_reciprocal_position(fp, to_edge_pos(pos).opposite());
        }
    }

    /// Resolve a client handle to the fingerprint of the data-plane peer at one
    /// of its addresses, if currently connected. Mirrors the resolution used by
    /// directed file sends.
    fn fingerprint_for_client(&self, handle: ClientHandle) -> Option<String> {
        let mut ips: HashSet<IpAddr> = HashSet::new();
        if let Some(addr) = self.client_manager.active_addr(handle) {
            ips.insert(addr.ip());
        }
        if let Some(client_ips) = self.client_manager.get_ips(handle) {
            ips.extend(client_ips);
        }
        self.share_peers
            .iter()
            .find(|(_, ip)| ips.contains(ip))
            .map(|(fp, _)| fp.clone())
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        tokio::task::spawn_local(async move {
            log::info!("spawning {kind} hook for client {handle}");
            let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{kind} hook for client {handle} ({cmd}) exited successfully");
                    } else {
                        log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}");
                    }
                }
                Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

/// Convert an IPC [`Position`] to the data-plane [`EdgePosition`] used to sync
/// a shared edge with a peer.
fn to_edge_pos(pos: Position) -> EdgePosition {
    match pos {
        Position::Left => EdgePosition::Left,
        Position::Right => EdgePosition::Right,
        Position::Top => EdgePosition::Top,
        Position::Bottom => EdgePosition::Bottom,
    }
}

/// Convert a data-plane [`EdgePosition`] received from a peer back to the IPC
/// [`Position`] used everywhere else in the service.
fn from_edge_pos(pos: EdgePosition) -> Position {
    match pos {
        EdgePosition::Left => Position::Left,
        EdgePosition::Right => Position::Right,
        EdgePosition::Top => Position::Top,
        EdgePosition::Bottom => Position::Bottom,
    }
}

/// Render a release-bind chord as a human-readable string (e.g.
/// `LeftCtrl+LeftShift+LeftMeta+LeftAlt`) for the control-location indicator.
/// Uses the scancode `Debug` name with the `Key` prefix trimmed; falls back to
/// a generic phrase when no bind is configured.
fn format_release_bind(keys: &[input_event::scancode::Linux]) -> String {
    if keys.is_empty() {
        return "the release shortcut".to_string();
    }
    keys.iter()
        .map(|k| format!("{k:?}").trim_start_matches("Key").to_string())
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::{format_release_bind, from_edge_pos, to_edge_pos};
    use input_event::scancode::Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift};
    use lan_mouse_ipc::Position;

    #[test]
    fn release_bind_is_rendered_human_readable() {
        assert_eq!(
            format_release_bind(&[KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt]),
            "LeftCtrl+LeftShift+LeftMeta+LeftAlt"
        );
        // empty bind falls back to a generic phrase rather than an empty string
        assert_eq!(format_release_bind(&[]), "the release shortcut");
    }

    #[test]
    fn edge_position_conversion_roundtrips() {
        for pos in [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ] {
            assert_eq!(from_edge_pos(to_edge_pos(pos)), pos);
        }
    }

    #[test]
    fn reciprocal_position_is_the_opposite_edge() {
        // what we ask the peer to place us at is the mirror of where we put it,
        // so both machines agree on the shared boundary
        assert_eq!(
            from_edge_pos(to_edge_pos(Position::Left).opposite()),
            Position::Right
        );
        assert_eq!(
            from_edge_pos(to_edge_pos(Position::Right).opposite()),
            Position::Left
        );
        assert_eq!(
            from_edge_pos(to_edge_pos(Position::Top).opposite()),
            Position::Bottom
        );
        assert_eq!(
            from_edge_pos(to_edge_pos(Position::Bottom).opposite()),
            Position::Top
        );
    }
}
