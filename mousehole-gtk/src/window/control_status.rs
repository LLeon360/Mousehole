//! Showing that this keyboard and mouse are controlling another computer.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::gio;

use mousehole_ipc::ClientHandle;

use super::{Window, wrapping_toast};

/// Sending a notification with the id of an earlier one replaces it.
const CONTROL_NOTIFICATION_ID: &str = "mousehole-control-remote";

impl Window {
    /// While another computer is being controlled, say which one and how to get back:
    /// in a toast, a desktop notification and, on Linux and Windows, the tray icon. The
    /// last two stay visible when the window is hidden.
    pub(super) fn set_control_status(
        &self,
        active_client: Option<ClientHandle>,
        release_bind: Option<String>,
    ) {
        let previous = self.imp().control_toast.take();
        if let Some(previous) = previous {
            previous.dismiss();
        }
        let Some(handle) = active_client else {
            if let Some(app) = self.application() {
                app.withdraw_notification(CONTROL_NOTIFICATION_ID);
            }
            #[cfg(target_os = "linux")]
            crate::tray::set_remote(None);
            #[cfg(windows)]
            crate::windows_tray::set_remote(None);
            #[cfg(target_os = "macos")]
            crate::macos_status_item::set_remote(None);
            return;
        };

        let name = self.control_target_name(handle);
        let bind = release_bind.unwrap_or_else(|| "the release shortcut".to_string());
        let msg = format!("Controlling {name}. Press {bind} to return.");

        let toast = wrapping_toast(&msg);
        toast.set_timeout(0); // stay until dismissed
        toast.set_priority(adw::ToastPriority::High);
        self.add_toast(toast.clone());
        self.imp().control_toast.replace(Some(toast));

        let notification = gio::Notification::new("Mousehole");
        notification.set_body(Some(&msg));
        // Some desktops hide a notification of normal priority after a few seconds.
        notification.set_priority(gio::NotificationPriority::High);
        if let Some(app) = self.application() {
            app.send_notification(Some(CONTROL_NOTIFICATION_ID), &notification);
        }
        #[cfg(target_os = "linux")]
        crate::tray::set_remote(Some((name, bind)));
        #[cfg(windows)]
        crate::windows_tray::set_remote(Some((name, bind)));
        #[cfg(target_os = "macos")]
        crate::macos_status_item::set_remote(Some((name, bind)));
    }

    fn control_target_name(&self, handle: ClientHandle) -> String {
        let Some(client) = self.client_by_handle(handle) else {
            return "another computer".to_string();
        };
        client
            .display_name()
            .unwrap_or_else(|| format!("the computer on the {}", client.position()))
    }

    /// Show a desktop notification, replacing an earlier one with the same `id`. GIO
    /// has no notification backend on Windows and needs an app bundle on macOS, so
    /// show a toast as well.
    pub(super) fn notify_desktop(&self, id: &str, body: &str) {
        let Some(app) = self.application() else {
            return;
        };
        let notification = gio::Notification::new("Mousehole");
        notification.set_body(Some(body));
        app.send_notification(Some(id), &notification);
    }
}
