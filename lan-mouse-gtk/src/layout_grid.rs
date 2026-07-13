mod imp;

use adw::subclass::prelude::*;
use gtk::glib::{self, Object};

use crate::layout::LayoutClient;

glib::wrapper! {
    pub struct LayoutGrid(ObjectSubclass<imp::LayoutGrid>)
    @extends adw::Bin, gtk::Widget,
    @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for LayoutGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutGrid {
    pub fn new() -> Self {
        Object::builder().build()
    }

    /// Replace the shown chips so they reflect `clients`. Cheap enough to call
    /// on every client add/remove/position change (including reciprocal
    /// updates arriving from a peer); the grid simply rebuilds from the
    /// authoritative list.
    pub fn set_clients(&self, clients: &[LayoutClient]) {
        self.imp().set_clients(clients);
    }
}
