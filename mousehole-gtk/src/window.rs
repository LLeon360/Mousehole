//! The main window. Each module below adds the methods for one part of it; `imp` holds
//! the widgets from `window.ui` and the state the modules share.

mod about;
mod authorized_computers;
mod client_list;
mod control_status;
mod events;
mod file_offers;
mod firewall_setup;
mod help;
mod imp;
mod input_status;
mod key_diagram;
mod keyboard;
mod nearby_computers;
mod pairing_dialogs;
mod problems;
mod received_files;
mod send_files;
mod send_help;
mod shelf;
mod shortcuts;
mod speed_offer;
mod tour;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::{Object, clone};
use gtk::{gio, glib};

use mousehole_ipc::{DEFAULT_PORT, FrontendRequest, FrontendRequestWriter};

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
        window.setup_about_action();
        window.setup_tour();
        window
    }

    fn request(&self, request: FrontendRequest) {
        let mut requester = self.imp().frontend_request_writer.borrow_mut();
        let requester = requester.as_mut().unwrap();
        if let Err(e) = requester.request(request) {
            log::error!("error sending message: {e}");
        };
    }

    /// Add the action behind the "Game mode" menu item.
    ///
    /// The menu shows the state that the daemon reports, which
    /// [`set_switching_enabled`](Self::set_switching_enabled) applies. The handler only
    /// sends the request.
    fn setup_switching_action(&self) {
        let action = gio::SimpleAction::new_stateful("game-mode", None, &false.to_variant());
        action.connect_change_state(clone!(
            #[weak(rename_to = window)]
            self,
            move |_action, requested| {
                let game_mode = requested.and_then(|s| s.get::<bool>()).unwrap_or(false);
                window.request(FrontendRequest::SetSwitchingEnabled(!game_mode));
            }
        ));
        self.add_action(&action);
    }

    /// Whether game mode is on, as far as the daemon has said.
    pub(crate) fn game_mode(&self) -> bool {
        self.lookup_action("game-mode")
            .and_then(|action| action.state())
            .and_then(|state| state.get::<bool>())
            .unwrap_or(false)
    }

    pub(crate) fn toggle_game_mode(&self) {
        // The request is the other way round: switching is possible while game mode is off.
        self.request(FrontendRequest::SetSwitchingEnabled(self.game_mode()));
    }

    /// Show the daemon's switching state in the menu and at the tray icon. Only a change shows a toast,
    /// because the daemon also reports the state when a window connects.
    fn set_switching_enabled(&self, enabled: bool) {
        let Some(action) = self
            .lookup_action("game-mode")
            .and_downcast::<gio::SimpleAction>()
        else {
            return;
        };
        let game_mode = !enabled;
        if game_mode == self.game_mode() {
            return;
        }
        action.set_state(&game_mode.to_variant());
        crate::tray::set_game_mode(game_mode, self.game_mode_shortcut());
        let message = if game_mode {
            match self.game_mode_shortcut() {
                Some(shortcut) => format!(
                    "Game mode is on. Your mouse stays on this computer, and other computers cannot \
                     control it. Press {shortcut} to turn it off."
                ),
                None => "Game mode is on. Your mouse stays on this computer, and other computers \
                         cannot control it."
                    .to_string(),
            }
        } else {
            "Game mode is off".to_string()
        };
        self.show_toast(&message);
        // After the shortcut was pressed, another program is in front.
        if !self.is_active() {
            self.notify_desktop("mousehole-game-mode", &message);
        }
    }

    fn setup_lock_all_action(&self) {
        let action = gio::SimpleAction::new("lock-all", None);
        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.request(FrontendRequest::LockAll)
        ));
        self.add_action(&action);
    }

    fn setup_icon(&self) {
        self.set_icon_name(Some("dev.leonliu.Mousehole"));
    }

    /// Make the sidebar switch pages, and open the first one. A row's widget name is the
    /// name of its page.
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

    /// Show the port the daemon listens on, and why it kept the old one if `error` is set.
    fn update_port(&self, port: u16, error: Option<String>) {
        if let Some(error) = error {
            self.show_toast(&error);
        }
        self.imp().set_port(port);
    }

    fn request_port_change(&self) {
        match parse_port(&self.imp().port_entry.text()) {
            Some(port) => self.request(FrontendRequest::ChangePort(port)),
            None => self.show_toast("The port has to be a number from 1 to 65535"),
        }
    }

    /// The daemon is gone, and with it the control over another computer.
    pub(crate) fn daemon_lost(&self) {
        self.set_control_status(None, None);
    }

    fn request_own_pointer_speed(&self, percent: u16) {
        self.request(FrontendRequest::SetPointerSpeed(None, percent));
    }

    /// Show a message for a few seconds.
    fn show_toast(&self, msg: &str) {
        let imp = self.imp();
        let toast = wrapping_toast(msg);
        // Only one toast is visible at a time. Behind one without a time limit, this one would
        // wait until that is dismissed. With a high priority, it is shown at once and the other
        // one comes back afterwards.
        if imp.control_toast.borrow().is_some() || !imp.file_offer_toasts.borrow().is_empty() {
            toast.set_priority(adw::ToastPriority::High);
        }
        self.add_toast(toast);
    }

    fn add_toast(&self, toast: adw::Toast) {
        self.imp().toast_overlay.add_toast(toast);
    }
}

/// The port in the entry, which shows the default one as its placeholder while it is empty.
fn parse_port(text: &str) -> Option<u16> {
    match text.trim() {
        "" => Some(DEFAULT_PORT),
        text => text.parse().ok().filter(|port| *port != 0),
    }
}

/// A toast that wraps a long message instead of cutting it off.
fn wrapping_toast(msg: &str) -> adw::Toast {
    let label = gtk::Label::new(Some(msg));
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_natural_wrap_mode(gtk::NaturalWrapMode::Word);

    let toast = adw::Toast::builder().build();
    toast.set_custom_title(Some(&label));
    toast
}

/// An icon button for the end of a list row.
fn row_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .build();
    button.add_css_class("flat");
    button
}

fn clear_list(list: &gtk::ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_usable_ports_are_accepted() {
        assert_eq!(parse_port(""), Some(DEFAULT_PORT));
        assert_eq!(parse_port(" 4343 "), Some(4343));
        for text in ["0", "70000", "-1", "port"] {
            assert_eq!(parse_port(text), None);
        }
    }
}
