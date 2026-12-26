use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

use adw::subclass::prelude::*;
use adw::{ActionRow, PreferencesGroup, ToastOverlay, ViewStack, prelude::*};
use glib::subclass::InitializingObject;
use gtk::glib::clone;
use gtk::{Button, CompositeTemplate, Entry, Image, Label, ListBox, gdk, gio, glib};

use mousehole_ipc::{
    ClientHandle, DEFAULT_PORT, FrontendRequestWriter, Shortcut, ShortcutSettings,
};

use super::{pairing_dialogs::OpenDialog, shortcuts::ShortcutRows, speed_offer::ClientSpeed};
use crate::{layout_grid::LayoutGrid, pointer_speed_row::PointerSpeedRow};

#[derive(CompositeTemplate, Default)]
#[template(resource = "/dev/leonliu/Mousehole/window.ui")]
pub struct Window {
    #[template_child]
    pub shortcuts_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub shortcut_targets_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub game_mode_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub lock_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub both_ways_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub translation_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub system_shortcuts_group: TemplateChild<PreferencesGroup>,
    pub keyboard_rows: RefCell<Option<super::keyboard::KeyboardRows>>,
    #[template_child]
    pub return_hint_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub return_hint_switch: TemplateChild<gtk::Switch>,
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
    #[template_child]
    pub layout_group: TemplateChild<PreferencesGroup>,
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
    pub input_capture_button: TemplateChild<Button>,
    #[template_child]
    pub problem_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub listen_problem_row: TemplateChild<ActionRow>,
    #[template_child]
    pub config_problem_row: TemplateChild<ActionRow>,
    #[template_child]
    pub speed_offer_group: TemplateChild<PreferencesGroup>,
    #[template_child]
    pub speed_offer_row: TemplateChild<ActionRow>,
    #[template_child]
    pub speed_offer_button: TemplateChild<Button>,
    #[template_child]
    pub send_help_button: TemplateChild<Button>,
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
    #[template_child]
    pub own_pointer_speed: TemplateChild<PointerSpeedRow>,
    #[template_child]
    pub shelf_list: TemplateChild<ListBox>,
    #[template_child]
    pub received_list: TemplateChild<ListBox>,

    pub frontend_request_writer: RefCell<Option<FrontendRequestWriter>>,
    pub port: Cell<u16>,
    pub capture_active: Cell<bool>,
    pub emulation_active: Cell<bool>,

    pub clients: RefCell<Option<gio::ListStore>>,
    pub layout_grid: RefCell<Option<LayoutGrid>>,
    /// Whether all computers share a desk map, and where this computer is in the arrangement.
    pub desk_map: Cell<(bool, mousehole_ipc::Slot)>,
    /// What decides whether a speed is offered, by client.
    pub speeds: RefCell<std::collections::BTreeMap<mousehole_ipc::ClientHandle, ClientSpeed>>,
    pub shortcut_settings: RefCell<ShortcutSettings>,
    pub client_shortcuts: RefCell<HashMap<ClientHandle, Option<Shortcut>>>,
    pub shortcut_rows: RefCell<Option<ShortcutRows>>,
    pub authorized: RefCell<Option<gio::ListStore>>,
    /// Rows of the computers found on the network, by fingerprint.
    pub discovered_rows: RefCell<HashMap<String, ActionRow>>,
    /// The names they announce, by fingerprint.
    pub discovered_names: RefCell<HashMap<String, String>>,
    /// The clients that are connected: files dropped at the icon go to them, and the
    /// arrangement grid dims the others.
    pub connected: RefCell<std::collections::HashSet<mousehole_ipc::ClientHandle>>,

    /// The fingerprint of this computer's certificate. Empty until the daemon sends it.
    pub own_fingerprint: RefCell<String>,
    /// The open dialog about authorizing a computer.
    pub pairing_dialog: RefCell<Option<OpenDialog>>,

