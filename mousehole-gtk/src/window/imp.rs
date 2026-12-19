use std::cell::{Cell, RefCell};

use adw::subclass::prelude::*;
use adw::{ActionRow, PreferencesGroup, ToastOverlay, ViewStack, prelude::*};
use glib::subclass::InitializingObject;
use gtk::glib::clone;
use gtk::{Button, CompositeTemplate, Entry, Image, Label, ListBox, gdk, gio, glib};

use mousehole_ipc::{DEFAULT_PORT, FrontendRequestWriter};

use crate::authorization_window::AuthorizationWindow;

#[derive(CompositeTemplate, Default)]
#[template(resource = "/dev/leonliu/Mousehole/window.ui")]
pub struct Window {
    #[template_child]
    pub authorized_placeholder: TemplateChild<ActionRow>,
    #[template_child]
    pub fingerprint_row: TemplateChild<ActionRow>,
    #[template_child]
    pub port_edit_apply: TemplateChild<Button>,
    #[template_child]
    pub port_edit_cancel: TemplateChild<Button>,
    #[template_child]
    pub client_list: TemplateChild<ListBox>,
    #[template_child]
    pub client_placeholder: TemplateChild<ActionRow>,
    /// Container for the visual arrangement grid; the [`LayoutGrid`] is
    /// added at runtime in `Window::setup_clients`.
    #[template_child]
    pub layout_group: TemplateChild<PreferencesGroup>,
    /// The arrangement grid itself, held so client add/remove/position changes
    /// can refresh it.
    pub layout_grid: RefCell<Option<crate::layout_grid::LayoutGrid>>,
    #[template_child]
    pub port_entry: TemplateChild<Entry>,
    #[template_child]
    pub hostname_copy_icon: TemplateChild<Image>,
    #[template_child]
    pub hostname_label: TemplateChild<Label>,
    #[template_child]
    pub toast_overlay: TemplateChild<ToastOverlay>,
    #[template_child]
    pub sidebar_list: TemplateChild<ListBox>,
    #[template_child]
    pub main_stack: TemplateChild<ViewStack>,
    #[template_child]
    pub capture_emulation_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub capture_status_row: TemplateChild<ActionRow>,
    #[template_child]
    pub emulation_status_row: TemplateChild<ActionRow>,
    #[template_child]
    pub input_emulation_button: TemplateChild<Button>,
    #[template_child]
    pub input_capture_button: TemplateChild<Button>,
    #[template_child]
    pub firewall_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub firewall_status_row: TemplateChild<ActionRow>,
    #[template_child]
    pub firewall_apply_button: TemplateChild<Button>,
    #[template_child]
    pub authorized_list: TemplateChild<ListBox>,
    #[template_child]
    pub discovered_list: TemplateChild<ListBox>,
    /// discovered-peer rows keyed by fingerprint, so a `DiscoveredPeerLost`
    /// (or a successful "Add") can remove the right row
    pub discovered_rows: RefCell<std::collections::HashMap<String, ActionRow>>,
    /// advertised name of each discovered peer keyed by fingerprint, so an
    /// incoming pairing request (which carries only a fingerprint) can be
    /// labelled with the peer's name in the SAS dialog
    pub discovered_names: RefCell<std::collections::HashMap<String, String>>,
    /// this machine's own certificate fingerprint, kept so pairing codes can be
    /// derived locally from (own_fp, peer_fp) without a round-trip
    pub own_fingerprint: RefCell<String>,
    /// the currently-open SAS pairing dialog, if any, so a new request replaces
    /// a stale one
    pub pairing_window: RefCell<Option<gtk::Window>>,
    #[template_child]
    pub shelf_list: TemplateChild<ListBox>,
    #[template_child]
    pub received_list: TemplateChild<ListBox>,
    /// Session-scoped list of received file paths, newest last. Persistence /
    /// cross-session history is a follow-up; v1 keeps the tray in memory only.
    pub received_files: RefCell<Vec<std::path::PathBuf>>,
    pub clients: RefCell<Option<gio::ListStore>>,
    pub authorized: RefCell<Option<gio::ListStore>>,
    pub frontend_request_writer: RefCell<Option<FrontendRequestWriter>>,
    pub port: Cell<u16>,
    pub capture_active: Cell<bool>,
    pub emulation_active: Cell<bool>,
    pub authorization_window: RefCell<Option<AuthorizationWindow>>,
    /// The persistent "control is on <machine>" toast shown while the pointer
    /// has crossed to a remote client, held so it can be dismissed when control
    /// returns (see `Window::set_control_status`).
    pub control_toast: RefCell<Option<adw::Toast>>,
    /// The persistent `accept_files = prompt` accept toasts currently on screen,
    /// keyed by the offer identity `(fingerprint, batch)`. Held so that when the
    /// daemon reports the offer is gone (`FileOfferExpired`: TTL/peer-gone) the
    /// matching toast can be dismissed instead of lingering forever (its
    /// `timeout(0)` never auto-expires). An entry is removed when the toast is
    /// dismissed for any reason (user answer, manual close, or this cleanup), so
    /// an already-answered offer's later expiry is a no-op.
    pub pending_offer_toasts: RefCell<std::collections::HashMap<(String, u64), adw::Toast>>,
    /// Handles of peers with a live data-plane connection (the `#46`
    /// reachability signal, mirrored from `update_connection_state`). The macOS
    /// tray drop zone reads this to pick send targets without opening the
    /// main window; only compiled there since nothing else consumes it.
    #[cfg(target_os = "macos")]
    pub connected: RefCell<std::collections::HashSet<mousehole_ipc::ClientHandle>>,
}

