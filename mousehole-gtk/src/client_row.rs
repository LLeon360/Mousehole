mod imp;
mod pending_edit;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib::{self, Object};

use mousehole_ipc::{DEFAULT_PORT, Position};

use super::ClientObject;

glib::wrapper! {
    /// The settings of one computer that can be controlled. Changes by the user are emitted
    /// as `request-*` signals; the methods here show what the daemon reports.
    pub struct ClientRow(ObjectSubclass<imp::ClientRow>)
    @extends gtk::ListBoxRow, gtk::Widget, adw::PreferencesRow, adw::ExpanderRow,
    @implements gtk::Accessible, gtk::Actionable, gtk::Buildable, gtk::ConstraintTarget;
}

impl ClientRow {
    pub fn new(client: &ClientObject) -> Self {
        let row: Self = Object::builder().build();
        row.imp().client_object.replace(Some(client.clone()));
        row.bind(client);
        row.refresh_version_status();
        row
    }

    fn bind(&self, client: &ClientObject) {
        let imp = self.imp();

        // `active` is where the knob of the switch is, `state` is how the switch is drawn.
        for switch_property in ["state", "active"] {
            client
                .bind_property("active", &imp.enable_switch.get(), switch_property)
                .sync_create()
                .build();
        }
        client
            .bind_property("hostname", &imp.hostname.get(), "text")
            .transform_to(|_, hostname: Option<String>| Some(hostname.unwrap_or_default()))
            .sync_create()
            .build();
        client
            .bind_property("hostname", self, "title")
            .transform_to(|_, hostname: Option<String>| {
                Some(match hostname {
                    Some(hostname) => glib::markup_escape_text(&hostname).to_string(),
                    None => "<span font_style=\"italic\" font_weight=\"light\" \
                             foreground=\"darkgrey\">No hostname yet</span>"
                        .to_string(),
                })
            })
            .sync_create()
            .build();
        client
            .bind_property("port", &imp.port.get(), "text")
            .transform_to(|_, port: u32| {
                // The entry shows the default port as its placeholder.
                Some(if port == DEFAULT_PORT as u32 {
                    String::new()
                } else {
                    port.to_string()
                })
            })
            .sync_create()
            .build();
        client
            .bind_property("resolving", &imp.dns_loading_indicator.get(), "spinning")
            .sync_create()
            .build();
        client
            .bind_property("ips", &imp.dns_button.get(), "tooltip-text")
            .transform_to(|_, ips: Vec<String>| {
                Some(if ips.is_empty() {
                    "No IP address found for this computer. Click to look it up again.".to_string()
                } else {
                    ips.join("\n")
                })
            })
            .sync_create()
            .build();
    }

    pub fn set_active(&self, active: bool) {
        self.imp().set_active(active);
    }

    pub fn set_hostname(&self, hostname: Option<String>) {
        self.imp().set_hostname(hostname);
    }

    pub fn set_port(&self, port: u16) {
        self.imp().set_port(port);
    }

    pub fn set_position(&self, pos: Position) {
        self.imp().set_position(pos);
    }

    /// Show whether there is a connection for the clipboard and files.
    pub fn set_connection_state(&self, connected: bool) {
        self.imp().set_connection_state(connected);
    }

    /// Show whether the computer accepts keyboard and mouse input. It may be connected and
    /// still not accept any, for example while it is asleep.
    pub fn set_controllable_state(&self, controllable: bool) {
        self.imp().set_controllable_state(controllable);
    }

    /// Say so if the other computer runs a different version.
    pub fn refresh_version_status(&self) {
        let note = version_note(self.imp().client().peer_commit(), crate::local_commit());
        if note.is_some() {
            self.add_css_class("peer-mismatch");
        } else {
            self.remove_css_class("peer-mismatch");
        }
        self.set_subtitle(&note.unwrap_or_default());
    }
}

fn version_note(peer: Option<String>, local: Option<String>) -> Option<String> {
    let (peer, local) = (peer?, local?);
    (peer != local).then(|| {
        format!(
            "Different version: {peer} there, {local} here. If something does not work, \
             install the same version on both."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_object::commit_to_string;

    #[test]
    fn only_known_and_different_versions_are_mentioned() {
        let commit = |commit: &[u8; 8]| commit_to_string(Some(*commit));
        let note = version_note(commit(b"c3b5d20f"), commit(b"71f108b0")).unwrap();
        assert!(note.contains("c3b5d20f") && note.contains("71f108b0"));

        assert_eq!(version_note(commit(b"c3b5d20f"), commit(b"c3b5d20f")), None);
        assert_eq!(version_note(None, commit(b"c3b5d20f")), None);
        assert_eq!(version_note(commit(b"????????"), commit(b"c3b5d20f")), None);
        assert_eq!(version_note(commit(b"c3b5d20f"), commit(b"????????")), None);
    }
}