    /// Files received since the window was opened, newest last.
    pub received_files: RefCell<Vec<PathBuf>>,
    /// The size of each of them as shown, `None` for those shown as gone.
    pub received_sizes: RefCell<Vec<Option<u64>>>,
    /// Prompts for files that can still be accepted, by sender fingerprint and batch.
    pub file_offer_toasts: RefCell<HashMap<(String, u64), adw::Toast>>,
    /// The toast shown while another computer is being controlled.
    pub control_toast: RefCell<Option<adw::Toast>>,
}

#[glib::object_subclass]
impl ObjectSubclass for Window {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "MouseholeWindow";
    const ABSTRACT: bool = false;

    type Type = super::Window;
    type ParentType = adw::ApplicationWindow;

    fn class_init(klass: &mut Self::Class) {
        PointerSpeedRow::ensure_type();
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
            display
                .clipboard()
                .set_text(hostname.to_str().expect("hostname: invalid utf8"));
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
        display.clipboard().set_text(&fingerprint);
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
        self.set_port(self.port.get());
    }

    #[template_callback]
    fn handle_retry_listening(&self) {
        self.obj().retry_listening();
    }

    #[template_callback]
    fn handle_emulation(&self) {
        self.obj().request_emulation();
    }

    #[template_callback]
    fn handle_capture(&self) {
        #[cfg(target_os = "macos")]
        {
            use crate::macos_privacy;
            if macos_privacy::accessibility_granted() {
                // The button says "Relaunch", see `Window::update_input_status`.
                let Some(app) = self.obj().application() else {
                    log::error!("failed to relaunch: window has no application");
                    self.obj().show_toast("Could not relaunch Mousehole");
                    return;
                };
                match macos_privacy::relaunch_bundle() {
                    Ok(()) => app.quit(),
                    Err(error) => {
                        log::error!("failed to schedule app relaunch: {error}");
                        self.obj().show_toast("Could not relaunch Mousehole");
                    }
                }
                return;
            }
            macos_privacy::open_accessibility_settings();
        }
        self.obj().request_capture();
    }

    #[template_callback]
    fn handle_add_cert_fingerprint(&self, _button: &Button) {
        self.obj().open_fingerprint_dialog(None);
    }

    #[template_callback]
    fn handle_firewall_setup(&self, _button: &Button) {
        self.obj().open_firewall_setup();
    }

    #[template_callback]
    fn handle_firewall_apply(&self, _button: &Button) {
        self.obj().apply_firewall_warning();
    }

    #[template_callback]
    fn handle_own_speed_chosen(&self, percent: u32) {
        self.obj().request_own_pointer_speed(percent as u16);
    }

    #[template_callback]
    fn handle_speed_offer_accept(&self, _: &Button) {
        self.obj().accept_speed_offer();
    }

    #[template_callback]
    fn handle_speed_offer_adjust(&self, _: &Button) {
        self.obj().adjust_offered_speed();
    }

    #[template_callback]
    fn handle_speed_offer_dismiss(&self, _: &Button) {
        self.obj().dismiss_speed_offer();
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

    /// Show the port in use and leave editing. The entry shows the default port as its
    /// placeholder.
    pub fn set_port(&self, port: u16) {
        self.port.set(port);
        if port == DEFAULT_PORT {
            self.port_entry.set_text("");
        } else {
            self.port_entry.set_text(&port.to_string());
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
        if crate::tray::SUPPORTS_RETURN_NOTE {
            self.return_hint_group.set_visible(true);
            self.return_hint_switch
                .set_active(crate::prefs::return_hint_enabled());
            self.return_hint_switch.connect_active_notify(|switch| {
                crate::prefs::set_return_hint_enabled(switch.is_active());
            });
        }
        obj.setup_icon();
        obj.setup_sidebar();
        obj.setup_send_help();
        obj.setup_clients();
        obj.setup_shortcuts();
        obj.setup_keyboard();
        obj.setup_authorized();
        obj.rebuild_received_list();
        obj.connect_is_active_notify(|window| {
            if window.is_active() {
                window.refresh_received_list();
            }
        });
    }
}

impl WidgetImpl for Window {}
impl WindowImpl for Window {}
impl ApplicationWindowImpl for Window {}
impl AdwApplicationWindowImpl for Window {}
