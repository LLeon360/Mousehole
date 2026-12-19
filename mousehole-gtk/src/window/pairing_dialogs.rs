//! Dialogs for authorizing another computer, by pairing code or by fingerprint.

use std::net::{IpAddr, SocketAddr};

use super::Window;
use crate::{
    authorization_window::AuthorizationWindow, fingerprint_window::FingerprintWindow, pairing,
};
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{
    glib::{self, closure_local},
    prelude::*,
};
use mousehole_ipc::{FrontendRequest, sas::sas_code};

impl Window {
    /// A computer we have not authorized tried to connect. Offers to authorize it
    /// after comparing the code it shows, or its fingerprint.
    pub(crate) fn request_authorization(&self, fingerprint: &str) {
        let Some(genuine) = self.pairing_code(fingerprint) else {
            self.request_authorization_manual(fingerprint);
            return;
        };
        let title = "Connection request";
        if self.is_dialog_open(title, fingerprint) {
            return;
        }
        let name = self.computer_name(fingerprint);

        let dialog = self.open_dialog(title, fingerprint);
        dialog.heading(&format!("\u{201c}{name}\u{201d} wants to connect"));
        dialog.body(
            "If that computer is showing a 6-digit code, select the same code here. \
             If none match, this request is not from that computer. If it shows no \
             code, compare fingerprints instead.",
        );

        for code in pairing::candidate_codes(&genuine) {
            let matches = code == genuine;
            let (name, fingerprint) = (name.clone(), fingerprint.to_owned());
            let button = dialog.button(&pairing::display_code(&code), move |window| {
                if matches {
                    window.authorize(name.clone(), fingerprint.clone());
                    window.show_toast(&format!("Paired with {name}"));
                } else {
                    window.show_toast("The codes did not match, so nothing was authorized");
                }
            });
            button.add_css_class("pill");
            button.add_css_class("title-2");
        }
        let none = dialog.button("None of these match", |window| {
            window.show_toast("Nothing was authorized");
        });
        none.add_css_class("pill");
        none.add_css_class("destructive-action");
        dialog.fingerprint_button(fingerprint);
        dialog.window.present();
    }

    /// Explain that we did not connect to a client because its certificate is not
    /// authorized, and offer to authorize it.
    pub(crate) fn show_peer_not_authorized(
        &self,
        name: String,
        fingerprint: String,
        addr: SocketAddr,
    ) {
        let dialog = self.open_dialog("Computer not authorized", &fingerprint);
        dialog.heading(&format!("Not connected to \u{201c}{name}\u{201d}"));
        dialog.body(&format!(
            "You have not authorized the computer answering at {}, so no keyboard or \
             mouse input was sent to it. Pair with it if it is the one you mean. Each \
             computer has to authorize the other.",
            addr.ip()
        ));
        dialog.body(
            "If you have controlled this computer before, its certificate has changed, \
             or another computer has taken its address.",
        );
        let pair = dialog.button("Pair with a code", {
            let (name, fingerprint) = (name.clone(), fingerprint.clone());
            move |window| {
                let authorize = FrontendRequest::AuthorizeKey(name.clone(), fingerprint.clone());
                window.show_pairing_code(
                    &name,
                    &fingerprint,
                    vec![addr.ip()],
                    addr.port(),
                    authorize,
                );
            }
        });
        pair.add_css_class("pill");
        pair.add_css_class("suggested-action");
        dialog.fingerprint_button(&fingerprint);
        dialog.button("Not now", |_| {}).add_css_class("flat");
        dialog.window.present();
    }

    /// Pair with a computer found on the network and add it as a client.
    pub(super) fn start_pairing(
        &self,
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    ) {
        let add = FrontendRequest::AddDiscovered {
            name: name.clone(),
            fingerprint: fingerprint.clone(),
            addrs: addrs.clone(),
            port,
        };
        self.show_pairing_code(&name, &fingerprint, addrs, port, add);
    }

