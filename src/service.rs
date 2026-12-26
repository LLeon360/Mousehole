//! The daemon's event loop.
//!
//! [`Service`] owns every part of the daemon and its state. [`Service::run`] waits for requests
//! from the window and the command line and for events from the parts, and handles them one at a
//! time. The handlers are grouped by subject:
//! - `clients`: adding, changing and activating clients, and finding their addresses
//! - `control`: the pointer moving to a client and back
//! - `desk`: where the computers are, and the desk map that they can share
//! - `incoming`: other computers controlling this one
//! - `pairing`: discovered computers and authorized certificates
//! - `data_plane`: the connections for the clipboard and files
//! - `pointer_speed`: how fast the pointer is on each computer
//! - `shortcuts`: moving control with the keyboard, and game mode
//! - `settings`: saving and reloading the configuration file

use crate::{
    capture::Capture,
    client::ClientManager,
    config::Config,
    connect::{ClientConnections, ConnectFailure},
    crypto,
    desk::Desk,
    discovery::{ANNOUNCE_INTERVAL, Discovery},
    dns::DnsResolver,
    emulation::Emulation,
    listen::PeerListener,
};
use futures::StreamExt;
use local_channel::mpsc::{Receiver, Sender, channel};
use log;
use mousehole_ipc::{
    AsyncFrontendListener, ClientHandle, FrontendEvent, FrontendRequest, IpcError,
    IpcListenerCreationError, Position, ShelfItem, Shortcut, Status, SystemLock,
};
use mousehole_share::ShareManager;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    signal,
    sync::{Notify, mpsc::UnboundedReceiver},
};

mod clients;
mod control;
mod data_plane;
mod desk;
mod incoming;
mod keyboard;
mod pairing;
mod pointer_speed;
mod pointer_suggestion;
mod settings;
mod shortcuts;

use desk::Computer;
use incoming::Incoming;
use pointer_suggestion::PointerScales;

