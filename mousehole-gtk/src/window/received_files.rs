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

    pub(super) fn rebuild_received_list(&self) {
        let list = self.imp().received_list.get();
        clear_list(&list);

        let files = self.imp().received_files.borrow();
        let sizes: Vec<_> = files.iter().map(|path| file_size(path)).collect();
        if files.is_empty() {
            let row = adw::ActionRow::builder()
                .title("No files received yet")
                .subtitle("Files sent to this computer appear here")
                .build();
            list.append(&row);
        }
        for (path, size) in files.iter().zip(&sizes).rev() {
            list.append(&match size {
                Some(size) => self.received_file_row(path, *size),
                None => self.missing_file_row(path),
            });
        }
        self.imp().received_sizes.replace(sizes);
    }

    /// Show which files are gone or back. Nothing reports when the user moves or deletes a file,
    /// so this is called when they return to the window, which is after they used a file manager.
    pub(super) fn refresh_received_list(&self) {
        let sizes: Vec<_> = {
            let files = self.imp().received_files.borrow();
            files.iter().map(|path| file_size(path)).collect()
        };
        // Rebuilding drops the keyboard focus, so only do it for a reason.
        if sizes != *self.imp().received_sizes.borrow() {
            self.rebuild_received_list();
        }
    }

    /// Whether a file can still be used. If not, the user is told and its row changes.
    fn check_received_file(&self, path: &Path) -> bool {
        if path.exists() {
            return true;
        }
        self.show_toast(&format!("{} was moved or deleted", safe_display_name(path)));
        // The button that was pressed is part of the list, so let its signal finish first.
        glib::idle_add_local_once(clone!(
            #[weak(rename_to = window)]
            self,
            move || window.refresh_received_list()
        ));
        false
    }

    /// A row for a file that is no longer where it was saved.
    fn missing_file_row(&self, path: &Path) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&safe_display_name(path)))
            .subtitle("Moved or deleted")
            .css_classes(["dim-label"])
            .build();
        let remove = row_button("edit-clear-symbolic", "Remove from this list");
        let path = path.to_owned();
        remove.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                window
                    .imp()
                    .received_files
                    .borrow_mut()
                    .retain(|file| *file != path);
                glib::idle_add_local_once(clone!(
                    #[weak]
                    window,
                    move || window.rebuild_received_list()
                ));
            }
        ));
        row.add_suffix(&remove);
        row
    }

    fn received_file_row(&self, path: &Path, size: u64) -> adw::ActionRow {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&safe_display_name(path)))
            .subtitle(human_bytes(size))
            .build();

        let copy =
            self.received_file_button("edit-copy-symbolic", "Copy file", path, |window, path| {
                window.request(FrontendRequest::CopyFilesToClipboard(vec![path.to_owned()]));
                // The daemon does not report whether copying worked, so only say what to do next.
                window.show_toast("Paste in your file manager to place the file");
            });
        let reveal = self.received_file_button(
            "folder-symbolic",
            "Show in file manager",
            path,
            |window, path| {
                if let Err(e) = file_actions::reveal(path) {
                    window.show_toast(&format!("Could not show the file: {e}"));
                }
            },
        );
        let open = self.received_file_button(
            "document-open-symbolic",
            "Open file",
            path,
            |window, path| {
                let path = path.to_owned();
                glib::spawn_future_local(clone!(
                    #[weak]
                    window,
                    async move {
                        if let Err(e) = file_actions::open(&path).await {
                            let name = safe_display_name(&path);
                            window.show_toast(&format!("Could not open {name}: {e}"));
                        }
                    }
                ));
            },
        );
        for button in [copy, reveal, open] {
            row.add_suffix(&button);
        }
        row
    }

    /// A button that does something with a received file, after checking that it still exists.
    fn received_file_button(
        &self,
        icon: &str,
        tooltip: &str,
        path: &Path,
        action: fn(&Window, &Path),
    ) -> gtk::Button {
        let button = row_button(icon, tooltip);
        let path = path.to_owned();
        button.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if window.check_received_file(&path) {
                    action(&window, &path);
                }
            }
        ));
        button
    }
}

/// `None` if the file is gone or cannot be read.
fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|meta| meta.len())
}
