//! Computers running Mousehole that were found on the local network.

use std::net::IpAddr;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;

use super::Window;
use crate::pairing::short_fingerprint;

impl Window {
    pub(super) fn add_discovered_peer(
        &self,
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    ) {
        // A computer is reported again when its address changes.
        self.remove_discovered_peer(&fingerprint);

        let short_fp = short_fingerprint(&fingerprint);
        let subtitle = match addrs.first() {
            Some(ip) => format!("{ip} · {short_fp}"),
            None => short_fp,
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&name))
            .subtitle(subtitle)
            .build();

        let button = gtk::Button::builder()
            .valign(gtk::Align::Center)
            .child(
                &adw::ButtonContent::builder()
                    .icon_name("channel-secure-symbolic")
                    .label("Pair")
                    .build(),
            )
            .build();
        button.add_css_class("flat");
        button.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            fingerprint,
            #[strong]
            name,
            move |_| {
                window.start_pairing(name.clone(), fingerprint.clone(), addrs.clone(), port);
            }
        ));
        row.add_suffix(&button);
        row.set_activatable_widget(Some(&button));

        let imp = self.imp();
        imp.discovered_list.append(&row);
        imp.discovered_names
            .borrow_mut()
            .insert(fingerprint.clone(), name);
        imp.discovered_rows.borrow_mut().insert(fingerprint, row);
    }

    pub(super) fn remove_discovered_peer(&self, fingerprint: &str) {
        let imp = self.imp();
        imp.discovered_names.borrow_mut().remove(fingerprint);
        let row = imp.discovered_rows.borrow_mut().remove(fingerprint);
        if let Some(row) = row {
            imp.discovered_list.remove(&row);
        }
    }
}
