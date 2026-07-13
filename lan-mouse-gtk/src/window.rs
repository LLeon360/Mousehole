mod imp;

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::{Object, clone};
use gtk::{
    NoSelection, gdk, gio,
    glib::{self, closure_local},
};

use lan_mouse_ipc::{
    ClientConfig, ClientHandle, ClientState, DEFAULT_PORT, FileOfferExpiredReason, FrontendRequest,
    FrontendRequestWriter, Position, ShelfItem, firewall, sas::sas_code,
};

use crate::{
    authorization_window::AuthorizationWindow, fingerprint_window::FingerprintWindow,
    key_object::KeyObject, key_row::KeyRow, layout::LayoutClient, layout_grid::LayoutGrid, pairing,
};

use super::{client_object::ClientObject, client_row::ClientRow};

/// Monotonic source of unique, per-offer window action names for the
/// "accept incoming files" prompt (see `Window::prompt_incoming_files`).
static OFFER_ACTION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Upper bound on the session-scoped received-files tray. Older entries are
/// evicted past this so a long-lived session neither grows memory without limit
/// nor accumulates an unbounded number of rows (each of which is stat'd on
/// rebuild). Files on disk are untouched by eviction.
const MAX_RECEIVED_FILES: usize = 200;

/// Notification id for the persistent "controlling …" OS banner. Reusing
/// one id means each crossing replaces the previous banner rather than stacking,
/// and lets us withdraw it by id when control returns.
const CONTROL_NOTIFICATION_ID: &str = "mousehole-control-remote";

/// Abbreviate a long certificate fingerprint for display (e.g. in prompts).
fn short_fingerprint(fp: &str) -> String {
    let trimmed: String = fp.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.chars().count() > 12 {
        let head: String = trimmed.chars().take(12).collect();
        format!("{head}…")
    } else {
        trimmed
    }
}

/// Format a byte count as a short human-readable size (binary units).
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = n as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// The transient toast shown when a held file offer's accept prompt is
/// dismissed because the offer is gone. Kept a free function (no `self`)
/// so the wording is unit-testable without a display. `peer` is already a
/// display-friendly label (a short fingerprint).
fn file_offer_expired_message(peer: &str, reason: FileOfferExpiredReason) -> String {
    match reason {
        FileOfferExpiredReason::TimedOut => format!("File offer from {peer} expired"),
        FileOfferExpiredReason::PeerDisconnected => {
            format!("File offer from {peer} was cancelled")
        }
    }
}

/// This machine's own resolvable name to hand to the peer. On macOS mDNS needs
/// the `.local` suffix, so append it when the OS hostname has none; a raw IP is
/// always the fallback. Returns `None` if the hostname can't be determined.
fn own_local_name() -> Option<String> {
    let host = hostname::get().ok()?.to_str()?.to_string();
    to_local_name(&host)
}

/// Append `.local` to a bare single-label hostname (mDNS resolution needs it on
/// macOS); leave a name that already has a dot (FQDN / explicit `.local`) and an
/// empty name alone. Pure so it can be unit-tested without a real hostname.
fn to_local_name(host: &str) -> Option<String> {
    if host.is_empty() {
        None
    } else if host.contains('.') {
        Some(host.to_string())
    } else {
        Some(format!("{host}.local"))
    }
}

/// The current executable path as a string — what the firewall rules are
/// scoped to. Falls back to the bare program name if it can't be resolved.
fn current_exe_string() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "mousehole".to_string())
}

/// Run the read-only inbound-firewall detection probes asynchronously and
/// classify their output into a [`firewall::FirewallStatus`]. Parsing lives in
/// the (unit-tested) `firewall` module; this only spawns the processes and
/// wires their stdout through. A probe that can't be spawned yields
/// [`firewall::FirewallStatus::Unknown`] so the UI stays quiet rather than
/// showing a possibly-wrong warning.
async fn run_inbound_detection(probes: firewall::InboundProbes) -> firewall::FirewallStatus {
    let (Some(allow_out), Some(block_out)) = (
        probe_stdout(&probes.allow_rule).await,
        probe_stdout(&probes.block_rule).await,
    ) else {
        return firewall::FirewallStatus::Unknown;
    };
    firewall::classify_inbound_status(
        firewall::parse_windows_allow_rule(&allow_out),
        firewall::parse_windows_block_rule(&block_out),
    )
}

/// Spawn a read-only probe argv and capture its stdout without blocking the UI
/// thread. The exit status is ignored (netsh's `show` exits non-zero on "No
/// rules match", a valid *absent* answer, not a failure); `None` only when the
/// process can't be spawned at all.
async fn probe_stdout(argv: &[String]) -> Option<String> {
    let args: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsStr::new).collect();
    let subprocess = gio::Subprocess::newv(
        &args,
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE,
    )
    .ok()?;
    match subprocess.communicate_utf8_future(None).await {
        Ok((stdout, _stderr)) => Some(stdout.map(|s| s.to_string()).unwrap_or_default()),
        Err(_) => None,
    }
}

/// Plain-language description of what the connectivity setup does, tailored to
/// the host OS. Kept in sync (in spirit) with the commands shown below it.
fn connectivity_explanation(os: Option<firewall::TargetOs>, port: u16) -> String {
    match os {
        Some(firewall::TargetOs::Windows) => format!(
            "Windows blocks incoming connections by default, so other machines \
             can't reach Mousehole until you allow it. The steps below remove any \
             stale “block” rule that a dismissed firewall prompt may have left \
             behind (it silently overrides everything else), then allow Mousehole \
             through on port {port} (TCP + UDP) for your private/home network \
             only — not public networks."
        ),
        Some(firewall::TargetOs::MacOs) => format!(
            "macOS may block incoming connections to Mousehole via the \
             application firewall. The steps below register and unblock it, and \
             check that a peer's “.local” name resolves. Mousehole uses port \
             {port} (TCP + UDP)."
        ),
        Some(firewall::TargetOs::Linux) => format!(
            "If a firewall is active, other machines can't reach Mousehole until \
             port {port} (TCP + UDP) is allowed. The commands below open it with \
             firewalld or ufw."
        ),
        None => format!(
            "Make sure incoming connections to port {port} (TCP + UDP) are \
             allowed through this machine's firewall."
        ),
    }
}

/// Render the firewall [`firewall::Suggestion`]s as a copy-pasteable block: each
/// command preceded by a `#` comment describing it, mirroring `cli doctor`.
fn render_commands(suggestions: &[firewall::Suggestion]) -> String {
    let mut out = String::new();
    for s in suggestions {
        let admin = if s.needs_admin { " [needs admin]" } else { "" };
        out.push_str(&format!("# {}{admin}\n{}\n\n", s.description, s.shell()));
    }
    out.trim_end().to_string()
}

#[cfg(target_os = "macos")]
fn set_button_content_label(button: &gtk::Button, label: &str) {
    // The Reenable/Grant/Relaunch button wraps its icon+label in an
    // AdwButtonContent (see window.ui). Walk into it and swap the label
    // rather than GtkButton::set_label, which would replace the content
    // widget and drop the icon.
    if let Some(content) = button.child().and_downcast::<adw::ButtonContent>() {
        content.set_label(label);
    }
}

