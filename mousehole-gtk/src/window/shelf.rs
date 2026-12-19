//! The clipboard shelf: copied items the user put there, shared between computers.

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;

use mousehole_ipc::{FrontendRequest, ShelfItem};

use super::{Window, clear_list, row_button};

impl Window {
    pub(super) fn request_shelf_push(&self) {
        self.request(FrontendRequest::ShelfPush);
    }

    pub(super) fn request_shelf_clear(&self) {
        self.request(FrontendRequest::ShelfClear);
    }

    /// Show `items`, which the daemon sends newest first.
    pub(super) fn update_shelf(&self, items: Vec<ShelfItem>) {
        let list = self.imp().shelf_list.get();
        clear_list(&list);
        if items.is_empty() {
            let row = adw::ActionRow::builder()
                .title("The shelf is empty")
                .subtitle("Copy something, then choose Push to put it here")
                .build();
            list.append(&row);
        }
        for item in items {
            list.append(&self.shelf_row(item));
        }
    }

    fn shelf_row(&self, item: ShelfItem) -> adw::ActionRow {
        let (id, pinned) = (item.id, item.pinned);
        let kind = match item.kind.as_str() {
            "text" => "Text",
            "image" => "Image",
            other => other,
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&item.preview))
            .subtitle(kind)
            .build();

        let (pin_icon, pin_tooltip) = if pinned {
            ("starred-symbolic", "Unpin")
        } else {
            ("non-starred-symbolic", "Pin")
        };
        for (icon, tooltip, request) in [
            (
                pin_icon,
                pin_tooltip,
                FrontendRequest::ShelfPin(id, !pinned),
            ),
            (
                "edit-paste-symbolic",
                "Copy to clipboard",
                FrontendRequest::ShelfApply(id),
            ),
            (
                "user-trash-symbolic",
                "Remove from shelf",
                FrontendRequest::ShelfRemove(id),
            ),
        ] {
            let button = row_button(icon, tooltip);
            button.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.request(request.clone())
            ));
            row.add_suffix(&button);
        }
        row
    }
}
