//! The window with the version, which bug reports ask for.

use adw::prelude::*;
use glib::clone;
use gtk::{gio, glib};

use super::Window;

impl Window {
    pub(super) fn setup_about_action(&self) {
        let action = gio::SimpleAction::new("about", None);
        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.about_window().present()
        ));
        self.add_action(&action);
    }

    fn about_window(&self) -> adw::AboutWindow {
        // the same form as `mousehole --version`
        let version = match crate::local_commit() {
            Some(commit) => format!("{} ({commit})", env!("CARGO_PKG_VERSION")),
            None => env!("CARGO_PKG_VERSION").to_string(),
        };
        adw::AboutWindow::builder()
            .transient_for(self)
            .modal(true)
            .application_name("Mousehole")
            .application_icon("dev.leonliu.Mousehole")
            .version(version)
            .website(env!("CARGO_PKG_REPOSITORY"))
            .build()
    }
}
