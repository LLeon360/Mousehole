//! Showing that this keyboard and mouse are controlling another computer.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::gio;

use mousehole_ipc::{ClientHandle, Slot};

use super::{Window, wrapping_toast};
use crate::shortcut_button::shortcut_label;

/// Sending a notification with the id of an earlier one replaces it.
const CONTROL_NOTIFICATION_ID: &str = "mousehole-control-remote";

impl Window {
    /// While another computer is being controlled, say which one and how to get back:
    /// in a toast, at the menu bar or tray icon and, except on Windows, in a desktop
    /// notification. The last two stay visible when the window is hidden.
    pub(super) fn set_control_status(
        &self,
        active_client: Option<ClientHandle>,
        release_bind: Option<String>,
    ) {
        let previous = self.imp().control_toast.take();
        if let Some(previous) = previous {
            previous.dismiss();
        }
        let app = self
            .application()
            .filter(|_| crate::tray::USES_NOTIFICATIONS);
        let Some(handle) = active_client else {
            if let Some(app) = app {
                app.withdraw_notification(CONTROL_NOTIFICATION_ID);
            }
            crate::tray::set_remote(None);
            return;
        };

        let name = self.control_target_name(handle);
        let bind = release_bind.unwrap_or_else(|| "the release shortcut".to_string());
        let shortcut = shortcut_label(&bind);
        let msg = format!("Controlling {name}. Press {shortcut} to return.");

        let toast = wrapping_toast(&msg);
        toast.set_timeout(0); // stay until dismissed
        toast.set_priority(adw::ToastPriority::High);
        self.add_toast(toast.clone());
        self.imp().control_toast.replace(Some(toast));

        let notification = gio::Notification::new("Mousehole");
        notification.set_body(Some(&msg));
        // Some desktops hide a notification of normal priority after a few seconds.
        notification.set_priority(gio::NotificationPriority::High);
        if let Some(app) = app {
            app.send_notification(Some(CONTROL_NOTIFICATION_ID), &notification);
        }
        crate::tray::set_remote(Some((name, bind)));
    }

    fn control_target_name(&self, handle: ClientHandle) -> String {
        let Some(client) = self.client_by_handle(handle) else {
            return "another computer".to_string();
        };
        client.display_name().unwrap_or_else(|| {
            let slot = client.position().parse::<Slot>().ok();
            match slot.and_then(Slot::edge) {
                Some(edge) => format!("the computer on the {edge}"),
                None => "another computer".to_string(),
            }
        })
    }

    /// Show a desktop notification, replacing an earlier one with the same `id`, or on Windows
    /// a note next to the tray icon. GIO needs an app bundle for notifications on macOS, so
    /// show a toast as well.
    pub(super) fn notify_desktop(&self, id: &str, body: &str) {
        if !crate::tray::USES_NOTIFICATIONS {
            crate::tray::show_message(body);
            return;
        }
        let Some(app) = self.application() else {
            return;
        };
        let notification = gio::Notification::new("Mousehole");
        notification.set_body(Some(body));
        app.send_notification(Some(id), &notification);
    }
}