/// how often the names of active clients without an address are looked up again
const RESOLVE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// the key translation settings in use, to tell a change in the file from what was saved
    keyboard: mousehole_ipc::keyboard::KeyboardSettings,
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// clipboard and file transfer
    share: ShareManager,
    /// dns resolver
    resolver: DnsResolver,
    /// finds other computers on the local network
    discovery: Discovery,
    /// computers found by `discovery`, by fingerprint
    discovered: HashMap<String, pairing::DiscoveredPeer>,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// current port
    port: u16,
    /// why other computers cannot connect to `port`, if they cannot
    listen_problem: Option<String>,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// the certificate of this computer
    cert: webrtc_dtls::crypto::Certificate,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// whether the pointer may cross to other computers
    switching_enabled: bool,
    /// the shortcuts that the user presses
    shortcut_rx: UnboundedReceiver<Shortcut>,
    /// see [`FrontendRequest::PauseShortcuts`]
    shortcuts_paused: bool,
    /// The shortcut for this computer before the last change, to notice when the user edits it in
    /// the configuration file.
    previous_home_shortcut: Option<Shortcut>,
    /// The same for the choice about the system lock keys.
    previous_system_lock: SystemLock,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    /// Edges that another computer controlling this one wants to hear about, by capture handle.
    watches: HashMap<ClientHandle, (SocketAddr, Position)>,
    /// which computers are where, if all share one map
    desk: Desk,
    /// addresses of the peers with a data connection, by certificate fingerprint
    share_peers: HashMap<String, IpAddr>,
    /// The pointer speeds that the connected peers sent for themselves, by fingerprint. Also kept
    /// for a peer that is not a client, because it may become one.
    peer_speeds: HashMap<String, pointer_speed::TimedSpeed>,
    /// The shortcuts that the connected peers sent for themselves, like `peer_speeds`.
    peer_shortcuts: HashMap<String, shortcuts::TimedShortcut>,
    /// the addresses being dialed for a data connection for each active client
    share_dialed: HashMap<ClientHandle, HashSet<SocketAddr>>,
    /// when a peer last made this computer lock its screen
    last_peer_lock: Option<Instant>,
    /// the clipboard shelf, newest entry first
    shelf: Vec<ShelfItem>,
    /// the client that is being controlled
    active_control: Option<ClientHandle>,
    /// receives a client whenever its `alive` flag changes
    alive_rx: Receiver<ClientHandle>,
    /// connections to clients that could not be established
    connect_failures: Receiver<ConnectFailure>,
    /// fingerprints of computers that did not answer when the user wanted to pair with them
    unanswered_pairing: Receiver<String>,
    unanswered_pairing_tx: Sender<String>,
    /// rejected certificates the user has been told about, with the client they were found at.
    /// Crossing to such a client is attempted again at every edge hit, which must
    /// not bring the message back each time.
    reported_certificates: HashSet<(ClientHandle, String)>,
    /// for suggesting pointer speeds
    pointer_scales: PointerScales,
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }
        client_manager.assign_shortcuts(&config.shortcuts());
        client_manager.set_own_pointer_speed(config.pointer_speed());

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        #[cfg(not(all(test, target_os = "linux")))]
        let frontend_listener = AsyncFrontendListener::new().await?;
        // tests run several daemons at once, each with its own socket next to its configuration
        #[cfg(all(test, target_os = "linux"))]
        let frontend_listener =
            AsyncFrontendListener::bind_to(config.config_path().with_extension("sock")).await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // listener + connection
        let mut listener =
            PeerListener::new(config.port(), cert.clone(), authorized_keys.clone()).await;
        // The daemon runs all the same, so that the window can explain the problem and the user
        // can choose another port there.
        let listen_problem = listener.take_bind_error().map(|e| {
            log::error!("other computers cannot connect: {e}");
            e.to_string()
        });
        let (alive_tx, alive_rx) = channel();
        let (failure_tx, connect_failures) = channel();
        let (unanswered_pairing_tx, unanswered_pairing) = channel();
        let conn = ClientConnections::new(
            cert.clone(),
            client_manager.clone(),
            authorized_keys.clone(),
            failure_tx,
            alive_tx,
        );

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let (shortcut_tx, shortcut_rx) = tokio::sync::mpsc::unbounded_channel();
        let capture = Capture::new(
            capture_backend,
            conn,
            config.release_bind(),
            config.return_bind(),
            shortcut_tx,
        );
        let keyboard = config.keyboard();
        capture.set_keyboard(keyboard.clone());
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(emulation_backend, listener);

        // clipboard and files
        let share_server_config = crypto::rustls_server_config(&cert, authorized_keys.clone())?;
        let share_client_config = crypto::rustls_client_config(&cert, authorized_keys.clone())?;
        #[cfg(not(test))]
        let share = ShareManager::new(
            config.port(),
            public_key_fingerprint.clone(),
            share_server_config,
            share_client_config,
            config.accept_files() == crate::config::AcceptFiles::Prompt,
            settings::clipboard_sync_mode(config.clipboard_auto_sync()),
        )
        .await;
        // a test must not read or replace the clipboard of the person who runs it
        #[cfg(test)]
        let share = ShareManager::without_clipboard(
            config.port(),
            public_key_fingerprint.clone(),
            share_server_config,
            share_client_config,
        );

        // create dns resolver
        let resolver = DnsResolver::new()?;

        #[cfg(test)]
        let discovery = Discovery::disabled();
        // tests do not announce themselves on the network
        #[cfg(not(test))]
        let discovery = Discovery::new(
            config.port(),
            public_key_fingerprint.clone(),
            &gethostname::gethostname().to_string_lossy(),
        )
        .unwrap_or_else(|e| {
            // some containers have no multicast; clients can still be added by hand
            log::warn!("cannot discover other computers on the network: {e}");
            Discovery::disabled()
        });

        let port = config.port();
        let desk = Desk::new(
            public_key_fingerprint.clone(),
            config.shared_desk_map(),
            config.desk_map(),
        );
        let service = Self {
            keyboard,
            desk,
            watches: Default::default(),
            config,
            capture,
            emulation,
            share,
            frontend_listener,
            resolver,
            discovery,
            discovered: Default::default(),
            authorized_keys,
            public_key_fingerprint,
            cert,
            client_manager,
            frontend_event_pending: Default::default(),
            port,
            listen_problem,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            switching_enabled: true,
            shortcut_rx,
            shortcuts_paused: false,
            previous_home_shortcut: None,
            previous_system_lock: SystemLock::Off,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            share_peers: Default::default(),
            peer_speeds: Default::default(),
            peer_shortcuts: Default::default(),
            last_peer_lock: None,
            shelf: Default::default(),
            active_control: None,
            share_dialed: Default::default(),
            alive_rx,
            connect_failures,
            unanswered_pairing,
            unanswered_pairing_tx,
            reported_certificates: Default::default(),
            pointer_scales: PointerScales::new(),
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        self.activate_configured_clients();
        self.update_shortcuts();

        let mut resolve_retry = tokio::time::interval(RESOLVE_RETRY_INTERVAL);
        resolve_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut announce = tokio::time::interval(ANNOUNCE_INTERVAL);
        announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        announce.reset(); // `Discovery::new` did it the first time

        // Waited for across all iterations, because a signal that arrives while an event is handled
        // would be lost otherwise.
        let termination = termination_signal();
        tokio::pin!(termination);

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                shortcut = self.shortcut_rx.recv() => {
                    self.handle_shortcut(shortcut.expect("channel closed"))
                }
                event = self.share.event() => self.handle_share_event(event),
                handle = self.alive_rx.recv() => self.broadcast_client(handle.expect("channel closed")),
                event = self.resolver.event() => self.handle_resolver_event(event),
                event = self.discovery.event() => self.handle_discovery_event(event),
                _ = announce.tick() => self.discovery.announce_again(),
                _ = resolve_retry.tick() => {
                    self.retry_unresolved_clients();
                    self.refresh_pointer_scale();
                }
                failure = self.connect_failures.recv() => {
                    self.handle_connect_failure(failure.expect("channel closed"))
                }
                fingerprint = self.unanswered_pairing.recv() => {
                    let fingerprint = fingerprint.expect("channel closed");
                    self.notify_frontend(FrontendEvent::PairingUnanswered { fingerprint });
                }
                change = self.config.changed() => self.handle_config_change(change),
                r = &mut termination => break r?,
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
        log::debug!("closing the data connections ...");
        self.share.terminate().await;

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
            FrontendRequest::UpdatePosition(handle, relative) => {
                let slot = self.desk.own_place() + relative;
                self.place_computer(Computer::Client(handle), slot)
            }
            FrontendRequest::PlaceThisComputer(slot) => self.place_computer(Computer::This, slot),
            FrontendRequest::SetSharedDeskMap(shared) => self.set_shared_desk_map(shared),
            FrontendRequest::SetPointerSpeed(handle, percent) => {
                self.set_pointer_speed(handle, percent)
            }
            FrontendRequest::SetShortcuts(settings) => self.set_shortcuts(settings),
            FrontendRequest::SetKeyboard(settings) => self.set_keyboard(settings),
            FrontendRequest::SetClientShortcut(handle, shortcut) => {
                self.set_client_shortcut(handle, shortcut)
            }
            FrontendRequest::PauseShortcuts(paused) => self.pause_shortcuts(paused),
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => {
                // a window that was just opened has not shown the message yet
                self.reported_certificates.clear();
                // the one before may have been closed while the user was choosing a shortcut
                self.pause_shortcuts(false);
                self.sync_frontend()
            }
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook);
                self.save_config();
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook);
                self.save_config();
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::SendFiles(paths) => self.send_files(paths),
            FrontendRequest::SendFilesTo(handle, paths) => self.send_files_to(handle, paths),
            FrontendRequest::SetSwitchingEnabled(enabled) => self.set_switching_enabled(enabled),
            FrontendRequest::RespondToFileOffer {
                fingerprint,
                batch,
                accept,
            } => self.share.respond_to_file_offer(fingerprint, batch, accept),
            FrontendRequest::ListFileOffers => self.share.list_file_offers(),
            FrontendRequest::LockAll => self.lock_all(),
            FrontendRequest::CopyFilesToClipboard(paths) => {
                self.share.copy_files_to_clipboard(paths)
            }
            FrontendRequest::SendClipboardFiles => self.send_clipboard_files(),
            FrontendRequest::SendClipboardFilesTo(handle) => self.send_clipboard_files_to(handle),
            FrontendRequest::SetClipboardAutoSync(auto) => self.set_clipboard_auto_sync(auto),
            FrontendRequest::SyncClipboard => self.share.sync_clipboard_now(),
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

    /// Queue an event for all connected frontends.
    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    /// Send the whole current state to the frontends.
    fn sync_frontend(&mut self) {
        self.notify_desk();
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::SwitchingEnabled(self.switching_enabled));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::ListenProblem(self.listen_problem.clone()));
        self.notify_config_problem();
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        self.notify_frontend(FrontendEvent::PointerSpeed(self.config.pointer_speed()));
        self.notify_frontend(FrontendEvent::Shortcuts(self.config.shortcuts()));
        self.notify_frontend(FrontendEvent::Keyboard(self.config.keyboard()));
        self.notify_authorized_keys();
        self.notify_frontend(FrontendEvent::ShelfUpdated(self.shelf.clone()));
        self.notify_control_status();
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }
}

/// Wait until the daemon is asked to stop by Ctrl+C or, on Unix, by the window that started it or the
/// service manager. It then releases the keys held on other computers before it exits. On Windows the
/// window ends the daemon at once, and other computers release the keys when its connection is lost.
async fn termination_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            r = signal::ctrl_c() => r,
            _ = sigterm.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await
}
