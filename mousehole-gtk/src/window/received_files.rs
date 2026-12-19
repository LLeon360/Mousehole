//! The list of files received since the window was opened.

use std::path::{Path, PathBuf};

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;

use mousehole_ipc::FrontendRequest;

use super::{Window, clear_list, row_button};
use crate::file_actions::{self, human_bytes, safe_display_name};

/// Each entry costs a row and a `stat` whenever the list is rebuilt, so the oldest
/// ones are dropped. The files themselves stay on disk.
const MAX_RECEIVED_FILES: usize = 200;

impl Window {
    pub(super) fn add_received_files(&self, paths: Vec<PathBuf>) {
        {
            let mut files = self.imp().received_files.borrow_mut();
            files.extend(paths);
            let overflow = files.len().saturating_sub(MAX_RECEIVED_FILES);
            files.drain(..overflow);
        }
        self.rebuild_received_list();
    }

    /// Empty the list. The files stay on disk.
    pub(super) fn clear_received_files(&self) {
        self.imp().received_files.borrow_mut().clear();
        self.rebuild_received_list();
    }

    /// Show the received files, newest first, or a hint if there are none.
    pub(super) fn rebuild_received_list(&self) {
        let list = self.imp().received_list.get();
        clear_list(&list);

        let files = self.imp().received_files.borrow();
        if files.is_empty() {
            let row = adw::ActionRow::builder()
                .title("No files received yet")
                .subtitle("Files sent to this computer appear here")
                .build();
            list.append(&row);
        }
        for path in files.iter().rev() {
            list.append(&self.received_file_row(path));
        }
    }

    fn received_file_row(&self, path: &Path) -> adw::ActionRow {
        let subtitle = match std::fs::metadata(path) {
            Ok(meta) => human_bytes(meta.len()),
            Err(_) => "Moved or deleted".to_string(),
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&safe_display_name(path)))
            .subtitle(subtitle)
            .build();
        let path = path.to_owned();

        let copy = row_button("edit-copy-symbolic", "Copy file");
        copy.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            path,
            move |_| {
                window.request(FrontendRequest::CopyFilesToClipboard(vec![path.clone()]));
                // The daemon does not report whether this worked, so do not say it did.
                window.show_toast("Paste in your file manager to place the file");
            }
        ));

        let reveal = row_button("folder-symbolic", "Show in file manager");
        reveal.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            path,
            move |_| {
                if let Err(e) = file_actions::reveal(&path) {
                    window.show_toast(&format!("Could not show the file: {e}"));
                }
            }
        ));

        let open = row_button("document-open-symbolic", "Open file");
        open.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Err(e) = file_actions::open(&path) {
                    window.show_toast(&format!("Could not open the file: {e}"));
                }
            }
        ));

        for button in [copy, reveal, open] {
            row.add_suffix(&button);
        }
        row
    }
}
