mod imp;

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

    pub fn set_pointer_speed(&self, percent: u16) {
        self.imp().pointer_speed.show_speed(percent);
    }

    /// Offer a pointer speed that was estimated for this computer, or none.
    pub fn set_suggested_pointer_speed(&self, percent: Option<u16>) {
        self.imp().pointer_speed.show_suggestion(percent);
    }

    /// Open the row and lead the user to the pointer speed.
    pub fn reveal_pointer_speed(&self) {
        self.reveal(self.imp().pointer_speed.upcast_ref());
    }

    /// Open the row and lead the user to the place where files can be dropped or chosen.
    pub fn reveal_send_files(&self) {
        self.reveal(self.imp().send_files_row.upcast_ref());
    }

    fn reveal(&self, part: &gtk::Widget) {
        const HIGHLIGHTED: &str = "revealed";
        self.set_expanded(true);
        part.add_css_class(HIGHLIGHTED);
        // Moving the focus scrolls there, but only once the row has opened.
        glib::timeout_add_local_once(
            std::time::Duration::from_millis(300),
            glib::clone!(
                #[weak]
                part,
                move || {
                    part.child_focus(gtk::DirectionType::TabForward);
                }
            ),
        );
        glib::timeout_add_local_once(
            std::time::Duration::from_secs(3),
            glib::clone!(
                #[weak]
                part,
                move || part.remove_css_class(HIGHLIGHTED)
            ),
        );
    }

    /// Show whether there is a connection for the clipboard and files.
    pub fn set_connection_state(&self, connected: bool) {
        self.imp().set_connection_state(connected);
        self.refresh_version_status();
    }

    /// Call it before [`Self::set_controllable_state`], which shows both.
    pub fn set_game_mode(&self, game_mode: bool) {
        self.imp().game_mode.set(game_mode);
    }

    /// Show whether the computer accepts keyboard and mouse input. It may be connected and
    /// still not accept any, for example while it is asleep.
    pub fn set_controllable_state(&self, controllable: Option<bool>) {
        self.imp().set_controllable_state(controllable);
        self.refresh_version_status();
    }

    /// Whether the computer said it accepts input, or `None` if it has not answered yet.
    pub fn controllable(&self) -> Option<bool> {
        self.imp().controllable.get()
    }

    /// Write under the name what state the computer is in and what to do about it, and say
    /// so if it runs a different version.
    pub fn refresh_version_status(&self) {
        let imp = self.imp();
        let (word, detail) = status_text(
            imp.connected.get(),
            imp.controllable.get(),
            imp.game_mode.get(),
        );
        let note = version_note(imp.client().peer_commit(), crate::local_commit());
        if note.is_some() {
            self.add_css_class("peer-mismatch");
        } else {
            self.remove_css_class("peer-mismatch");
        }
        let mut markup = format!("<b>{word}</b> · {}", glib::markup_escape_text(detail));
        if let Some(note) = note {
            markup.push_str(&format!("\n{}", glib::markup_escape_text(&note)));
        }
        self.set_subtitle(&markup);
    }
}

/// The bold word and the sentence after it. `controllable` is whether the other computer
/// said it can replay input, which is `None` until it has answered.
pub(crate) fn status_text(
    connected: bool,
    controllable: Option<bool>,
    game_mode: bool,
) -> (&'static str, &'static str) {
    match (connected, controllable) {
        (false, _) => (
            "Offline",
            "Not reachable. Check that Mousehole is open there, that both computers authorized \
             each other, and that they are on the same network.",
        ),
        (true, Some(true)) => ("Ready", "You can control this computer."),
        (true, Some(false)) if game_mode => (
            "In game mode",
            "It cannot be controlled until game mode is turned off there.",
        ),
        (true, Some(false)) => (
            "Connected, but it will not take input",
            "It may be asleep, or Mousehole may lack permission there. On a Mac, turn on \
             Mousehole under Privacy & Security > Accessibility. If it is already on, it belongs \
             to an older build: remove it with the minus button and add Mousehole again.",
        ),
        (true, None) => (
            "Connected",
            "Not tried yet. Move the mouse to the screen edge to start controlling it.",
        ),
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
    fn status_names_what_is_missing() {
        assert_eq!(status_text(false, Some(true), false).0, "Offline");
        assert_eq!(status_text(true, Some(true), false).0, "Ready");
        assert!(
            status_text(true, Some(false), false)
                .1
                .contains("Accessibility")
        );
        assert_eq!(status_text(true, None, false).0, "Connected");
        assert_eq!(status_text(true, Some(false), true).0, "In game mode");
    }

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
