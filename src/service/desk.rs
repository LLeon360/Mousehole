//! Which computer is where, and the shared desk map: moving computers on it, and keeping it the
//! same on all computers.
//!
//! The daemon works with slots relative to this computer. With a shared map they are derived from
//! it, and everything that a user sees or enters is shifted by [`Desk::own_place`]. Every computer
//! passes on the places that are news to it, so that the computers agree on the whole map, also
//! about ones they have no connection to.
//!
//! [`Desk::own_place`]: crate::desk::Desk::own_place

use super::Service;
use crate::{capture::CaptureType, desk::possible_moves};
use mousehole_ipc::{ClientHandle, FrontendEvent, Slot};
use mousehole_share::DataMsg;

/// A computer in the arrangement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Computer {
    This,
    Client(ClientHandle),
}

impl Service {
    /// The computer in a slot of the arrangement as the user sees it: the shared desk map if
    /// that is on, and relative to this computer otherwise.
    pub(super) fn computer_at(&self, slot: Slot) -> Option<Computer> {
        let relative = slot - self.desk.own_place();
        if relative == Slot::MIDDLE {
            Some(Computer::This)
        } else {
            self.client_manager
                .client_at(relative)
                .map(Computer::Client)
        }
    }

    /// Tell everything that depends on where computers are. A change of this computer's place
    /// or of the map's mode changes what the shortcuts for places do, even if no client moved.
    pub(super) fn notify_desk(&mut self) {
        self.update_shortcuts();
        self.notify_frontend(FrontendEvent::Shortcuts(self.config.shortcuts()));
        self.notify_frontend(FrontendEvent::DeskMap {
            shared: self.desk.shared(),
            this_computer: self.desk.own_place(),
        });
    }

    pub(super) fn set_shared_desk_map(&mut self, shared: bool) {
        if self.desk.shared() == shared {
            return self.notify_desk();
        }
        log::info!("shared desk map: {shared}");
        let clients = self.client_slots();
        self.desk.set_shared(shared, &clients);
        for fingerprint in self.share_peers.keys().cloned().collect::<Vec<_>>() {
            self.send_desk(&fingerprint);
        }
        self.apply_desk();
        self.save_config();
        self.notify_desk();
    }

    /// The user put a computer into a slot, given as the arrangement shows it.
    pub(super) fn place_computer(&mut self, computer: Computer, slot: Slot) {
        let own = self.desk.own_place();
        if !self.desk.shared() {
            if let Computer::Client(handle) = computer {
                self.place_client(handle, slot);
            }
            return;
        }
        if !slot.is_valid() {
            return;
        }
        // all clients are on the map before this computer moves, or they would move along
        self.fill_desk();
        let old = match computer {
            Computer::This => own,
            Computer::Client(handle) => match self.client_manager.get_slot(handle) {
                Some(relative) => own + relative,
                None => return,
            },
        };
        if old == slot {
            return;
        }
        let Some(fingerprint) = self.fingerprint_of(computer) else {
            // a computer added by hand that has not connected yet: only this computer knows it
            if let Computer::Client(handle) = computer {
                self.place_client(handle, slot - own);
            }
            return;
        };
        // The computer that was there takes the old place, so that a move never turns one off.
        // It can be one that only the map knows, such as a client of another computer.
        let occupant = self
            .computer_at(slot)
            .and_then(|c| self.fingerprint_of(c))
            .or_else(|| {
                let there = self.desk.places().find(|(_, place)| place.value == slot);
                there.map(|(computer, _)| computer.clone())
            });
        let mut changed = vec![fingerprint.clone()];
        self.desk.choose(&fingerprint, slot);
        if let Some(other) = occupant.filter(|other| *other != fingerprint) {
            self.desk.choose(&other, old);
            changed.push(other);
        }
        self.publish_places(&changed, None);
        let moved = self.apply_desk();
        // for builds that only know the positions between two computers
        for handle in moved {
            self.send_position_claim(handle);
        }
        self.save_config();
        self.notify_desk();
    }

    /// The user moved computers by editing the configuration file, which is a choice like one
    /// made in the window. `previous` is what [`Self::client_slots`] returned before the edit.
    pub(super) fn note_edited_places(&mut self, previous: &[(String, Slot)]) {
        if !self.desk.shared() {
            return;
        }
        let own = self.desk.own_place();
        let mut changed = vec![];
        for (computer, slot) in self.client_slots() {
            let edited = previous
                .iter()
                .any(|(c, old)| *c == computer && *old != slot);
            if edited {
                self.desk.choose(&computer, own + slot);
                changed.push(computer);
            }
        }
        self.publish_places(&changed, None);
    }

    /// Move a client relative to this computer, without the shared map.
    fn place_client(&mut self, handle: ClientHandle, slot: Slot) {
        if slot != Slot::MIDDLE && slot.is_valid() && self.update_pos(handle, slot) {
            self.save_config();
        }
    }

    /// A peer said whether the desk map is shared.
    pub(super) fn apply_desk_mode(&mut self, from: &str, shared: bool, changed_at: u64) {
        let was_shared = self.desk.shared();
        if !self.desk.receive_mode(shared, changed_at) {
            return;
        }
        if was_shared != shared {
            log::info!("{from} turned the shared desk map {}", on_off(shared));
        }
        for peer in self.share_peers.keys().filter(|p| *p != from) {
            self.share
                .send_layout(peer.clone(), DataMsg::DeskMode { shared, changed_at });
        }
        self.fill_desk();
        self.apply_desk();
        self.save_config();
        self.notify_desk();
    }