    /// Show the code to select on the other computer, and contact that computer so
    /// that it asks for it. `on_confirm` is sent once the user says the codes match.
    fn show_pairing_code(
        &self,
        name: &str,
        fingerprint: &str,
        addrs: Vec<IpAddr>,
        port: u16,
        on_confirm: FrontendRequest,
    ) {
        let Some(code) = self.pairing_code(fingerprint) else {
            self.show_toast("Still starting up, try again in a moment");
            return;
        };
        self.request(FrontendRequest::InitiatePairing {
            fingerprint: fingerprint.to_owned(),
            addrs,
            port,
        });

        let dialog = self.open_dialog("Pair", fingerprint);
        dialog.heading(&format!("Pair with \u{201c}{name}\u{201d}"));
        dialog.body("Mousehole on that computer asks for a code. Select this one there:");
        let code_label = gtk::Label::new(Some(&pairing::display_code(&code)));
        code_label.add_css_class("title-1");
        code_label.set_margin_top(6);
        code_label.set_margin_bottom(6);
        dialog.content.append(&code_label);
        dialog.body(
            "Confirm here once you have selected it. If that computer does not ask, it \
             has probably authorized this one already: compare fingerprints instead.",
        );
        let confirm = dialog.button("Confirm", {
            let fingerprint = fingerprint.to_owned();
            move |window| {
                window.request(on_confirm.clone());
                window.remove_discovered_peer(&fingerprint);
            }
        });
        confirm.add_css_class("pill");
        confirm.add_css_class("suggested-action");
        dialog.fingerprint_button(fingerprint);
        dialog.button("Cancel", |_| {}).add_css_class("flat");
        dialog.window.present();
    }

    /// The code for pairing with `fingerprint`, or `None` before the daemon has told
    /// us our own fingerprint.
    fn pairing_code(&self, fingerprint: &str) -> Option<String> {
        let own = self.imp().own_fingerprint.borrow();
        (!own.is_empty()).then(|| sas_code(&own, fingerprint))
    }

    fn is_dialog_open(&self, title: &str, fingerprint: &str) -> bool {
        self.imp()
            .pairing_window
            .borrow()
            .as_ref()
            .is_some_and(|(w, fp)| fp == fingerprint && w.title().as_deref() == Some(title))
    }

    /// Open an empty dialog about `fingerprint`, replacing the one already open.
    fn open_dialog(&self, title: &str, fingerprint: &str) -> Dialog {
        let previous = self.imp().pairing_window.take();
        if let Some((window, _)) = previous {
            window.close();
        }
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();
        let window = gtk::Window::builder()
            .title(title)
            .modal(true)
            .resizable(false)
            .default_width(360)
            .transient_for(self)
            .child(&content)
            .build();
        self.imp()
            .pairing_window
            .replace(Some((window.clone(), fingerprint.to_owned())));
        window.connect_close_request(clone!(
            #[weak(rename_to = parent)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |w| {
                let mut slot = parent.imp().pairing_window.borrow_mut();
                if slot.as_ref().is_some_and(|(open, _)| open == w) {
                    slot.take();
                }
                glib::Propagation::Proceed
            }
        ));
        Dialog {
            parent: self.clone(),
            window,
            content,
        }
    }

    /// Let the user authorize a computer by fingerprint: the given one, or one to paste.
    pub(super) fn open_fingerprint_dialog(&self, fingerprint: Option<String>) {
        let window = FingerprintWindow::new(fingerprint);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: FingerprintWindow, name: String, fingerprint: String| {
                    parent.authorize(name, fingerprint);
                    w.close();
                }
            ),
        );
        window.present();
    }

    fn request_authorization_manual(&self, fingerprint: &str) {
        if let Some(w) = self.imp().authorization_window.take() {
            w.close();
        }
        let window = AuthorizationWindow::new(fingerprint);
        window.set_transient_for(Some(self));
        window.connect_closure(
            "confirm-clicked",
            false,
            closure_local!(
                #[strong(rename_to = parent)]
                self,
                move |w: AuthorizationWindow, fp: String| {
                    w.close();
                    parent.open_fingerprint_dialog(Some(fp));
                }
            ),
        );
        window.connect_closure(
            "cancel-clicked",
            false,
            closure_local!(move |w: AuthorizationWindow| {
                w.close();
            }),
        );
        window.present();
        self.imp().authorization_window.replace(Some(window));
    }
}

struct Dialog {
    parent: Window,
    window: gtk::Window,
    content: gtk::Box,
}

impl Dialog {
    fn heading(&self, text: &str) {
        self.body(text).add_css_class("title-3");
    }

    fn body(&self, text: &str) -> gtk::Label {
        let label = gtk::Label::builder()
            .label(text)
            .wrap(true)
            .xalign(0.0)
            .build();
        self.content.append(&label);
        label
    }

    /// Add a button that closes the dialog and then runs `action`.
    fn button(&self, label: &str, action: impl Fn(&Window) + 'static) -> gtk::Button {
        let button = gtk::Button::with_label(label);
        button.connect_clicked(clone!(
            #[weak(rename_to = parent)]
            self.parent,
            #[weak(rename_to = dialog)]
            self.window,
            move |_| {
                dialog.close();
                action(&parent);
            }
        ));
        self.content.append(&button);
        button
    }

    fn fingerprint_button(&self, fingerprint: &str) {
        let fingerprint = fingerprint.to_owned();
        self.button("Compare fingerprints", move |window| {
            window.open_fingerprint_dialog(Some(fingerprint.clone()));
        })
        .add_css_class("flat");
    }
}