glib::wrapper! {
    pub struct Window(ObjectSubclass<imp::Window>)
        @extends adw::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl Window {
    pub(super) fn new(app: &adw::Application, conn: FrontendRequestWriter) -> Self {
        let window: Self = Object::builder().property("application", app).build();
        window
            .imp()
            .frontend_request_writer
            .borrow_mut()
            .replace(conn);
        window.setup_switching_action();
        window.setup_lock_all_action();
        window
    }

    /// Install the stateful `suspend-switching` action backing the menu toggle.
    /// Action state `true` means switching is *suspended*.
    ///
    /// We handle `change-state` (not `activate`) and deliberately do **not**
    /// apply the requested state locally: the daemon's echo (via
    /// [`set_switching_enabled`](Self::set_switching_enabled)) is the sole
    /// authority for the toggle's visible state. This keeps the menu in lockstep
    /// with the daemon — a request the daemon no-ops (state already matches)
    /// simply leaves the toggle where it was, so the two can never diverge — and
    /// avoids depending on GIO's activate-time auto-toggle semantics.
    fn setup_switching_action(&self) {
        let action =
            gio::SimpleAction::new_stateful("suspend-switching", None, &false.to_variant());
        action.connect_change_state(clone!(
            #[weak(rename_to = window)]
            self,
            move |_action, requested| {
                // `requested` is the proposed *suspended* flag (GIO toggles the
                // boolean state for us). Switching should be enabled exactly when
                // suspend is being turned off, hence `!suspended`. We do not call
                // `set_state` here; the daemon echo drives the actual state.
                let suspended = requested.and_then(|s| s.get::<bool>()).unwrap_or(false);
                window.request(FrontendRequest::SetSwitchingEnabled(!suspended));
            }
        ));
        self.add_action(&action);
    }

    /// Reflect the daemon's edge-switching state in the menu toggle, toasting
    /// only on an actual change so the initial `Sync` (which always reports the
    /// default "enabled") doesn't pop a spurious notification on startup.
    pub(super) fn set_switching_enabled(&self, enabled: bool) {
        let Some(action) = self.lookup_action("suspend-switching") else {
            return;
        };
        let Ok(action) = action.downcast::<gio::SimpleAction>() else {
            return;
        };
        let suspended = !enabled;
        let was_suspended = action
            .state()
            .and_then(|s| s.get::<bool>())
            .unwrap_or(false);
        if suspended == was_suspended {
            return;
        }
        action.set_state(&suspended.to_variant());
        self.show_toast(if enabled {
            "edge switching resumed"
        } else {
            "edge switching suspended"
        });
    }

    /// Install the `lock-all` action backing the menu item: locks every
    /// connected machine (and this one) at once.
    fn setup_lock_all_action(&self) {
        let action = gio::SimpleAction::new("lock-all", None);
        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| {
                window.request(FrontendRequest::LockAll);
            }
        ));
        self.add_action(&action);
    }

    fn clients(&self) -> gio::ListStore {
        self.imp()
            .clients
            .borrow()
            .clone()
            .expect("Could not get clients")
    }

    fn authorized(&self) -> gio::ListStore {
        self.imp()
            .authorized
            .borrow()
            .clone()
            .expect("Could not get authorized")
    }

    fn client_by_idx(&self, idx: u32) -> Option<ClientObject> {
        self.clients().item(idx).map(|o| o.downcast().unwrap())
    }

    fn authorized_by_idx(&self, idx: u32) -> Option<KeyObject> {
        self.authorized().item(idx).map(|o| o.downcast().unwrap())
    }

    fn row_by_idx(&self, idx: i32) -> Option<ClientRow> {
        self.imp()
            .client_list
            .get()
            .row_at_index(idx)
            .map(|o| o.downcast().expect("expected ClientRow"))
    }

    fn setup_authorized(&self) {
        let store = gio::ListStore::new::<KeyObject>();
        self.imp().authorized.replace(Some(store));
        let selection_model = NoSelection::new(Some(self.authorized()));
        self.imp().authorized_list.bind_model(
            Some(&selection_model),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let key_obj = obj.downcast_ref().expect("object of type `KeyObject`");
                    let row = window.create_key_row(key_obj);
                    row.connect_closure(
                        "request-delete",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: KeyRow| {
                                if let Some(key_obj) = window.authorized_by_idx(row.index() as u32)
                                {
                                    window.request_fingerprint_remove(key_obj.get_fingerprint());
                                }
                            }
                        ),
                    );
                    row.upcast()
                }
            ),
        )
    }

    fn setup_clients(&self) {
        let model = gio::ListStore::new::<ClientObject>();
        self.imp().clients.replace(Some(model));

        self.setup_layout_grid();

        let selection_model = NoSelection::new(Some(self.clients()));
        self.imp().client_list.bind_model(
            Some(&selection_model),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let client_object = obj
                        .downcast_ref()
                        .expect("Expected object of type `ClientObject`.");
                    let row = window.create_client_row(client_object);
                    row.connect_closure(
                        "request-hostname-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, hostname: String| {
                                log::debug!("request-hostname-change");
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let hostname = Some(hostname).filter(|s| !s.is_empty());
                                    /* changed in response to FrontendEvent
                                     * -> do not request additional update */
                                    window.request(FrontendRequest::UpdateHostname(
                                        client.handle(),
                                        hostname,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-port-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, port: u32| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::UpdatePort(
                                        client.handle(),
                                        port as u16,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-activate",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, active: bool| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    log::debug!(
                                        "request: {} client",
                                        if active { "activating" } else { "deactivating" }
                                    );
                                    window.request(FrontendRequest::Activate(
                                        client.handle(),
                                        active,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-delete",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::Delete(client.handle()));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-dns",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::ResolveDns(
                                        client.get_data().handle,
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-send-files",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.open_send_files_dialog(client.handle());
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-send-clipboard-files",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    window.request(FrontendRequest::SendClipboardFilesTo(
                                        client.handle(),
                                    ));
                                }
                            }
                        ),
                    );
                    row.connect_closure(
                        "request-send-files-paths",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, paths: Vec<String>| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let paths: Vec<PathBuf> =
                                        paths.into_iter().map(PathBuf::from).collect();
                                    if !paths.is_empty() {
                                        window.request(FrontendRequest::SendFilesTo(
                                            client.handle(),
                                            paths,
                                        ));
                                    }
                                }
                            }
                        ),
                    );
                    row.upcast()
                }
            ),
        );
    }

    /// Build the visual arrangement grid and route its placement signal
    /// to the same `UpdatePosition` request the old dropdown fired, so the
    /// daemon-side crossing and reciprocal-position logic is unchanged.
    fn setup_layout_grid(&self) {
        let grid = LayoutGrid::new();
        grid.connect_closure(
            "place-client",
            false,
            closure_local!(
                #[strong(rename_to = window)]
                self,
                move |_grid: LayoutGrid, handle: ClientHandle, pos_idx: u32| {
                    window.request(FrontendRequest::UpdatePosition(
                        handle,
                        crate::layout::position_from_index(pos_idx),
                    ));
                }
            ),
        );
        self.imp().layout_group.add(&grid);
        self.imp().layout_grid.replace(Some(grid));
    }

    /// Rebuild the arrangement grid from the authoritative client list. Cheap
    /// and idempotent, so it is safe to call on every add/remove/position
    /// change (including reciprocal updates arriving from a peer).
    fn refresh_layout(&self) {
        let Some(grid) = self.imp().layout_grid.borrow().clone() else {
            return;
        };
        let clients: Vec<LayoutClient> = self
            .clients()
            .iter::<ClientObject>()
            .filter_map(Result::ok)
            .map(|client| {
                let data = client.get_data();
                let label = data
                    .hostname
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| format!("client {}", data.handle));
                let pos = Position::from_str(&data.position).unwrap_or_default();
                LayoutClient {
                    handle: data.handle,
                    label,
                    pos,
                }
            })
            .collect();
        grid.set_clients(&clients);
    }

    fn setup_icon(&self) {
        self.set_icon_name(Some("dev.leonliu.Mousehole"));
    }

    /// Wire the navigation sidebar: selecting a row switches the content
    /// [`adw::ViewStack`] to the page whose name matches the row's widget name
    /// (`connections` / `clipboard` / `settings`). Selects the first row so the
    /// window opens on the Connections pane.
    fn setup_sidebar(&self) {
        let imp = self.imp();
        let stack = imp.main_stack.get();
        imp.sidebar_list.connect_row_selected(clone!(
            #[weak]
            stack,
            move |_list, row| {
                if let Some(row) = row {
                    let name = row.widget_name();
                    if !name.is_empty() {
                        stack.set_visible_child_name(&name);
                    }
                }
            }
        ));
        if let Some(first) = imp.sidebar_list.row_at_index(0) {
            imp.sidebar_list.select_row(Some(&first));
        }
    }

    /// workaround for a bug in libadwaita that shows an ugly line beneath
    /// the last element if a placeholder is set.
    /// https://gitlab.gnome.org/GNOME/gtk/-/merge_requests/6308
    fn update_placeholder_visibility(&self) {
        let visible = self.clients().n_items() == 0;
        let placeholder = self.imp().client_placeholder.get();
        self.imp().client_list.set_placeholder(match visible {
            true => Some(&placeholder),
            false => None,
        });
    }

    fn update_auth_placeholder_visibility(&self) {
        let visible = self.authorized().n_items() == 0;
        let placeholder = self.imp().authorized_placeholder.get();
        self.imp().authorized_list.set_placeholder(match visible {
            true => Some(&placeholder),
            false => None,
        });
    }

    fn create_client_row(&self, client_object: &ClientObject) -> ClientRow {
        let row = ClientRow::new(client_object);
        row.bind(client_object);
        row
    }

    fn create_key_row(&self, key_object: &KeyObject) -> KeyRow {
        let row = KeyRow::new();
        row.bind(key_object);
        row
    }

    pub(super) fn new_client(
        &self,
        handle: ClientHandle,
        client: ClientConfig,
        state: ClientState,
    ) {
        let client = ClientObject::new(handle, client, state.clone());
        self.clients().append(&client);
        self.update_placeholder_visibility();
        self.update_connection_state(handle, state.data_connected);
        self.update_controllable_state(handle, state.alive);
        self.refresh_layout();
    }

    pub(super) fn update_client_list(
        &self,
        clients: Vec<(ClientHandle, ClientConfig, ClientState)>,
    ) {
        for (handle, client, state) in clients {
            if self.client_idx(handle).is_some() {
                self.update_client_config(handle, client);
                self.update_client_state(handle, state);
            } else {
                self.new_client(handle, client, state);
            }
        }
    }

    pub(super) fn update_port(&self, port: u16, msg: Option<String>) {
        if let Some(msg) = msg {
            self.show_toast(msg.as_str());
        }
        self.imp().set_port(port);
    }

    fn client_idx(&self, handle: ClientHandle) -> Option<usize> {
        self.clients()
            .iter::<ClientObject>()
            .position(|c| c.ok().map(|c| c.handle() == handle).unwrap_or_default())
    }

    pub(super) fn delete_client(&self, handle: ClientHandle) {
        let Some(idx) = self.client_idx(handle) else {
            log::warn!("could not find client with handle {handle}");
            return;
        };

        self.clients().remove(idx as u32);
        #[cfg(target_os = "macos")]
        self.imp().connected.borrow_mut().remove(&handle);
        if self.clients().n_items() == 0 {
            self.update_placeholder_visibility();
        }
        self.refresh_layout();
    }

    pub(super) fn update_client_config(&self, handle: ClientHandle, client: ClientConfig) {
        let Some(row) = self.row_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        row.set_hostname(client.hostname);
        row.set_port(client.port);
        row.set_position(client.pos);
        self.refresh_layout();
    }

    pub(super) fn update_client_state(&self, handle: ClientHandle, state: ClientState) {
        let Some(row) = self.row_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        let Some(client_object) = self.client_object_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };

        /* activation state */
        row.set_active(state.active);

        /* dns state */
        client_object.set_resolving(state.resolving);

        /* connection status dot reflects live data-plane reachability */
        self.update_connection_state(handle, state.data_connected);
        /* controllable indicator reflects pong emulation availability */
        self.update_controllable_state(handle, state.alive);
        let ips = state
            .ips
            .into_iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>();
        client_object.set_ips(ips);

        /* peer build version (drives the version-match indicator) */
        client_object.set_property(
            "peer-commit",
            crate::client_object::peer_commit_to_string(state.peer_commit),
        );
        row.refresh_version_status();
    }

    fn client_object_for_handle(&self, handle: ClientHandle) -> Option<ClientObject> {
        self.client_idx(handle)
            .and_then(|i| self.client_by_idx(i as u32))
    }

    fn row_for_handle(&self, handle: ClientHandle) -> Option<ClientRow> {
        self.client_idx(handle)
            .and_then(|i| self.row_by_idx(i as i32))
    }

    fn update_connection_state(&self, handle: ClientHandle, connected: bool) {
        if let Some(client_row) = self.row_for_handle(handle) {
            client_row.set_connection_state(connected);
        }
        // Mirror reachability into the set the macOS tray drop zone reads
        // to choose send targets.
        #[cfg(target_os = "macos")]
        {
            let mut set = self.imp().connected.borrow_mut();
            if connected {
                set.insert(handle);
            } else {
                set.remove(&handle);
            }
        }
    }

    /// Send `paths` from the macOS menu-bar drop zone to every currently
    /// connected peer, reusing the same directed `SendFilesTo` path as the
    /// client-row drop target. Multi-peer behaviour is deliberately
    /// **send-to-all**: the tray has no row context to disambiguate, so a drop
    /// fans out to each connected machine (a single connected peer is just the
    /// degenerate case). With no peer connected we surface a clear failure via
    /// the existing toast path rather than silently dropping the files.
    #[cfg(target_os = "macos")]
    pub(crate) fn send_files_from_tray(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let targets = tray_send_targets(&self.imp().connected.borrow());
        if targets.is_empty() {
            // Mirrors the `FrontendEvent::FilesSendFailed` toast wording.
            self.show_toast("send failed: no connected machine");
            return;
        }
        for handle in targets {
            self.request(FrontendRequest::SendFilesTo(handle, paths.clone()));
        }
    }

    fn update_controllable_state(&self, handle: ClientHandle, controllable: bool) {
        if let Some(client_row) = self.row_for_handle(handle) {
            client_row.set_controllable_state(controllable);
        }
    }

    pub(super) fn add_discovered_peer(
        &self,
        name: String,
        fingerprint: String,
        addrs: Vec<std::net::IpAddr>,
        port: u16,
    ) {
        // mDNS re-resolves periodically and a peer's address can change between
        // resolves; drop any stale row for this fingerprint and rebuild with the
        // fresh address so the row (and the IPs its Add button commits) stay
        // current.
        self.remove_discovered_peer(&fingerprint);
        let imp = self.imp();

        let short_fp: String = fingerprint.split(':').take(4).collect::<Vec<_>>().join(":");
        let subtitle = match addrs.first() {
            Some(ip) => format!("{ip} · {short_fp}…"),
            None => format!("{short_fp}…"),
        };

        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&name).as_str())
            .subtitle(subtitle)
            .build();

        let button = gtk::Button::builder().valign(gtk::Align::Center).build();
        button.set_child(Some(
            &adw::ButtonContent::builder()
                .icon_name("channel-secure-symbolic")
                .label("Pair")
                .build(),
        ));
        button.add_css_class("flat");
        button.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            fingerprint,
            #[strong]
            name,
            #[strong]
            addrs,
            move |_| {
                window.start_pairing(name.clone(), fingerprint.clone(), addrs.clone(), port);
            }
        ));
        row.add_suffix(&button);
        row.set_activatable_widget(Some(&button));

        imp.discovered_names
            .borrow_mut()
            .insert(fingerprint.clone(), name);
        imp.discovered_list.append(&row);
        imp.discovered_rows.borrow_mut().insert(fingerprint, row);
    }

    pub(super) fn remove_discovered_peer(&self, fingerprint: &str) {
        let imp = self.imp();
        if let Some(row) = imp.discovered_rows.borrow_mut().remove(fingerprint) {
            imp.discovered_list.remove(&row);
        }
        // keep the name cache in lockstep with the visible rows
        imp.discovered_names.borrow_mut().remove(fingerprint);
    }

    fn request_port_change(&self) {
        let port = self
            .imp()
            .port_entry
            .get()
            .text()
            .as_str()
            .parse::<u16>()
            .unwrap_or(DEFAULT_PORT);
        self.request(FrontendRequest::ChangePort(port));
    }

    fn request_capture(&self) {
        self.request(FrontendRequest::EnableCapture);
    }

    fn request_emulation(&self) {
        self.request(FrontendRequest::EnableEmulation);
    }

    fn request_client_create(&self) {
        self.request(FrontendRequest::Create);
    }

    fn request_shelf_push(&self) {
        self.request(FrontendRequest::ShelfPush);
    }

    fn request_shelf_clear(&self) {
        self.request(FrontendRequest::ShelfClear);
    }

    /// Rebuild the clipboard-shelf list from the latest snapshot (newest first).
    /// Each row shows the preview + kind and offers apply / pin / remove; an
    /// empty shelf shows a single hint row.
    pub(super) fn update_shelf(&self, items: Vec<ShelfItem>) {
        let list = self.imp().shelf_list.get();
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        if items.is_empty() {
            let row = adw::ActionRow::builder()
                .title("Shelf is empty")
                .subtitle("push the current clipboard with the Push button")
                .build();
            list.append(&row);
            return;
        }
        for item in items {
            let row = adw::ActionRow::builder()
                // the preview is plain text; escape it so it isn't parsed as
                // Pango markup by the row title.
                .title(glib::markup_escape_text(&item.preview))
                .subtitle(&item.kind)
                .build();

            let pin = gtk::Button::builder()
                .icon_name(if item.pinned {
                    "starred-symbolic"
                } else {
                    "non-starred-symbolic"
                })
                .tooltip_text(if item.pinned { "Unpin" } else { "Pin" })
                .valign(gtk::Align::Center)
                .build();
            pin.add_css_class("flat");
            let pinned = item.pinned;
            let id = item.id;
            pin.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.request(FrontendRequest::ShelfPin(id, !pinned))
            ));

            let apply = gtk::Button::builder()
                .icon_name("edit-paste-symbolic")
                .tooltip_text("Copy to clipboard")
                .valign(gtk::Align::Center)
                .build();
            apply.add_css_class("flat");
            apply.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.request(FrontendRequest::ShelfApply(id))
            ));

            let remove = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text("Remove from shelf")
                .valign(gtk::Align::Center)
                .build();
            remove.add_css_class("flat");
            remove.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.request(FrontendRequest::ShelfRemove(id))
            ));

            row.add_suffix(&pin);
            row.add_suffix(&apply);
            row.add_suffix(&remove);
            list.append(&row);
        }
    }

    /// Render the initial (empty) received-files tray so the placeholder hint
    /// shows before the first batch arrives.
    fn setup_received_files(&self) {
        self.rebuild_received_list();
    }

    /// Append a freshly-received batch to the session-scoped received-files
    /// tray and rebuild the list (newest first). The paths already arrive via
    /// `FrontendEvent::IncomingFiles`; this surfaces them instead of discarding
    /// them after the toast. The list is capped at [`MAX_RECEIVED_FILES`],
    /// evicting the oldest entries, so a long-lived session with many transfers
    /// keeps neither unbounded memory nor an unbounded number of rows to stat.
    pub(super) fn add_received_files(&self, paths: Vec<PathBuf>) {
        {
            let mut files = self.imp().received_files.borrow_mut();
            files.extend(paths);
            let overflow = files.len().saturating_sub(MAX_RECEIVED_FILES);
            if overflow > 0 {
                files.drain(0..overflow);
            }
        }
        self.rebuild_received_list();
    }

    /// Drop every entry from the session tray (a UI-only action; the files stay
    /// on disk in `~/Downloads/Mousehole/`).
    fn clear_received_files(&self) {
        self.imp().received_files.borrow_mut().clear();
        self.rebuild_received_list();
    }

    /// Rebuild the received-files list (newest first) from the session state.
    /// Each row shows the sanitized file name + size and offers Copy / Reveal /
    /// Open. An empty tray shows a single hint row.
    fn rebuild_received_list(&self) {
        let list = self.imp().received_list.get();
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }

        let files = self.imp().received_files.borrow();
        if files.is_empty() {
            let row = adw::ActionRow::builder()
                .title("No files received yet")
                .subtitle("files sent to this machine appear here")
                .build();
            list.append(&row);
            return;
        }

        // newest first
        for path in files.iter().rev() {
            // Sanitize the (peer-controlled) name to a bare basename and escape
            // it so it can never be parsed as Pango markup in the row title.
            let name = crate::file_actions::safe_display_name(path);
            let subtitle = match std::fs::metadata(path) {
                Ok(meta) => human_bytes(meta.len()),
                // the file may have been moved/deleted after receipt
                Err(_) => "unavailable".to_string(),
            };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&name))
                .subtitle(&subtitle)
                .build();

            let path = path.clone();

            let copy = gtk::Button::builder()
                .icon_name("edit-copy-symbolic")
                .tooltip_text("Copy file (paste into your file manager)")
                .valign(gtk::Align::Center)
                .build();
            copy.add_css_class("flat");
            copy.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                path,
                move |_| {
                    window.request(FrontendRequest::CopyFilesToClipboard(vec![path.clone()]));
                    // the daemon performs the clipboard write asynchronously and
                    // reports no result, so this is an instruction, not a success
                    // claim (mirrors the unconfirmed on-completion auto-copy).
                    window.show_toast("paste into your file manager to place the file");
                }
            ));

            let reveal = gtk::Button::builder()
                .icon_name("folder-symbolic")
                .tooltip_text("Reveal in file manager")
                .valign(gtk::Align::Center)
                .build();
            reveal.add_css_class("flat");
            reveal.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                path,
                move |_| {
                    if let Err(e) = crate::file_actions::reveal(&path) {
                        window.show_toast(&format!("could not reveal file: {e}"));
                    }
                }
            ));

            let open = gtk::Button::builder()
                .icon_name("document-open-symbolic")
                .tooltip_text("Open file")
                .valign(gtk::Align::Center)
                .build();
            open.add_css_class("flat");
            open.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                path,
                move |_| {
                    if let Err(e) = crate::file_actions::open(&path) {
                        window.show_toast(&format!("could not open file: {e}"));
                    }
                }
            ));

            row.add_suffix(&copy);
            row.add_suffix(&reveal);
            row.add_suffix(&open);
            list.append(&row);
        }
    }

    fn open_fingerprint_dialog(&self, fp: Option<String>) {
        let window = FingerprintWindow::new(fp);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: FingerprintWindow, desc: String, fp: String| {
                    parent.request_fingerprint_add(desc, fp);
                    w.close();
                }
            ),
        );
        window.present();
    }

    /// "Run setup / Fix connectivity" helper.
    ///
    /// A blocked host firewall is the single most common reason another machine
    /// can't reach this one (on Windows inbound is denied by default and a stale
    /// Block rule silently shadows every Allow). This dialog explains, in plain
    /// language, what the setup does and — as an explicit transparency
    /// requirement — shows the *exact* commands it would run so a non-technical
    /// user can copy them and sanity-check them before running anything.
    ///
    /// The commands are sourced from the shared `firewall` module (the same
    /// logic behind `mousehole cli doctor`) so the UI can't drift from the CLI.
    /// Actually executing the privileged commands (UAC elevation on Windows) is
    /// a documented follow-up; today the dialog shows + copies the commands and
    /// points at `mousehole cli doctor --apply`.
    fn open_connectivity_setup(&self) {
        let port = self.imp().port.get();
        let exe = current_exe_string();

        let win = adw::Window::builder()
            .title("First-run networking")
            .modal(true)
            .default_width(600)
            .default_height(560)
            .build();
        win.set_transient_for(Some(self));

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&adw::HeaderBar::new());

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();

        let heading = gtk::Label::builder()
            .label("Let other machines reach this one")
            .xalign(0.0)
            .wrap(true)
            .build();
        heading.add_css_class("title-3");
        body.append(&heading);

        let os = firewall::host_os();
        let explanation = gtk::Label::builder()
            .label(connectivity_explanation(os, port))
            .xalign(0.0)
            .wrap(true)
            .build();
        explanation.add_css_class("dim-label");
        body.append(&explanation);

        // The machine's own resolvable name, so the person on the other machine
        // knows exactly what to type (on macOS it must carry the `.local`
        // suffix for mDNS to resolve it; a raw IP is the fallback).
        if let Some(local_name) = own_local_name() {
            let name_row = gtk::Label::builder()
                .use_markup(true)
                .xalign(0.0)
                .wrap(true)
                .selectable(true)
                .label(format!(
                    "On the other machine, enter this machine as \
                     <b>{}</b> (or this machine's IP address).",
                    glib::markup_escape_text(&local_name)
                ))
                .build();
            body.append(&name_row);
        }

        // The exact commands, hidden behind an expander by default: transparency
        // without overwhelming a non-technical user. Selectable + monospace so
        // they can be read and copied verbatim.
        let commands = firewall::suggestions(os.unwrap_or(firewall::TargetOs::Linux), &exe, port);
        let commands_text = render_commands(&commands);

        let expander = gtk::Expander::builder()
            .label("Show the exact commands")
            .build();
        let cmd_view = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(6)
            .bottom_margin(6)
            .left_margin(6)
            .right_margin(6)
            .build();
        cmd_view.buffer().set_text(&commands_text);
        let scroller = gtk::ScrolledWindow::builder()
            .min_content_height(200)
            .vexpand(true)
            .child(&cmd_view)
            .build();
        scroller.add_css_class("card");
        expander.set_child(Some(&scroller));
        body.append(&expander);

        let note_text = match os {
            Some(_) => {
                "Review these before running them. “Apply” runs the firewall \
                 commands for you and will ask for an administrator password. \
                 You can still run them manually (e.g. “mousehole cli doctor \
                 --apply” from an administrator terminal) if you prefer."
            }
            None => {
                "Review these before running them. Automatic apply isn't \
                 available on this platform — run the commands manually to allow \
                 Mousehole through the firewall."
            }
        };
        let note = gtk::Label::builder()
            .label(note_text)
            .xalign(0.0)
            .wrap(true)
            .build();
        note.add_css_class("dim-label");
        note.add_css_class("caption");
        body.append(&note);

        let scroll_body = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&body)
            .build();
        root.append(&scroll_body);

        let button_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk::Align::End)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let copy = gtk::Button::with_label("Copy commands");
        copy.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            commands_text,
            move |_| {
                if let Some(display) = gdk::Display::default() {
                    display.clipboard().set_text(&commands_text);
                    window.show_toast("Copied setup commands to the clipboard");
                }
            }
        ));
        let close = gtk::Button::with_label("Close");
        close.add_css_class("suggested-action");
        close.connect_clicked(clone!(
            #[weak]
            win,
            move |_| win.close()
        ));
        button_box.append(&copy);
        // Only offer one-click apply for the host OS (you can't apply Windows
        // rules from Linux) and only when there's something to apply. The
        // manual copy/show fallback above always remains.
        if let Some(os) = os {
            let apply_cmds = firewall::apply_commands(os, &exe, port);
            if let Some(argv) = firewall::elevated_apply_command(os, &apply_cmds) {
                let apply = gtk::Button::with_label("Apply (requires elevation)");
                apply.connect_clicked(clone!(
                    #[weak(rename_to = window)]
                    self,
                    #[strong]
                    argv,
                    move |button| window.apply_firewall_rules(button, argv.clone())
                ));
                button_box.append(&apply);
            }
        }
        button_box.append(&close);
        root.append(&button_box);

        win.set_content(Some(&root));
        win.present();
    }

    /// Run the elevated firewall-apply command built by the shared `firewall`
    /// module. Elevation is the OS's own prompt (polkit/`pkexec` on Linux,
    /// UAC on Windows, an admin `osascript` on macOS), so we never handle a
    /// password ourselves. The spawn is async (`gio::Subprocess`) to keep the UI
    /// responsive; the button is disabled while it runs and the resulting toast
    /// reflects the *actual* command outcome — a non-zero exit (a cancelled
    /// prompt or a failing command) reports failure rather than a false success,
    /// and the manual copy/show fallback stays available either way.
    fn apply_firewall_rules(&self, button: &gtk::Button, argv: Vec<String>) {
        let args: Vec<&std::ffi::OsStr> = argv.iter().map(std::ffi::OsStr::new).collect();
        let subprocess = match gio::Subprocess::newv(&args, gio::SubprocessFlags::NONE) {
            Ok(subprocess) => subprocess,
            Err(e) => {
                // e.g. the elevation helper (pkexec) isn't installed.
                self.show_toast(&format!("Could not start firewall setup: {e}"));
                return;
            }
        };
        // Restore whatever label the button had (this is shared by the dialog's
        // "Apply (requires elevation)" and the banner's "Allow …" buttons).
        let original_label = button.label().map(|l| l.to_string());
        button.set_sensitive(false);
        button.set_label("Applying…");
        self.show_toast("Applying firewall rules — approve the elevation prompt");
        subprocess.wait_check_async(
            gio::Cancellable::NONE,
            clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                button,
                move |result| {
                    button.set_sensitive(true);
                    if let Some(label) = original_label {
                        button.set_label(&label);
                    }
                    match result {
                        Ok(()) => {
                            window.show_toast("Firewall rules applied");
                            // Never trust the exit code alone to flip the banner
                            // to "configured" — re-probe and let the detected
                            // status decide whether the warning stays (no-op off
                            // Windows).
                            window.detect_firewall_status();
                        }
                        // A cancelled prompt or a failing rule both land here
                        // (non-zero exit). Keep the message and point at
                        // the manual fallback rather than claiming success.
                        Err(_) => window.show_toast(
                            "Firewall setup did not complete (cancelled or \
                             failed) — you can copy the commands and run them \
                             manually",
                        ),
                    }
                }
            ),
        );
    }

    /// One-click handler for the startup firewall banner: apply the elevated
    /// allow rules for the host OS (the same commands as the connectivity
    /// dialog's "Apply"), then re-probe (via [`Self::apply_firewall_rules`]) so
    /// the banner only clears once the rule is actually in place.
    fn apply_firewall_banner(&self) {
        let Some(os) = firewall::host_os() else {
            return;
        };
        let port = self.imp().port.get();
        let exe = current_exe_string();
        let apply_cmds = firewall::apply_commands(os, &exe, port);
        let Some(argv) = firewall::elevated_apply_command(os, &apply_cmds) else {
            return;
        };
        let button = self.imp().firewall_apply_button.get();
        self.apply_firewall_rules(&button, argv);
    }

    /// Startup firewall detection.
    ///
    /// On Windows, other machines can't reach this one until an inbound allow
    /// rule for Mousehole exists and isn't shadowed by a Block. This probes that
    /// state read-only (no elevation) at startup, and after each apply, running
    /// the same `firewall` commands the connectivity dialog shows — but
    /// asynchronously via `gio::Subprocess`, so the UI thread never blocks — and
    /// reveals a prominent one-click banner at the top of Connections when the
    /// rule is Missing or Blocked. On platforms without runtime detection
    /// (Linux/macOS today) this is a no-op and the banner stays hidden.
    pub(super) fn detect_firewall_status(&self) {
        let Some(os) = firewall::host_os() else {
            return;
        };
        let exe = current_exe_string();
        let Some(probes) = firewall::inbound_probes(os, &exe) else {
            return;
        };
        glib::spawn_future_local(clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let status = run_inbound_detection(probes).await;
                window.update_firewall_banner(status);
            }
        ));
    }

    /// Reveal or hide the startup firewall banner from a detected status.
    /// Missing/Blocked show the prominent warning + one-click button (with a
    /// status-specific message); Allowed and Unknown keep it hidden — an
    /// inconclusive probe must never nag with a possibly-wrong warning.
    fn update_firewall_banner(&self, status: firewall::FirewallStatus) {
        log::debug!("inbound firewall status: {status}");
        let imp = self.imp();
        match status {
            firewall::FirewallStatus::Missing => {
                imp.firewall_status_row
                    .set_title("Mousehole isn't allowed through the firewall");
                imp.firewall_status_row
                    .set_subtitle("Other machines can't reach this one until you allow it through");
                imp.firewall_group.set_visible(true);
            }
            firewall::FirewallStatus::Blocked => {
                imp.firewall_status_row
                    .set_title("Mousehole is blocked by the firewall");
                imp.firewall_status_row.set_subtitle(
                    "A firewall rule is blocking incoming connections — allow it through to fix this",
                );
                imp.firewall_group.set_visible(true);
            }
            firewall::FirewallStatus::Allowed | firewall::FirewallStatus::Unknown => {
                imp.firewall_group.set_visible(false);
            }
        }
    }

    fn request_fingerprint_add(&self, desc: String, fp: String) {
        self.request(FrontendRequest::AuthorizeKey(desc, fp));
    }

    fn request_fingerprint_remove(&self, fp: String) {
        self.request(FrontendRequest::RemoveAuthorizedKey(fp));
    }

    /// Open a native multi-file picker and, on accept, send the chosen files
    /// to the given client over the data plane (directed `SendFilesTo`).
    fn open_send_files_dialog(&self, handle: ClientHandle) {
        let dialog = gtk::FileChooserNative::builder()
            .title("Send Files")
            .action(gtk::FileChooserAction::Open)
            .select_multiple(true)
            .transient_for(self)
            .modal(true)
            .accept_label("Send")
            .cancel_label("Cancel")
            .build();
        dialog.connect_response(clone!(
            #[weak(rename_to = window)]
            self,
            move |dialog, response| {
                if response == gtk::ResponseType::Accept {
                    let paths: Vec<PathBuf> = dialog
                        .files()
                        .iter::<gio::File>()
                        .flatten()
                        .filter_map(|f| f.path())
                        .collect();
                    if !paths.is_empty() {
                        window.request(FrontendRequest::SendFilesTo(handle, paths));
                    }
                }
                dialog.destroy();
            }
        ));
        dialog.show();
    }

    fn request(&self, request: FrontendRequest) {
        let mut requester = self.imp().frontend_request_writer.borrow_mut();
        let requester = requester.as_mut().unwrap();
        if let Err(e) = requester.request(request) {
            log::error!("error sending message: {e}");
        };
    }

    pub(super) fn show_toast(&self, msg: &str) {
        let toast = wrapping_toast(msg);
        self.add_toast(toast);
    }

    /// Prompt the user to accept a held incoming file batch (`accept_files =
    /// prompt`). Shown as a persistent toast with an "Accept" action; accepting
    /// publishes the batch, dismissing it (or letting the daemon's timeout
    /// elapse) declines so nothing is written. Exactly one decision is sent.
    pub(super) fn prompt_incoming_files(
        &self,
        fingerprint: String,
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    ) {
        let peer = short_fingerprint(&fingerprint);
        let summary = match files.split_first() {
            Some((only, [])) => only.clone(),
            Some((first, rest)) => format!("{first} +{} more", rest.len()),
            None => "0 files".to_string(),
        };
        let toast = wrapping_toast(&format!(
            "Accept {} file(s) ({}) from {peer}? [{summary}]",
            files.len(),
            human_bytes(total_bytes),
        ));
        // never auto-dismiss; the user must decide (the daemon also bounds this
        // with its own timeout, after which the batch is discarded)
        toast.set_timeout(0);
        toast.set_button_label(Some("Accept"));

        // The Accept button is wired through a per-offer window action (a
        // future simplification could use `button-clicked`). Decline is the dismissal of
        // the toast (the close affordance, or the daemon's own timeout). The
        // `answered` guard ensures the dismissal that *follows* an accept does
        // not also send a decline; the daemon is idempotent regardless (the
        // first response removes the held batch).
        let seq = OFFER_ACTION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let action_name = format!("accept-files-{seq}");
        let action = gio::SimpleAction::new(&action_name, None);
        let answered = std::rc::Rc::new(std::cell::Cell::new(false));

        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            answered,
            #[strong]
            fingerprint,
            move |_, _| {
                answered.set(true);
                window.request(FrontendRequest::RespondToFileOffer {
                    fingerprint: fingerprint.clone(),
                    batch,
                    accept: true,
                });
            }
        ));
        self.add_action(&action);
        toast.set_action_name(Some(&format!("win.{action_name}")));

        toast.connect_dismissed(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            answered,
            #[strong]
            fingerprint,
            move |_| {
                if !answered.replace(true) {
                    window.request(FrontendRequest::RespondToFileOffer {
                        fingerprint: fingerprint.clone(),
                        batch,
                        accept: false,
                    });
                }
                // stop tracking this offer's toast — whether the user answered,
                // closed it, or it was dismissed by `dismiss_file_offer`
                window
                    .imp()
                    .pending_offer_toasts
                    .borrow_mut()
                    .remove(&(fingerprint.clone(), batch));
                window.remove_action(&action_name);
            }
        ));
        // track the toast so a later `FileOfferExpired` can dismiss it
        self.imp()
            .pending_offer_toasts
            .borrow_mut()
            .insert((fingerprint, batch), toast.clone());
        self.add_toast(toast);
    }

    /// Dismiss the pending accept prompt for a held file offer that the daemon
    /// reports is gone (auto-declined at the TTL, or dropped because the sending
    /// peer disconnected) and show a brief explanatory toast. If the user
    /// already answered (or the prompt was never shown) there is nothing to
    /// dismiss, so this is a no-op.
    pub(super) fn dismiss_file_offer(
        &self,
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    ) {
        let toast = self
            .imp()
            .pending_offer_toasts
            .borrow_mut()
            .remove(&(fingerprint.clone(), batch));
        let Some(toast) = toast else {
            // already answered / never prompted — nothing to dismiss
            return;
        };
        // Dismissing fires `connect_dismissed`, which sends a (now redundant)
        // decline for the already-removed offer — the daemon treats that as a
        // debug-log no-op. Its map `remove` is harmless (we removed it above).
        toast.dismiss();
        self.show_toast(&file_offer_expired_message(
            &short_fingerprint(&fingerprint),
            reason,
        ));
    }

    /// Best-effort system/desktop notification (banner shown by the OS even when
    /// the window is unfocused or hidden), raised *in addition* to the in-app
    /// [`show_toast`](Self::show_toast) for events the user must notice while
    /// controlling another machine.
    ///
    /// This goes through GIO's notification backend, which is freedesktop-first:
    /// it works on **Linux** (a correctly-named `.desktop` file is shipped), is
    /// partial and bundle-dependent on **macOS**, and is a **no-op on Windows**
    /// (GIO has no backend there). The in-app toast is therefore the reliable
    /// cross-platform surface; treat this banner as a Linux-first enhancement.
    ///
    /// `id` is the notification id: reusing the same id for a recurring event
    /// replaces the previous banner instead of stacking a new one each time.
    pub(super) fn notify_desktop(&self, id: &str, title: &str, body: &str) {
        let Some(app) = self.application() else {
            return;
        };
        let notification = gio::Notification::new(title);
        notification.set_body(Some(body));
        app.send_notification(Some(id), &notification);
    }

    /// Reflect whether control (pointer/keyboard) is currently on a remote
    /// client. While remote, show a persistent corner toast naming the machine
    /// and the shortcut that returns control; when control comes back, dismiss
    /// it. Driven by `FrontendEvent::ControlStatus`.
    pub(super) fn set_control_status(
        &self,
        active_client: Option<ClientHandle>,
        release_bind: Option<String>,
    ) {
        // Replace any prior indicator so toasts don't stack across crossings.
        if let Some(prev) = self.imp().control_toast.borrow_mut().take() {
            prev.dismiss();
        }
        let Some(handle) = active_client else {
            // Control is home again — withdraw the OS-level banner so it doesn't
            // linger in the notification centre after the pointer returned.
            self.withdraw_control_notification();
            // Clear the tray "glow".
            #[cfg(target_os = "linux")]
            crate::tray::set_remote(None);
            return;
        };
        let name = self.control_target_name(handle);
        let bind = release_bind.unwrap_or_else(|| "the release shortcut".to_string());
        let msg = format!("Controlling {name} — press {bind} to return");
        let toast = wrapping_toast(&msg);
        // 0 = stay until dismissed; control being remote is persistent state.
        toast.set_timeout(0);
        self.add_toast(toast.clone());
        self.imp().control_toast.replace(Some(toast));
        // The in-window toast above is only visible while the Mousehole window
        // is focused — which is exactly *not* the case once control has crossed
        // to another machine and the user is looking at that machine's screen.
        // Raise an OS-level banner as well so the cue is visible with the window
        // backgrounded/hidden. It reuses the same notification id on every
        // crossing (replacing rather than stacking) and is withdrawn when
        // control returns. High priority keeps it resident on shells that
        // support it (a GNOME "glow" in the message tray), rather than
        // auto-expiring like a transient banner.
        let notification = gio::Notification::new("Mousehole");
        notification.set_body(Some(&msg));
        notification.set_priority(gio::NotificationPriority::High);
        if let Some(app) = self.application() {
            app.send_notification(Some(CONTROL_NOTIFICATION_ID), &notification);
        }
        // Persistent, window-independent cue: light up the tray item for as
        // long as control stays remote.
        #[cfg(target_os = "linux")]
        crate::tray::set_remote(Some((name, bind)));
    }

    /// Withdraw the persistent "controlling …" OS banner raised by
    /// [`set_control_status`](Self::set_control_status). Safe to call when
    /// none is showing.
    fn withdraw_control_notification(&self) {
        if let Some(app) = self.application() {
            app.withdraw_notification(CONTROL_NOTIFICATION_ID);
        }
    }

    /// Human-readable name for the client control has crossed to: its hostname,
    /// falling back to its screen position, then the raw handle.
    fn control_target_name(&self, handle: ClientHandle) -> String {
        self.clients()
            .iter::<ClientObject>()
            .flatten()
            .find(|c| c.handle() == handle)
            .map(|c| {
                let data = c.get_data();
                data.hostname
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| format!("the {} machine", data.position))
            })
            .unwrap_or_else(|| format!("client {handle}"))
    }

    pub(super) fn add_toast(&self, toast: adw::Toast) {
        let toast_overlay = &self.imp().toast_overlay;
        toast_overlay.add_toast(toast);
    }

    pub(super) fn set_capture(&self, active: bool) {
        self.imp().capture_active.replace(active);
        self.update_capture_emulation_status();
    }

    pub(super) fn set_emulation(&self, active: bool) {
        self.imp().emulation_active.replace(active);
        self.update_capture_emulation_status();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn refresh_capture_emulation_status(&self) {
        self.update_capture_emulation_status();
    }

    fn update_capture_emulation_status(&self) {
        let capture = self.imp().capture_active.get();
        let emulation = self.imp().emulation_active.get();

        #[cfg(target_os = "macos")]
        {
            // On macOS, capture and emulation share the same TCC gate
            // (Accessibility). Collapse to a single warning row —
            // emulation_status_row stays hidden and capture_status_row
            // doubles as the shared status indicator. Its text and
            // button mutate based on whether we're waiting for AX or
            // waiting for the user to relaunch the app.
            let anything_off = !capture || !emulation;
            self.imp().emulation_status_row.set_visible(false);
            self.imp().capture_status_row.set_visible(anything_off);
            self.imp().capture_emulation_group.set_visible(anything_off);

            if anything_off {
                self.update_macos_warning_row_text();
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            self.imp().capture_status_row.set_visible(!capture);
            self.imp().emulation_status_row.set_visible(!emulation);
            self.imp()
                .capture_emulation_group
                .set_visible(!capture || !emulation);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_macos_warning_row_text(&self) {
        let row = &self.imp().capture_status_row;
        let button = &self.imp().input_capture_button;

        if crate::macos_privacy::accessibility_granted() {
            // AX granted but capture/emulation still off → the daemon
            // subprocess bailed at startup and needs a fresh process to
            // re-initialize with the new grant in place.
            row.set_title("relaunch required");
            row.set_subtitle("Accessibility granted — restart to activate capture and emulation");
            set_button_content_label(button, "Relaunch");
        } else {
            // AX missing → send the user to System Settings.
            row.set_title("input capture is disabled");
            row.set_subtitle("grant Accessibility permission to enable");
            set_button_content_label(button, "Grant");
        }
    }

    pub(super) fn set_authorized_keys(&self, fingerprints: HashMap<String, String>) {
        let authorized = self.authorized();
        // clear list
        authorized.remove_all();
        // insert fingerprints
        for (fingerprint, description) in fingerprints {
            let key_obj = KeyObject::new(description, fingerprint);
            authorized.append(&key_obj);
        }
        self.update_auth_placeholder_visibility();
    }

    pub(super) fn set_pk_fp(&self, fingerprint: &str) {
        self.imp().fingerprint_row.set_subtitle(fingerprint);
        // keep it so pairing codes can be derived locally
        self.imp().own_fingerprint.replace(fingerprint.to_owned());
    }

    /// An unauthorized peer dialed us: it captured our fingerprint during the
    /// (rejected) handshake, and we captured its real fingerprint. Present the
    /// SAS number-matching dialog so the user confirms the peer's identity
    /// out-of-band before we authorize it. Falls back to the manual
    /// fingerprint-comparison dialog if we don't yet know our own fingerprint
    /// (e.g. a request arriving before the initial sync).
    pub(super) fn request_authorization(&self, fingerprint: &str) {
        let own_fp = self.imp().own_fingerprint.borrow().clone();
        if own_fp.is_empty() {
            self.request_authorization_manual(fingerprint);
            return;
        }
        let genuine = sas_code(&own_fp, fingerprint);
        let name = self
            .imp()
            .discovered_names
            .borrow()
            .get(fingerprint)
            .cloned()
            .unwrap_or_else(|| format!("peer {}", short_fingerprint(fingerprint)));

        let (window, content) = self.new_pairing_dialog("Pairing request");
        content.append(&pairing_heading(&format!(
            "\u{201c}{name}\u{201d} wants to pair"
        )));
        content.append(&pairing_body(
            "It is showing a 6-digit code. Select the code below that matches \
             the one on that device. If none match, the request is not genuine \
             \u{2014} abort.",
        ));

        let fingerprint = fingerprint.to_owned();
        for code in pairing::candidate_codes(&genuine) {
            let button = gtk::Button::builder()
                .label(pairing::display_code(&code))
                .build();
            button.add_css_class("pill");
            button.add_css_class("title-2");
            button.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                content,
                #[strong]
                genuine,
                #[strong]
                name,
                #[strong]
                fingerprint,
                #[strong]
                code,
                move |_| {
                    if let Some(w) = content.root().and_downcast::<gtk::Window>() {
                        w.close();
                    }
                    if code == genuine {
                        window.request_fingerprint_add(name.clone(), fingerprint.clone());
                        window.show_toast(&format!("Paired with {name}"));
                    } else {
                        // fail-closed: a wrong pick authorizes nothing.
                        window.show_toast("Codes did not match \u{2014} pairing aborted");
                    }
                }
            ));
            content.append(&button);
        }

        let none = gtk::Button::builder()
            .label("None of these match")
            .margin_top(6)
            .build();
        none.add_css_class("pill");
        none.add_css_class("destructive-action");
        none.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |btn| {
                if let Some(w) = btn.root().and_downcast::<gtk::Window>() {
                    w.close();
                }
                window.show_toast("Pairing aborted \u{2014} nothing was authorized");
            }
        ));
        content.append(&none);

        let manual = gtk::Button::builder()
            .label("Verify by fingerprint instead")
            .margin_top(6)
            .build();
        manual.add_css_class("flat");
        manual.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            fingerprint,
            move |btn| {
                if let Some(w) = btn.root().and_downcast::<gtk::Window>() {
                    w.close();
                }
                window.open_fingerprint_dialog(Some(fingerprint.clone()));
            }
        ));
        content.append(&manual);

        window.present();
    }

    /// Initiator side of SAS pairing: the user clicked "Pair" on a
    /// discovered peer. Fire a probe so the peer surfaces our fingerprint and
    /// can show its pick-one-of-three dialog, and display the single genuine
    /// code here. Nothing is authorized until the user confirms the code
    /// matches on both machines (fail-closed).
    pub(super) fn start_pairing(
        &self,
        name: String,
        fingerprint: String,
        addrs: Vec<std::net::IpAddr>,
        port: u16,
    ) {
        let own_fp = self.imp().own_fingerprint.borrow().clone();
        if own_fp.is_empty() {
            self.show_toast("Still initializing \u{2014} try pairing again in a moment");
            return;
        }
        let genuine = sas_code(&own_fp, &fingerprint);

        // probe the peer so its listener captures our fingerprint and prompts.
        self.request(FrontendRequest::InitiatePairing {
            fingerprint: fingerprint.clone(),
            addrs: addrs.clone(),
            port,
        });

        let (window, content) = self.new_pairing_dialog(&format!("Pair with {name}"));
        content.append(&pairing_heading(&format!(
            "Pair with \u{201c}{name}\u{201d}"
        )));
        content.append(&pairing_body(
            "On the other device, a pairing request will appear asking you to \
             pick a code. Select this code there:",
        ));

        let code_label = gtk::Label::builder()
            .label(pairing::display_code(&genuine))
            .selectable(false)
            .build();
        code_label.add_css_class("title-1");
        code_label.set_margin_top(6);
        code_label.set_margin_bottom(6);
        content.append(&code_label);

        content.append(&pairing_body(
            "Only confirm below once you have selected the matching code on the \
             other device.",
        ));

        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::End)
            .margin_top(6)
            .build();
        let cancel = gtk::Button::with_label("Cancel");
        cancel.connect_clicked(|btn| {
            if let Some(w) = btn.root().and_downcast::<gtk::Window>() {
                w.close();
            }
        });
        let confirm = gtk::Button::with_label("Confirm & add");
        confirm.add_css_class("suggested-action");
        confirm.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            name,
            #[strong]
            fingerprint,
            #[strong]
            addrs,
            move |btn| {
                if let Some(w) = btn.root().and_downcast::<gtk::Window>() {
                    w.close();
                }
                window.request(FrontendRequest::AddDiscovered {
                    name: name.clone(),
                    fingerprint: fingerprint.clone(),
                    addrs: addrs.clone(),
                    port,
                });
                window.remove_discovered_peer(&fingerprint);
            }
        ));
        buttons.append(&cancel);
        buttons.append(&confirm);
        content.append(&buttons);

        window.present();
    }

    /// Build a modal, non-resizable dialog window with a padded vertical
    /// content box, replacing any dialog already open. Returns the window and
    /// its content box so the caller can populate it.
    fn new_pairing_dialog(&self, title: &str) -> (gtk::Window, gtk::Box) {
        if let Some(w) = self.imp().pairing_window.borrow_mut().take() {
            w.close();
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let window = gtk::Window::builder()
            .title(title)
            .modal(true)
            .resizable(false)
            .default_width(360)
            .transient_for(self)
            .child(&content)
            .build();
        self.imp().pairing_window.replace(Some(window.clone()));
        // drop our reference once the dialog closes so the window and its
        // widgets aren't kept alive until the next pairing session.
        window.connect_close_request(clone!(
            #[weak(rename_to = win)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |w| {
                let mut slot = win.imp().pairing_window.borrow_mut();
                if slot.as_ref() == Some(w) {
                    slot.take();
                }
                glib::Propagation::Proceed
            }
        ));
        (window, content)
    }

    fn request_authorization_manual(&self, fingerprint: &str) {
        if let Some(w) = self.imp().authorization_window.borrow_mut().take() {
            w.close();
        }
        let window = AuthorizationWindow::new(fingerprint);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: AuthorizationWindow, fp: String| {
                    w.close();
                    parent.open_fingerprint_dialog(Some(fp));
                }
            ),
        );
        window.connect_closure(
            "cancel-clicked",
            false,
            closure_local!(move |w: AuthorizationWindow| {
                w.close();
            }),
        );
        window.present();
        self.imp().authorization_window.replace(Some(window));
    }
}