#[glib::object_subclass]
impl ObjectSubclass for Window {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "MouseholeWindow";
    const ABSTRACT: bool = false;

    type Type = super::Window;
    type ParentType = adw::ApplicationWindow;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

#[gtk::template_callbacks]
impl Window {
    #[template_callback]
    fn handle_add_client_pressed(&self, _button: &Button) {
        self.obj().request_client_create();
    }

    #[template_callback]
    fn handle_copy_hostname(&self, _: &Button) {
        if let Ok(hostname) = hostname::get() {
            let display = gdk::Display::default().unwrap();
            let clipboard = display.clipboard();
            clipboard.set_text(hostname.to_str().expect("hostname: invalid utf8"));
            let icon = self.hostname_copy_icon.clone();
            icon.set_icon_name(Some("emblem-ok-symbolic"));
            icon.set_css_classes(&["success"]);
            glib::spawn_future_local(clone!(
                #[weak]
                icon,
                async move {
                    glib::timeout_future_seconds(1).await;
                    icon.set_icon_name(Some("edit-copy-symbolic"));
                    icon.set_css_classes(&[]);
                }
            ));
        }
    }

    #[template_callback]
    fn handle_copy_fingerprint(&self, button: &Button) {
        let fingerprint: String = self.fingerprint_row.property("subtitle");
        let display = gdk::Display::default().unwrap();
        let clipboard = display.clipboard();
        clipboard.set_text(&fingerprint);
        button.set_icon_name("emblem-ok-symbolic");
        button.set_css_classes(&["success"]);
        glib::spawn_future_local(clone!(
            #[weak]
            button,
            async move {
                glib::timeout_future_seconds(1).await;
                button.set_icon_name("edit-copy-symbolic");
                button.set_css_classes(&[]);
            }
        ));
    }

    #[template_callback]
    fn handle_port_changed(&self, _entry: &Entry) {
        self.port_edit_apply.set_visible(true);
        self.port_edit_cancel.set_visible(true);
    }

    #[template_callback]
    fn handle_port_edit_apply(&self) {
        self.obj().request_port_change();
    }

    #[template_callback]
    fn handle_port_edit_cancel(&self) {
        log::debug!("cancel port edit");
        self.port_entry
            .set_text(self.port.get().to_string().as_str());
        self.port_edit_apply.set_visible(false);
        self.port_edit_cancel.set_visible(false);
    }

    #[template_callback]
    fn handle_emulation(&self) {
        // On macOS the emulation_status_row is hidden — capture_status_row
        // acts as the shared warning (see update_capture_emulation_status).
        // This handler still fires for the non-macOS platforms where the
        // emulation row is distinct.
        self.obj().request_emulation();
    }

    #[template_callback]
    fn handle_capture(&self) {
        #[cfg(target_os = "macos")]
        {
            use crate::macos_privacy;
            if macos_privacy::accessibility_granted() {
                // AX granted but the row is still visible => the daemon
                // subprocess bailed before AX was in place and needs a
                // fresh process.
                log::info!("capture row clicked in relaunch-required state");
                let Some(app) = self.obj().application() else {
                    log::error!("failed to relaunch: window has no application");
                    self.obj().show_toast("Failed to relaunch Mousehole");
                    return;
                };
                match macos_privacy::relaunch_bundle() {
                    Ok(()) => app.quit(),
                    Err(error) => {
                        log::error!("failed to schedule app relaunch: {error}");
                        self.obj().show_toast("Failed to relaunch Mousehole");
                    }
                }
                return;
            }
            log::info!("capture row clicked in AX-missing state, opening pane");
            macos_privacy::open_accessibility_settings();
        }
        self.obj().request_capture();
    }

    #[template_callback]
    fn handle_add_cert_fingerprint(&self, _button: &Button) {
        self.obj().open_fingerprint_dialog(None);
    }

    #[template_callback]
    fn handle_connectivity_setup(&self, _button: &Button) {
        self.obj().open_connectivity_setup();
    }

    #[template_callback]
    fn handle_firewall_apply(&self, _button: &Button) {
        self.obj().apply_firewall_banner();
    }

    #[template_callback]
    fn handle_shelf_push(&self, _button: &Button) {
        self.obj().request_shelf_push();
    }

    #[template_callback]
    fn handle_shelf_clear(&self, _button: &Button) {
        self.obj().request_shelf_clear();
    }

    #[template_callback]
    fn handle_received_clear(&self, _button: &Button) {
        self.obj().clear_received_files();
    }

    pub fn set_port(&self, port: u16) {
        self.port.set(port);
        if port == DEFAULT_PORT {
            self.port_entry.set_text("");
        } else {
            self.port_entry.set_text(format!("{port}").as_str());
        }
        self.port_edit_apply.set_visible(false);
        self.port_edit_cancel.set_visible(false);
    }
}

impl ObjectImpl for Window {
    fn constructed(&self) {
        if let Ok(hostname) = hostname::get() {
            self.hostname_label
                .set_text(hostname.to_str().expect("hostname: invalid utf8"));
        }
        self.parent_constructed();
        self.set_port(DEFAULT_PORT);
        let obj = self.obj();
        obj.setup_icon();
        obj.setup_sidebar();
        obj.setup_clients();
        obj.setup_authorized();
        obj.setup_received_files();
    }
}

impl WidgetImpl for Window {}
impl WindowImpl for Window {}
impl ApplicationWindowImpl for Window {}
impl AdwApplicationWindowImpl for Window {}
