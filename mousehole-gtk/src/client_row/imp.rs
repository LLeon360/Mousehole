use std::cell::{Cell, RefCell};

use adw::subclass::prelude::*;
use adw::{ActionRow, prelude::*};
use glib::subclass::InitializingObject;
use gtk::glib::subclass::Signal;
use gtk::glib::{SignalHandlerId, clone};
use gtk::{Button, CompositeTemplate, DropTarget, Entry, EventControllerFocus, gdk, glib};
use mousehole_ipc::{DEFAULT_PORT, Position};
use std::sync::OnceLock;

use crate::{
    client_object::ClientObject, pending_edit::PendingEdit, pointer_speed_row::PointerSpeedRow,
};

#[derive(CompositeTemplate, Default)]
#[template(resource = "/dev/leonliu/Mousehole/client_row.ui")]
pub struct ClientRow {
    #[template_child]
    pub enable_switch: TemplateChild<gtk::Switch>,
    #[template_child]
    pub dns_button: TemplateChild<gtk::Button>,
    #[template_child]
    pub hostname: TemplateChild<gtk::Entry>,
    #[template_child]
    pub port: TemplateChild<gtk::Entry>,
    #[template_child]
    pub dns_loading_indicator: TemplateChild<gtk::Spinner>,
    #[template_child]
    pub controllable_indicator: TemplateChild<gtk::Image>,
    #[template_child]
    pub pointer_speed: TemplateChild<PointerSpeedRow>,
    #[template_child]
    pub send_files_row: TemplateChild<ActionRow>,
    // Blocked while the row shows a value from the daemon, so that it is not sent back.
    hostname_change_handler: RefCell<Option<SignalHandlerId>>,
    port_change_handler: RefCell<Option<SignalHandlerId>>,
    set_state_handler: RefCell<Option<SignalHandlerId>>,
    hostname_edit: PendingEdit,
    port_edit: PendingEdit,
    pub client_object: RefCell<Option<ClientObject>>,
    /// What the daemon last reported, for the words under the name.
    pub connected: Cell<bool>,
    pub controllable: Cell<Option<bool>>,
    pub game_mode: Cell<bool>,
}

#[glib::object_subclass]
impl ObjectSubclass for ClientRow {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "ClientRow";
    const ABSTRACT: bool = false;

    type Type = super::ClientRow;
    type ParentType = adw::ExpanderRow;

    fn class_init(klass: &mut Self::Class) {
        PointerSpeedRow::ensure_type();
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

impl ObjectImpl for ClientRow {
    fn constructed(&self) {
        self.parent_constructed();
        let handler = self.send_when_edited(
            &self.hostname,
            |row| &row.hostname_edit,
            Self::send_hostname,
        );
        self.hostname_change_handler.replace(Some(handler));
        let handler = self.send_when_edited(&self.port, |row| &row.port_edit, Self::send_port);
        self.port_change_handler.replace(Some(handler));
        let handler = self.enable_switch.connect_state_set(clone!(
            #[weak(rename_to = row)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, state| {
                row.obj().emit_by_name::<()>("request-activate", &[&state]);
                glib::Propagation::Proceed
            }
        ));
        self.set_state_handler.replace(Some(handler));

        // Files dropped anywhere on the row are sent to this computer.
        let drop_target = DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        drop_target.connect_drop(clone!(
            #[weak(rename_to = row)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(file_list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let paths: Vec<String> = file_list
                    .files()
                    .iter()
                    .filter_map(|f| f.path())
                    .filter_map(|p| p.to_str().map(str::to_owned))
                    .collect();
                if paths.is_empty() {
                    return false;
                }
                row.obj()
                    .emit_by_name::<()>("request-send-files-paths", &[&paths]);
                true
            }
        ));
        self.obj().add_controller(drop_target);
    }

    fn signals() -> &'static [glib::subclass::Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("request-activate")
                    .param_types([bool::static_type()])
                    .build(),
                Signal::builder("request-delete").build(),
                Signal::builder("request-dns").build(),
                Signal::builder("request-hostname-change")
                    .param_types([String::static_type()])
                    .build(),
                Signal::builder("request-port-change")
                    .param_types([u32::static_type()])
                    .build(),
                Signal::builder("request-pointer-speed")
                    .param_types([u32::static_type()])
                    .build(),
                Signal::builder("request-send-files").build(),
                Signal::builder("request-send-clipboard-files").build(),
                Signal::builder("request-send-files-paths")
                    .param_types([Vec::<String>::static_type()])
                    .build(),
            ]
        })
    }
}

#[gtk::template_callbacks]
impl ClientRow {
    #[template_callback]
    fn handle_request_dns(&self, _: &Button) {
        self.obj().emit_by_name::<()>("request-dns", &[]);
    }

