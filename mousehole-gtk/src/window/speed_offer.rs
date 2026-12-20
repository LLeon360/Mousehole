//! Offering a pointer speed for a computer for which the user has not chosen one yet.
//!
//! The same offer is in the settings of that computer, but those are folded away, and a new user
//! only notices that the pointer is too slow or too fast there. The speed is never changed without
//! the user asking for it.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib;

use mousehole_ipc::{ClientConfig, ClientHandle, ClientState, FrontendRequest};

use super::Window;
use crate::pointer_speed_row::is_noticeable;

#[derive(Debug, Default, Clone, Copy)]
pub struct ClientSpeed {
    current: u16,
    /// The user has already chosen a speed, or closed the offer.
    settled: bool,
    suggested: Option<u16>,
}

impl ClientSpeed {
    fn offer(&self) -> Option<u16> {
        self.suggested
            .filter(|s| !self.settled && is_noticeable(*s, self.current))
    }
}

impl Window {
    pub(super) fn note_chosen_speed(&self, handle: ClientHandle, client: &ClientConfig) {
        let mut speeds = self.imp().speeds.borrow_mut();
        let speed = speeds.entry(handle).or_default();
        speed.current = client.pointer_speed;
        speed.settled |= client.pointer_speed_changed_at != 0;
        drop(speeds);
        self.refresh_speed_offer();
    }

    pub(super) fn note_suggested_speed(&self, handle: ClientHandle, state: &ClientState) {
        let mut speeds = self.imp().speeds.borrow_mut();
        speeds.entry(handle).or_default().suggested = state.suggested_pointer_speed;
        drop(speeds);
        self.refresh_speed_offer();
    }

    pub(super) fn forget_speed(&self, handle: ClientHandle) {
        self.imp().speeds.borrow_mut().remove(&handle);
        self.refresh_speed_offer();
    }

    /// The first computer with an offer, and the offered speed.
    fn speed_offer(&self) -> Option<(ClientHandle, u16)> {
        let speeds = self.imp().speeds.borrow();
        speeds
            .iter()
            .find_map(|(&handle, speed)| Some((handle, speed.offer()?)))
    }

    fn refresh_speed_offer(&self) {
        let imp = self.imp();
        let offer = self.speed_offer();
        if let Some((handle, percent)) = offer {
            let name = self
                .client_by_handle(handle)
                .and_then(|client| client.display_name())
                .unwrap_or_else(|| "the other computer".to_string());
            let name = glib::markup_escape_text(&name);
            imp.speed_offer_row
                .set_title(&format!("Pointer speed on {name}"));
            imp.speed_offer_row.set_subtitle(&format!(
                "At {percent}%, the pointer should move about as far there as it does here. This is \
                 an estimate from the sizes of both screens."
            ));
            imp.speed_offer_button.set_label(&format!("Use {percent}%"));
        }
        imp.speed_offer_group.set_visible(offer.is_some());
    }

    pub(super) fn accept_speed_offer(&self) {
        if let Some((handle, percent)) = self.speed_offer() {
            self.request(FrontendRequest::SetPointerSpeed(Some(handle), percent));
        }
    }

    pub(super) fn adjust_offered_speed(&self) {
        if let Some(row) = self.speed_offer().and_then(|(h, _)| self.row_by_handle(h)) {
            row.reveal_pointer_speed();
        }
    }

    /// Until Mousehole is started again. The offer also stays in the settings of the computer.
    pub(super) fn dismiss_speed_offer(&self) {
        if let Some((handle, _)) = self.speed_offer() {
            if let Some(speed) = self.imp().speeds.borrow_mut().get_mut(&handle) {
                speed.settled = true;
            }
        }
        self.refresh_speed_offer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_speed_is_offered_until_the_user_has_chosen_one() {
        let new = ClientSpeed {
            current: 100,
            settled: false,
            suggested: Some(155),
        };
        assert_eq!(new.offer(), Some(155));
        let settled = ClientSpeed {
            settled: true,
            ..new
        };
        assert_eq!(settled.offer(), None);
        let fits = ClientSpeed {
            current: 155,
            ..new
        };
        assert_eq!(fits.offer(), None);
        let unknown = ClientSpeed {
            suggested: None,
            ..new
        };
        assert_eq!(unknown.offer(), None);
    }
}
