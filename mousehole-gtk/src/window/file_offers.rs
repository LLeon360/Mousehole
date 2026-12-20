//! Asking whether to accept files (`accept_files = "prompt"` in the config).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{gio, glib};

use mousehole_ipc::{FileOfferExpiredReason, FrontendRequest};

use super::{Window, wrapping_toast};
use crate::file_actions::{file_count, human_bytes};

/// Numbers the Accept actions, because each prompt needs its own action name.
static NEXT_ACTION: AtomicU64 = AtomicU64::new(0);

impl Window {
    /// Ask whether to accept files that the daemon is holding. Closing the prompt
    /// without accepting declines them.
    pub(super) fn prompt_incoming_files(
        &self,
        fingerprint: String,
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    ) {
        let names = match files.as_slice() {
            [] => String::new(),
            [only] => format!(" {only}"),
            [first, rest @ ..] => format!(" {first} and {} more", rest.len()),
        };
        let toast = wrapping_toast(&format!(
            "Accept {} ({}) from {}?{names}",
            file_count(files.len()),
            human_bytes(total_bytes),
            self.computer_name(&fingerprint),
        ));
        // The daemon declines after a while and then sends `FileOfferExpired`.
        toast.set_timeout(0);
        toast.set_button_label(Some("Accept"));
        // A second question waits for the answer to the first one. If it took its place, a click
        // on "Accept" could land on the wrong one.
        if self.imp().file_offer_toasts.borrow().is_empty() {
            toast.set_priority(adw::ToastPriority::High);
        }

        let action_id = NEXT_ACTION.fetch_add(1, Ordering::Relaxed);
        let action_name = format!("accept-files-{action_id}");
        let action = gio::SimpleAction::new(&action_name, None);
        toast.set_action_name(Some(&format!("win.{action_name}")));

        // Accepting also dismisses the toast, and that must not decline the files.
        let accepted = Rc::new(Cell::new(false));
        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            accepted,
            #[strong]
            fingerprint,
            move |_, _| {
                accepted.set(true);
                window.answer_file_offer(&fingerprint, batch, true);
            }
        ));
        self.add_action(&action);

        toast.connect_dismissed(clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            fingerprint,
            move |_| {
                // The daemon ignores the answer to an offer that has expired.
                if !accepted.get() {
                    window.answer_file_offer(&fingerprint, batch, false);
                }
                window
                    .imp()
                    .file_offer_toasts
                    .borrow_mut()
                    .remove(&(fingerprint.clone(), batch));
                window.remove_action(&action_name);
            }
        ));
        self.imp()
            .file_offer_toasts
            .borrow_mut()
            .insert((fingerprint, batch), toast.clone());
        self.add_toast(toast);
    }

    fn answer_file_offer(&self, fingerprint: &str, batch: u64, accept: bool) {
        self.request(FrontendRequest::RespondToFileOffer {
            fingerprint: fingerprint.to_owned(),
            batch,
            accept,
        });
    }

    /// Remove the prompt for files that can no longer be accepted, and say why. Does
    /// nothing if it was already answered.
    pub(super) fn dismiss_file_offer(
        &self,
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    ) {
        let name = self.computer_name(&fingerprint);
        // Let go of the map before `dismiss`, whose handler above borrows it again.
        let toast = self
            .imp()
            .file_offer_toasts
            .borrow_mut()
            .remove(&(fingerprint, batch));
        if let Some(toast) = toast {
            toast.dismiss();
            self.show_toast(&offer_expired_message(&name, reason));
        }
    }
}

fn offer_expired_message(name: &str, reason: FileOfferExpiredReason) -> String {
    match reason {
        FileOfferExpiredReason::TimedOut => {
            format!("The files from {name} were declined because nobody answered in time")
        }
        FileOfferExpiredReason::PeerDisconnected => {
            format!("The files from {name} were discarded because it disconnected")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_offer_names_sender_and_reason() {
        let timed_out = offer_expired_message("laptop", FileOfferExpiredReason::TimedOut);
        assert!(timed_out.contains("laptop") && timed_out.contains("in time"));

        let gone = offer_expired_message("laptop", FileOfferExpiredReason::PeerDisconnected);
        assert!(gone.contains("laptop") && gone.contains("disconnected"));
    }
}
