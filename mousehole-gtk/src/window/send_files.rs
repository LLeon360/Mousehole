//! Choosing files and sending them to other computers.

use std::path::PathBuf;

use adw::prelude::*;
use glib::clone;
use gtk::{gio, glib};

use mousehole_ipc::{ClientHandle, FrontendRequest};

use super::Window;

impl Window {
    /// Let the user choose files and send them to one client.
    pub(super) fn open_send_files_dialog(&self, handle: ClientHandle) {
        let dialog = gtk::FileChooserNative::builder()
            .title("Send files")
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
                    let paths = dialog
                        .files()
                        .iter::<gio::File>()
                        .flatten()
                        .filter_map(|f| f.path())
                        .collect();
                    window.send_files(handle, paths);
                }
                dialog.destroy();
            }
        ));
        dialog.show();
    }

    pub(super) fn send_files(&self, handle: ClientHandle, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.request(FrontendRequest::SendFilesTo(handle, paths));
        }
    }

    /// Whether a drop at the menu bar or tray icon has anywhere to go.
    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn has_connected_computer(&self) -> bool {
        use adw::subclass::prelude::*;

        !self.imp().connected.borrow().is_empty()
    }

    /// Send files dropped at the menu bar or tray icon to every connected client. A drop
    /// there does not say which one is meant.
    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn send_files_to_all(&self, paths: Vec<PathBuf>) {
        use adw::subclass::prelude::*;

        let connected = self.imp().connected.borrow().clone();
        if connected.is_empty() {
            self.show_toast("Could not send files: no computer is connected");
        }
        for handle in connected {
            self.send_files(handle, paths.clone());
        }
    }
}
