//! The pointer speed of each computer: changing it, and keeping it the same on all computers.
//!
//! Every computer tells the others its own speed, and a computer whose speed was changed elsewhere
//! passes the change on. Only the computer that a speed belongs to passes it on, and only if it is
//! newer than what it had, so a change cannot go around in a circle.

use super::Service;
use crate::synced::{Synced, Tie, supersedes, time_of_choice};
use mousehole_ipc::{ClientHandle, FrontendEvent, POINTER_SPEED_RANGE};
use std::collections::HashSet;

/// A speed in percent, and when it was chosen in milliseconds since the Unix epoch, 0 if never.
pub(super) type TimedSpeed = (u16, u64);

impl Service {
    /// The user chose a pointer speed for a client, or for this computer (`None`).
    pub(super) fn set_pointer_speed(&mut self, handle: Option<ClientHandle>, percent: u16) {
        let percent = clamped(percent);
        match handle {
            Some(handle) => self.choose_client_speed(handle, percent),
            None => self.choose_own_speed(percent),
        }
    }

    fn choose_own_speed(&mut self, percent: u16) {
        let (current, changed_at) = self.own_speed();
        if current == percent {
            // the sender may show another number, for example one out of range
            self.notify_frontend(FrontendEvent::PointerSpeed(current));
            return;
        }
        self.set_own_speed((percent, time_of_choice(changed_at)), None);
    }

    fn choose_client_speed(&mut self, handle: ClientHandle, percent: u16) {
        match self.client_manager.pointer_speed(handle) {
            Some((current, changed_at)) if current != percent => {
                let speed = (percent, time_of_choice(changed_at));
                self.set_client_speed(handle, speed);
                if let Some(fingerprint) = self.share_peer(handle) {
                    self.share
                        .send_pointer_speed(fingerprint.clone(), false, speed.0, speed.1);
                    self.peer_speeds.insert(fingerprint, speed);
                }
            }
            _ => self.broadcast_client(handle),
        }
    }

    /// A peer sent the pointer speed that it knows for itself (`of_sender`) or for this computer.
    pub(super) fn apply_pointer_speed(
        &mut self,
        fingerprint: &str,
        of_sender: bool,
        percent: u16,
        changed_at: u64,
    ) {
        let received = (clamped(percent), changed_at);
        if of_sender {
            self.peer_speeds.insert(fingerprint.to_owned(), received);
            if let Some(handle) = self.client_of_share_peer(fingerprint) {
                self.adopt_peer_speed(handle, received);
            }
        } else if replaces(self.own_speed(), received, false) {
            log::info!("{fingerprint} set the pointer speed of this computer to {percent}%");
            self.set_own_speed(received, Some(fingerprint));
        }
    }

    /// Tell a peer that has just connected which speeds this computer knows.
    pub(super) fn send_pointer_speeds(&mut self, fingerprint: &str) {
        let (percent, changed_at) = self.own_speed();
        self.share
            .send_pointer_speed(fingerprint.to_owned(), true, percent, changed_at);
        let of_peer = self
            .client_of_share_peer(fingerprint)
            .and_then(|handle| self.client_manager.pointer_speed(handle));
        if let Some((percent, changed_at)) = of_peer {
            self.share
                .send_pointer_speed(fingerprint.to_owned(), false, percent, changed_at);
        }
    }

    /// Use the speeds that these clients sent before it was known that they are clients. A peer
    /// can connect before it is added here or before its name has been looked up, and sends its
    /// speed only once.
    pub(super) fn adopt_known_peer_speeds(&mut self, handles: &[ClientHandle]) {
        for &handle in handles {
            let fingerprint = self.share_peer(handle);
            if let Some(speed) = fingerprint.and_then(|fp| self.peer_speeds.get(&fp).copied()) {
                self.adopt_peer_speed(handle, speed);
            }
        }
    }

