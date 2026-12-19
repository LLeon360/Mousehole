mod imp;

use adw::prelude::*;
use gtk::glib::{self, Object};

use super::KeyObject;

glib::wrapper! {
    pub struct KeyRow(ObjectSubclass<imp::KeyRow>)
    @extends gtk::ListBoxRow, gtk::Widget, adw::PreferencesRow, adw::ActionRow,
    @implements gtk::Accessible, gtk::Actionable, gtk::Buildable, gtk::ConstraintTarget;
}

impl KeyRow {
    pub fn new(key: &KeyObject) -> Self {
        let row: Self = Object::builder().build();
        row.set_title(&glib::markup_escape_text(&key.description()));
        row.set_subtitle(&key.fingerprint());
        row
    }
}
