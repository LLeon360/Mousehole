mod imp;

use std::collections::HashMap;
use std::path::PathBuf;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::{Object, clone};
use gtk::{
    NoSelection, gio,
    glib::{self, closure_local},
};

use lan_mouse_ipc::{
    ClientConfig, ClientHandle, ClientState, DEFAULT_PORT, FrontendRequest, FrontendRequestWriter,
    Position, ShelfItem,
};

use crate::{
    authorization_window::AuthorizationWindow, fingerprint_window::FingerprintWindow,
    key_object::KeyObject, key_row::KeyRow,
};

use super::{client_object::ClientObject, client_row::ClientRow};

/// Monotonic source of unique, per-offer window action names for the
/// "accept incoming files" prompt (see `Window::prompt_incoming_files`).
static OFFER_ACTION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
                        "request-position-change",
                        false,
                        closure_local!(
                            #[strong]
                            window,
                            move |row: ClientRow, pos_idx: u32| {
                                if let Some(client) = window.client_by_idx(row.index() as u32) {
                                    let position = match pos_idx {
                                        0 => Position::Left,
                                        1 => Position::Right,
                                        2 => Position::Top,
                                        _ => Position::Bottom,
                                    };
                                    window.request(FrontendRequest::UpdatePosition(
                                        client.handle(),
                                        position,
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

    fn setup_icon(&self) {
        self.set_icon_name(Some("dev.leonliu.Mousehole"));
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
        if self.clients().n_items() == 0 {
            self.update_placeholder_visibility();
        }
    }

    pub(super) fn update_client_config(&self, handle: ClientHandle, client: ClientConfig) {
        let Some(row) = self.row_for_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        row.set_hostname(client.hostname);
        row.set_port(client.port);
        row.set_position(client.pos);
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
                .icon_name("list-add-symbolic")
                .label("Add")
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
                window.request(FrontendRequest::AddDiscovered {
                    name: name.clone(),
                    fingerprint: fingerprint.clone(),
                    addrs: addrs.clone(),
                    port,
                });
                // optimistically drop the row; the peer now appears under
                // Connections + Incoming Connections
                window.remove_discovered_peer(&fingerprint);
            }
        ));
        row.add_suffix(&button);
        row.set_activatable_widget(Some(&button));

        imp.discovered_list.append(&row);
        imp.discovered_rows.borrow_mut().insert(fingerprint, row);
    }

    pub(super) fn remove_discovered_peer(&self, fingerprint: &str) {
        let imp = self.imp();
        if let Some(row) = imp.discovered_rows.borrow_mut().remove(fingerprint) {
            imp.discovered_list.remove(&row);
        }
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
        let toast = adw::Toast::new(msg);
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
        let toast = adw::Toast::new(&format!(
            "Accept {} file(s) ({}) from {peer}? [{summary}]",
            files.len(),
            human_bytes(total_bytes),
        ));
        // never auto-dismiss; the user must decide (the daemon also bounds this
        // with its own timeout, after which the batch is discarded)
        toast.set_timeout(0);
        toast.set_button_label(Some("Accept"));

        // libadwaita 1.1 has no `button-clicked` signal, so the Accept button is
        // wired through a per-offer window action. Decline is the dismissal of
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
            move |_| {
                if !answered.replace(true) {
                    window.request(FrontendRequest::RespondToFileOffer {
                        fingerprint: fingerprint.clone(),
                        batch,
                        accept: false,
                    });
                }
                window.remove_action(&action_name);
            }
        ));
        self.add_toast(toast);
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
            return;
        };
        let name = self.control_target_name(handle);
        let bind = release_bind.unwrap_or_else(|| "the release shortcut".to_string());
        let msg = format!("Controlling {name} — press {bind} to return");
        let toast = adw::Toast::builder()
            .title(&msg)
            // 0 = stay until dismissed; control being remote is persistent state.
            .timeout(0)
            .build();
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
    }

    pub(super) fn request_authorization(&self, fingerprint: &str) {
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