    #[template_callback]
    fn handle_client_delete(&self, _button: &Button) {
        self.obj().emit_by_name::<()>("request-delete", &[]);
    }

    #[template_callback]
    fn handle_request_send_files(&self, _button: &Button) {
        self.obj().emit_by_name::<()>("request-send-files", &[]);
    }

    #[template_callback]
    fn handle_request_send_clipboard_files(&self, _button: &Button) {
        self.obj()
            .emit_by_name::<()>("request-send-clipboard-files", &[]);
    }

    #[template_callback]
    fn handle_speed_chosen(&self, percent: u32) {
        self.obj()
            .emit_by_name::<()>("request-pointer-speed", &[&percent]);
    }

    /// Call `send` when the user has stopped typing, presses Enter or leaves the field. Returns
    /// the handler for changes of the text.
    fn send_when_edited(
        &self,
        entry: &Entry,
        edit: fn(&Self) -> &PendingEdit,
        send: fn(&Self),
    ) -> SignalHandlerId {
        entry.connect_activate(clone!(
            #[weak(rename_to = row)]
            self,
            move |_| send(&row)
        ));
        let focus = EventControllerFocus::new();
        focus.connect_leave(clone!(
            #[weak(rename_to = row)]
            self,
            move |_| send(&row)
        ));
        entry.add_controller(focus);
        entry.connect_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |_| {
                edit(&row).start(clone!(
                    #[weak]
                    row,
                    move || send(&row)
                ));
            }
        ))
    }

    fn send_hostname(&self) {
        if self.hostname_edit.take() {
            self.obj()
                .emit_by_name::<()>("request-hostname-change", &[&self.hostname.text()]);
        }
    }

    fn send_port(&self) {
        if !self.port_edit.take() {
            return;
        }
        let text = self.port.text();
        // the empty field shows the default port as its placeholder
        let port = if text.is_empty() {
            Some(DEFAULT_PORT)
        } else {
            text.parse().ok().filter(|port| *port != 0)
        };
        match port {
            Some(port) => self
                .obj()
                .emit_by_name::<()>("request-port-change", &[&(port as u32)]),
            // show the port that is in use again
            None => self.set_port(self.client().port() as u16),
        }
    }

    pub(super) fn client(&self) -> ClientObject {
        self.client_object.borrow().clone().expect("client object")
    }

    pub(super) fn set_hostname(&self, hostname: Option<String>) {
        if self.hostname_edit.is_pending() {
            return; // do not overwrite what the user is typing
        }
        let position = self.hostname.position();
        let handler = self.hostname_change_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.hostname.block_signal(handler);
        self.client().set_property("hostname", hostname);
        self.hostname.unblock_signal(handler);
        self.hostname.set_position(position);
    }

    pub(super) fn set_port(&self, port: u16) {
        if self.port_edit.is_pending() {
            return;
        }
        let position = self.port.position();
        let handler = self.port_change_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.port.block_signal(handler);
        self.client().set_port(port as u32);
        self.port.unblock_signal(handler);
        self.port.set_position(position);
    }

    pub(super) fn set_position(&self, pos: Position) {
        self.client().set_position(pos.to_string());
    }

    pub(super) fn set_active(&self, active: bool) {
        let handler = self.set_state_handler.borrow();
        let handler = handler.as_ref().expect("signal handler");
        self.enable_switch.block_signal(handler);
        self.client().set_active(active);
        self.enable_switch.unblock_signal(handler);
    }

    pub(super) fn set_connection_state(&self, connected: bool) {
        self.connected.set(connected);
        let class = if connected { "success" } else { "warning" };
        self.dns_button.set_css_classes(&[class]);
    }

    pub(super) fn set_controllable_state(&self, controllable: Option<bool>) {
        self.controllable.set(controllable);
        let controllable = controllable == Some(true);
        let (class, tooltip) = if controllable {
            ("success", "This computer accepts keyboard and mouse input")
        } else {
            (
                "dim-label",
                "Not ready to be controlled. If it is not connected yet, moving the mouse to \
                 it connects. If it is connected, it can't accept input right now: it may be \
                 asleep or in game mode, or Mousehole may lack the permission to control it.",
            )
        };
        let indicator = &self.controllable_indicator;
        indicator.remove_css_class("success");
        indicator.remove_css_class("dim-label");
        indicator.add_css_class(class);
        indicator.set_tooltip_text(Some(tooltip));
    }
}

impl WidgetImpl for ClientRow {}
impl ListBoxRowImpl for ClientRow {}
impl PreferencesRowImpl for ClientRow {}
impl ExpanderRowImpl for ClientRow {}
