//! The list of authorized computers, identified by certificate fingerprint.

use std::collections::HashMap;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{
    NoSelection, gio,
    glib::{self, closure_local},
};

use mousehole_ipc::{FrontendRequest, parse_fingerprint};

use super::Window;
use crate::{key_object::KeyObject, key_row::KeyRow, pairing::short_fingerprint};

impl Window {
    fn authorized(&self) -> gio::ListStore {
        self.imp()
            .authorized
            .borrow()
            .clone()
            .expect("Could not get authorized")
    }

    pub(super) fn setup_authorized(&self) {
        let store = gio::ListStore::new::<KeyObject>();
        self.imp().authorized.replace(Some(store.clone()));
        self.imp().authorized_list.bind_model(
            Some(&NoSelection::new(Some(store))),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let key = obj.downcast_ref().expect("object of type `KeyObject`");
                    window.create_key_row(key).upcast()
                }
            ),
        )
    }

    fn create_key_row(&self, key: &KeyObject) -> KeyRow {
        let row = KeyRow::new(key);
        let fingerprint = key.fingerprint();
        row.connect_closure(
            "request-delete",
            false,
            closure_local!(
                #[weak(rename_to = window)]
                self,
                move |_: KeyRow| {
                    window.request(FrontendRequest::RemoveAuthorizedKey(fingerprint.clone()));
                }
            ),
        );
        row
    }

    /// Show the authorized computers, given as a map from fingerprint to name.
    pub(super) fn set_authorized_keys(&self, names: HashMap<String, String>) {
        let mut names: Vec<_> = names.into_iter().collect();
        // The map has a different order every time, which would shuffle the rows.
        names.sort_unstable_by(|(fp_a, a), (fp_b, b)| (a, fp_a).cmp(&(b, fp_b)));

        let authorized = self.authorized();
        authorized.remove_all();
        for (fingerprint, name) in names {
            authorized.append(&KeyObject::new(name, fingerprint));
        }

        // Only while empty, as in `update_client_placeholder`.
        let placeholder = self.imp().authorized_placeholder.get();
        let empty = authorized.n_items() == 0;
        self.imp()
            .authorized_list
            .set_placeholder(empty.then_some(&placeholder));
    }

    pub(super) fn authorize(&self, name: String, fingerprint: String) {
        if parse_fingerprint(&fingerprint)
            .is_some_and(|fp| fp == *self.imp().own_fingerprint.borrow())
        {
            self.show_toast(
                "Nothing was authorized, because that is the fingerprint of this computer. Enter \
                 the one that the other computer shows.",
            );
            return;
        }
        self.request(FrontendRequest::AuthorizeKey(name, fingerprint));
    }

    /// What to call the computer with this fingerprint: the name it was authorized
    /// under, or the one it announces on the network.
    pub(super) fn computer_name(&self, fingerprint: &str) -> String {
        let authorized_as = self
            .authorized()
            .iter::<KeyObject>()
            .flatten()
            .find(|key| key.fingerprint() == fingerprint)
            .map(|key| key.description())
            .filter(|name| !name.is_empty());
        authorized_as
            .or_else(|| {
                let names = self.imp().discovered_names.borrow();
                names.get(fingerprint).cloned()
            })
            .unwrap_or_else(|| format!("Computer {}", short_fingerprint(fingerprint)))
    }

    /// Show this computer's own fingerprint, and keep it for deriving pairing codes.
    pub(super) fn set_own_fingerprint(&self, fingerprint: &str) {
        self.imp().fingerprint_row.set_subtitle(fingerprint);
        self.imp().own_fingerprint.replace(fingerprint.to_owned());
    }
}
