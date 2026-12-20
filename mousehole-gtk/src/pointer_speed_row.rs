//! A row with a slider and a number field for the pointer speed of one computer.

mod imp;

pub(crate) use imp::is_noticeable;

use adw::subclass::prelude::*;
use gtk::glib;

glib::wrapper! {
    /// Shows the speed that the daemon reports. Emits `speed-chosen` with the percentage when the
    /// user has chosen another one.
    pub struct PointerSpeedRow(ObjectSubclass<imp::PointerSpeedRow>)
    @extends adw::PreferencesRow, gtk::ListBoxRow, gtk::Widget,
    @implements gtk::Accessible, gtk::Actionable, gtk::Buildable, gtk::ConstraintTarget;
}

impl PointerSpeedRow {
    /// Show the speed in use, unless the user is about to change it.
    pub fn show_speed(&self, percent: u16) {
        let imp = self.imp();
        if !imp.is_being_edited() {
            imp.show(percent);
        }
    }

    /// Offer a speed that was estimated, or none. It is only used if the user presses the button.
    pub fn show_suggestion(&self, percent: Option<u16>) {
        self.imp().set_suggestion(percent);
    }
}