    /// A peer sent the place of a computer on the shared map.
    pub(super) fn apply_desk_place(
        &mut self,
        from: &str,
        computer: String,
        slot: Slot,
        changed_at: u64,
    ) {
        if !self.desk.receive(computer.clone(), slot, changed_at) {
            return;
        }
        self.publish_places(&[computer], Some(from));
        self.fill_desk();
        self.apply_desk();
        self.save_config();
        self.notify_desk();
    }

    /// Note on the shared map what a peer chose for itself with a position claim, which is all
    /// that a build without the map sends.
    pub(super) fn record_claim(&mut self, fingerprint: &str, relative: Slot, changed_at: u64) {
        if !self.desk.shared() {
            return;
        }
        let slot = self.desk.own_place() + relative;
        if self.desk.receive(fingerprint.to_owned(), slot, changed_at) {
            self.publish_places(&[fingerprint.to_owned()], None);
        }
    }

    /// Everything this computer knows about the arrangement of all of them, for a peer.
    pub(super) fn send_desk(&self, peer: &str) {
        let mode = self.desk.mode;
        // nobody has ever used the map
        if mode.changed_at == 0 {
            return;
        }
        self.share.send_layout(
            peer.to_owned(),
            DataMsg::DeskMode {
                shared: mode.value,
                changed_at: mode.changed_at,
            },
        );
        for (computer, place) in self.desk.places() {
            let msg = place_msg(computer, place.value, place.changed_at);
            self.share.send_layout(peer.to_owned(), msg);
        }
    }

    fn publish_places(&self, computers: &[String], except: Option<&str>) {
        for computer in computers {
            let Some(place) = self.desk.place(computer) else {
                continue;
            };
            for peer in self.share_peers.keys() {
                if except != Some(peer.as_str()) {
                    let msg = place_msg(computer, place.value, place.changed_at);
                    self.share.send_layout(peer.clone(), msg);
                }
            }
        }
    }

    /// Needed after a computer may have become known by its fingerprint.
    pub(super) fn refresh_desk(&mut self) {
        if !self.desk.shared() {
            return;
        }
        // Turned on in the file before the start, so that nothing has been put on the map yet.
        let unplaced = self.desk.mode.changed_at == 0;
        if unplaced {
            let clients = self.client_slots();
            self.desk.set_shared(true, &clients);
        }
        let guessed = self.fill_desk();
        let moved = self.apply_desk();
        if unplaced || guessed || !moved.is_empty() {
            self.save_config();
            self.notify_desk();
        }
    }

    fn fill_desk(&mut self) -> bool {
        let added = self.desk.guess(&self.client_slots());
        self.publish_places(&added, None);
        !added.is_empty()
    }

    /// Move the clients to where the shared map puts them. Returns the ones that were moved.
    fn apply_desk(&mut self) -> Vec<ClientHandle> {
        let mut current = vec![];
        let mut wanted = vec![];
        for handle in self.client_manager.registered_clients() {
            let Some((_, state)) = self.client_manager.get_state(handle) else {
                continue;
            };
            let Some(slot) = self.client_manager.get_slot(handle) else {
                continue;
            };
            current.push((handle, slot, state.active));
            let fingerprint = self.fingerprint_of(Computer::Client(handle));
            if let Some(place) = fingerprint.and_then(|fp| self.desk.relative(&fp)) {
                wanted.push((handle, place));
            }
        }
        let moves = possible_moves(&current, &wanted);
        let active: Vec<_> = moves
            .iter()
            .map(|&(handle, _)| handle)
            .filter(|&h| current.iter().any(|&(c, _, active)| c == h && active))
            .collect();
        // all captures are removed before any is added, so that computers can change places
        for &handle in &active {
            self.capture.destroy(handle);
        }
        for &(handle, slot) in &moves {
            self.client_manager.set_slot(handle, slot);
        }
        // Only for places that were taken over. A move that could not be made must not make the
        // old place look like the newer choice.
        for &(handle, place) in &wanted {
            if self.client_manager.get_slot(handle) == Some(place.value) {
                self.client_manager
                    .set_pos_changed_at(handle, place.changed_at);
            }
        }
        for &handle in &active {
            if let Some(slot) = self.client_manager.get_slot(handle) {
                self.capture.create(handle, slot, CaptureType::Default);
            }
        }
        if !moves.is_empty() {
            self.update_shortcuts();
        }
        for &(handle, _) in &moves {
            self.broadcast_client(handle);
        }
        moves.into_iter().map(|(handle, _)| handle).collect()
    }

    fn fingerprint_of(&self, computer: Computer) -> Option<String> {
        match computer {
            Computer::This => Some(self.public_key_fingerprint.clone()),
            Computer::Client(handle) => self
                .client_manager
                .fingerprint(handle)
                .or_else(|| self.share_peer(handle)),
        }
    }

    /// The fingerprints and slots of the clients that are known by their certificate.
    pub(super) fn client_slots(&self) -> Vec<(String, Slot)> {
        self.client_manager
            .registered_clients()
            .into_iter()
            .filter_map(|handle| {
                Some((
                    self.fingerprint_of(Computer::Client(handle))?,
                    self.client_manager.get_slot(handle)?,
                ))
            })
            .collect()
    }
}

fn place_msg(computer: &str, slot: Slot, changed_at: u64) -> DataMsg {
    DataMsg::DeskPlace {
        computer: computer.to_owned(),
        x: slot.x,
        y: slot.y,
        changed_at,
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}
