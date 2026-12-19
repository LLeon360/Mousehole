mod imp;

use adw::subclass::prelude::*;
use gtk::glib::{self, Object};

use crate::layout::LayoutClient;

glib::wrapper! {
    pub struct LayoutGrid(ObjectSubclass<imp::LayoutGrid>)
    @extends adw::Bin, gtk::Widget,
    @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LayoutGrid {
    pub fn new() -> Self {
        Object::builder().build()
    }

    /// Show `clients` instead of the ones shown before.
    pub fn set_clients(&self, clients: &[LayoutClient]) {
        self.imp().set_clients(clients);
    }
}
