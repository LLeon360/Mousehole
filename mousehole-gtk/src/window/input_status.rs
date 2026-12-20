//! The warning shown while input capture or input emulation is not running.

use adw::prelude::*;
use adw::subclass::prelude::*;

use mousehole_ipc::FrontendRequest;

use super::Window;

impl Window {
    pub(super) fn set_capture(&self, active: bool) {
        self.imp().capture_active.set(active);
        self.update_input_status();
    }

    pub(super) fn set_emulation(&self, active: bool) {
        self.imp().emulation_active.set(active);
        self.update_input_status();
    }

    pub(super) fn request_capture(&self) {
        self.request(FrontendRequest::EnableCapture);
    }

    pub(super) fn request_emulation(&self) {
        self.request(FrontendRequest::EnableEmulation);
    }

    #[cfg(not(target_os = "macos"))]
    fn update_input_status(&self) {
        let imp = self.imp();
        let capture = imp.capture_active.get();
        let emulation = imp.emulation_active.get();
        imp.capture_status_row.set_visible(!capture);
        imp.emulation_status_row.set_visible(!emulation);
        imp.capture_emulation_group
            .set_visible(!capture || !emulation);
    }

    /// On macOS the Accessibility permission covers both capture and emulation, so
    /// `capture_status_row` stands for both and the other row stays hidden.
    #[cfg(target_os = "macos")]
    pub(crate) fn update_input_status(&self) {
        let imp = self.imp();
        let anything_off = !imp.capture_active.get() || !imp.emulation_active.get();
        imp.emulation_status_row.set_visible(false);
        imp.capture_status_row.set_visible(anything_off);
        imp.capture_emulation_group.set_visible(anything_off);
        if !anything_off {
            return;
        }

        let row = &imp.capture_status_row;
        let button = &imp.input_capture_button;
        if crate::macos_privacy::accessibility_granted() {
            // The daemon gave up when it started without the permission. Only a new
            // process can use it.
            row.set_title("Relaunch required");
            row.set_subtitle(
                "The Accessibility permission is granted. Relaunch Mousehole to start using it.",
            );
            set_button_content_label(button, "Relaunch");
        } else {
            row.set_title("Input capture is off");
            row.set_subtitle(
                "Mousehole needs the Accessibility permission. If it is already switched on in \
                 the system settings, it belongs to an older build: remove it there and add \
                 Mousehole again.",
            );
            set_button_content_label(button, "Grant");
        }
    }
}

/// Change the label inside the button's `AdwButtonContent`. `GtkButton::set_label`
/// would replace the content, and the icon with it.
#[cfg(target_os = "macos")]
fn set_button_content_label(button: &gtk::Button, label: &str) {
    if let Some(content) = button.child().and_downcast::<adw::ButtonContent>() {
        content.set_label(label);
    }
}