    /// The configuration file was edited while Mousehole was running. The user only writes a speed
    /// and not the time, without which the next peer to connect would undo the change. `previous`
    /// are the speeds of the clients before. Returns whether the configuration has to be saved.
    pub(super) fn note_edited_speeds(&mut self, previous: &HashSet<TimedSpeed>) -> bool {
        let mut edited = false;
        let (percent, changed_at) = self.own_speed();
        if percent != self.client_manager.own_pointer_speed() {
            self.client_manager.set_own_pointer_speed(percent);
            self.config
                .set_pointer_speed(percent, time_of_choice(changed_at));
            edited = true;
        }
        for handle in self.client_manager.registered_clients() {
            let Some(speed) = self.client_manager.pointer_speed(handle) else {
                continue;
            };
            if is_edited(speed, previous) {
                let changed_at = time_of_choice(speed.1);
                self.client_manager
                    .set_pointer_speed(handle, speed.0, changed_at);
                edited = true;
            }
        }
        edited
    }

    fn own_speed(&self) -> TimedSpeed {
        (
            self.config.pointer_speed(),
            self.config.pointer_speed_changed_at(),
        )
    }

    /// Change the speed of this computer and tell the other ones, except for the one that the
    /// change came from.
    fn set_own_speed(&mut self, (percent, changed_at): TimedSpeed, source: Option<&str>) {
        self.client_manager.set_own_pointer_speed(percent);
        self.config.set_pointer_speed(percent, changed_at);
        self.save_config();
        self.notify_frontend(FrontendEvent::PointerSpeed(percent));
        for peer in self.share_peers.keys() {
            if source != Some(peer.as_str()) {
                self.share
                    .send_pointer_speed(peer.clone(), true, percent, changed_at);
            }
        }
        self.update_pointer_suggestions();
    }

    fn set_client_speed(&mut self, handle: ClientHandle, (percent, changed_at): TimedSpeed) {
        self.client_manager
            .set_pointer_speed(handle, percent, changed_at);
        self.save_config();
        self.broadcast_client(handle);
        self.update_pointer_suggestions();
    }

    fn adopt_peer_speed(&mut self, handle: ClientHandle, speed: TimedSpeed) {
        let ours = self.client_manager.pointer_speed(handle);
        if ours.is_some_and(|ours| replaces(ours, speed, true)) {
            log::info!("client {handle} has the pointer speed {}%", speed.0);
            self.set_client_speed(handle, speed);
        }
    }
}

fn clamped(percent: u16) -> u16 {
    percent.clamp(*POINTER_SPEED_RANGE.start(), *POINTER_SPEED_RANGE.end())
}

/// Whether a received speed replaces the one known here. The newer choice wins. Two different
/// speeds from the same time occur if they were written into the configuration files by hand. The
/// computer that the speed belongs to is right then, which both sides can tell.
fn replaces(ours: TimedSpeed, received: TimedSpeed, sent_by_owner: bool) -> bool {
    let synced = |(percent, changed_at): TimedSpeed| Synced::new(percent, changed_at);
    let tie = if sent_by_owner {
        Tie::Theirs
    } else {
        Tie::Ours
    };
    supersedes(&synced(ours), &synced(received), tie)
}

/// Whether the speed of a client in the configuration file was just written by the user. A client
/// without one was not given the default speed by choice, but was added without a speed.
fn is_edited(speed: TimedSpeed, previous: &HashSet<TimedSpeed>) -> bool {
    speed != (mousehole_ipc::DEFAULT_POINTER_SPEED, 0) && !previous.contains(&speed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newer_speed_wins_and_then_the_one_of_its_owner() {
        assert!(replaces((100, 5), (150, 6), false));
        assert!(!replaces((100, 5), (150, 4), true));
        assert!(!replaces((100, 5), (100, 5), true));
        // neither has a time: exactly one of the two sides gives way
        assert!(replaces((100, 0), (150, 0), true));
        assert!(!replaces((150, 0), (100, 0), false));
    }

    #[test]
    fn only_speeds_written_by_the_user_count_as_edited() {
        let previous = HashSet::from([(150, 7), (100, 0)]);
        assert!(!is_edited((150, 7), &previous));
        assert!(is_edited((200, 7), &previous));
        assert!(is_edited((100, 7), &previous));
        assert!(!is_edited((100, 0), &HashSet::new()));
    }
}