fn pairing_heading(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .build();
    label.add_css_class("title-3");
    label
}

fn pairing_body(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .xalign(0.0)
        .build()
}

/// Choose which connected peers a macOS tray drop targets: all of them,
/// in a stable (sorted) order. An empty result means "no peer connected" — the
/// caller then surfaces the failure toast instead of silently no-op'ing.
/// Factored out so the fan-out policy is unit-testable without the GTK objects.
#[cfg(any(target_os = "macos", test))]
fn tray_send_targets(connected: &std::collections::HashSet<ClientHandle>) -> Vec<ClientHandle> {
    let mut targets: Vec<ClientHandle> = connected.iter().copied().collect();
    targets.sort_unstable();
    targets
}

/// Build an `AdwToast` whose title label wraps instead of ellipsizing.
fn wrapping_toast(msg: &str) -> adw::Toast {
    let label = gtk::Label::new(Some(msg));
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_natural_wrap_mode(gtk::NaturalWrapMode::Word);

    let toast = adw::Toast::builder().build();
    toast.set_custom_title(Some(&label));
    toast
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn tray_targets_empty_when_no_peer_connected() {
        let connected: HashSet<ClientHandle> = HashSet::new();
        assert!(tray_send_targets(&connected).is_empty());
    }

    #[test]
    fn tray_targets_single_peer() {
        let connected: HashSet<ClientHandle> = HashSet::from([7]);
        assert_eq!(tray_send_targets(&connected), vec![7]);
    }

    #[test]
    fn tray_targets_fan_out_to_all_sorted() {
        // Multiple connected peers => send to all, deterministically ordered.
        let connected: HashSet<ClientHandle> = HashSet::from([3, 1, 2]);
        assert_eq!(tray_send_targets(&connected), vec![1, 2, 3]);
    }

    #[test]
    fn bare_hostname_gets_local_suffix() {
        assert_eq!(to_local_name("my-pc"), Some("my-pc.local".to_string()));
    }

    #[test]
    fn dotted_name_is_left_untouched() {
        assert_eq!(
            to_local_name("my-pc.local"),
            Some("my-pc.local".to_string())
        );
        assert_eq!(
            to_local_name("host.example.com"),
            Some("host.example.com".to_string())
        );
    }

    #[test]
    fn empty_hostname_yields_none() {
        assert_eq!(to_local_name(""), None);
    }

    #[test]
    fn rendered_commands_include_description_and_shell() {
        let suggestions =
            firewall::suggestions(firewall::TargetOs::Linux, "/usr/bin/mousehole", 4242);
        let text = render_commands(&suggestions);
        // every suggestion contributes a `# description` comment line...
        assert_eq!(
            text.lines().filter(|l| l.starts_with("# ")).count(),
            suggestions.len()
        );
        // ...and the shared firewall logic is the source of the shown commands.
        assert!(text.contains("4242/tcp"));
        assert!(text.contains("4242/udp"));
        // no trailing blank line
        assert!(!text.ends_with('\n'));
    }

    #[test]
    fn windows_explanation_mentions_private_scope_and_port() {
        let text = connectivity_explanation(Some(firewall::TargetOs::Windows), 4242);
        assert!(text.contains("4242"));
        assert!(text.to_lowercase().contains("private"));
    }

    // the stale-prompt dismissal names the peer and phrases the two
    // cleanup reasons differently ("expired" for the TTL, "cancelled" for a
    // peer disconnect).
    #[test]
    fn file_offer_expired_message_wording() {
        assert_eq!(
            file_offer_expired_message("ab:cd", FileOfferExpiredReason::TimedOut),
            "File offer from ab:cd expired"
        );
        assert_eq!(
            file_offer_expired_message("ab:cd", FileOfferExpiredReason::PeerDisconnected),
            "File offer from ab:cd was cancelled"
        );
    }
}
