mod imp;

use adw::subclass::prelude::*;
use gtk::{
    glib::{self, Object},
    prelude::*,
};

use crate::layout::Arrangement;

glib::wrapper! {
    pub struct LayoutGrid(ObjectSubclass<imp::LayoutGrid>)
    @extends adw::Bin, gtk::Widget,
    @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LayoutGrid {
    pub fn new() -> Self {
        Object::builder().build()
    }

    pub fn set_arrangement(&self, arrangement: Arrangement) {
        self.imp().set_arrangement(arrangement);
    }

    /// Show the shortcut that leads to this computer, or none.
    pub fn set_own_shortcut(&self, shortcut: Option<&str>) {
        let label = &self.imp().own_shortcut;
        label.set_visible(shortcut.is_some());
        label.set_label(shortcut.unwrap_or_default());
    }
}
