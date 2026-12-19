mod imp;

use gtk::glib::{self, Object};

glib::wrapper! {
    pub struct KeyObject(ObjectSubclass<imp::KeyObject>);
}

impl KeyObject {
    pub fn new(description: String, fingerprint: String) -> Self {
        Object::builder()
            .property("description", description)
            .property("fingerprint", fingerprint)
            .build()
    }
}
