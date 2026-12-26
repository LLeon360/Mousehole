//! The shortcuts that move control to a computer, and game mode.
//!
//! The shortcut for a computer is the same on all computers, so that the user can press it without
//! thinking about where control is now. Every computer tells the others its own one, as with the
//! pointer speed (see `pointer_speed`). All computers start with the same default, so the first time
//! two of them meet, one gives way and takes the next free number.

use super::Service;
use crate::{
    client::free_shortcut,
    synced::{Synced, Tie, newer_or_larger, supersedes, time_of_choice},
};
use mousehole_ipc::{
    ClientHandle, FrontendEvent, Shortcut, ShortcutScheme, ShortcutSettings, Slot, SystemLock,
};
use std::{cmp::Ordering, collections::HashSet};

/// A shortcut, and when it was chosen in milliseconds since the Unix epoch, 0 if it is the one that
/// Mousehole started with.
pub(super) type TimedShortcut = (Option<Shortcut>, u64);

/// What a shortcut does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ToggleGameMode,
    LockAll,
    ReturnHome,
    JumpTo(ClientHandle),
}

/// The shortcuts that move control, of the kind that is in use. `targets` are the clients that
/// control can move to.
fn scheme_actions(
    settings: &ShortcutSettings,
    targets: &[(ClientHandle, Option<Shortcut>, Slot)],
    // where this computer is, as the user sees the arrangement
    own: Slot,
) -> Vec<(Shortcut, Action)> {
    match settings.scheme {
        ShortcutScheme::Computer => {
            let home = settings.home.map(|s| (s, Action::ReturnHome));
            let of_clients = targets
                .iter()
                .filter_map(|(handle, shortcut, _)| Some(((*shortcut)?, Action::JumpTo(*handle))));
            home.into_iter().chain(of_clients).collect()
        }
        ShortcutScheme::Position => {
            let at = |slot: Slot| {
                if slot == own {
                    return Some(Action::ReturnHome);
                }
                let client = targets
                    .iter()
                    .find(|(_, _, relative)| own + *relative == slot);
                client.map(|(handle, ..)| Action::JumpTo(*handle))
            };
            let mut actions: Vec<_> = settings
                .positions
                .iter()
                .filter_map(|(slot, shortcut)| Some((*slot != own, *shortcut, at(*slot)?)))
                .collect();
            // the way back comes first, so that it counts if a shortcut was given twice
            actions.sort_by_key(|(elsewhere, ..)| *elsewhere);
            actions
                .into_iter()
                .map(|(_, s, action)| (s, action))
                .collect()
        }
    }
}

impl Service {
    /// Do what the user pressed a shortcut for.
    pub(super) fn handle_shortcut(&mut self, shortcut: Shortcut) {
        // it can have been turned off since
        let action = self
            .shortcut_actions()
            .into_iter()
            .find(|(s, _)| *s == shortcut);
        log::debug!("shortcut {shortcut} pressed: {action:?}");
        match action {
            Some((_, Action::ToggleGameMode)) => {
                self.set_switching_enabled(!self.switching_enabled)
            }
            Some((_, Action::LockAll)) => {
                self.capture.release("locking all computers");
                self.lock_all();
            }
            Some((_, Action::ReturnHome)) => self
                .capture
                .release("the shortcut for this computer was pressed"),
            Some((_, Action::JumpTo(handle))) => self.capture.jump_to(handle),
            None => {}
        }
    }

    /// All shortcuts that are in use now. If one has several actions, the first counts.
    fn shortcut_actions(&self) -> Vec<(Shortcut, Action)> {
        let settings = self.config.shortcuts();
        if !settings.enabled || self.shortcuts_paused {
            return vec![];
        }
        let game_mode = settings.game_mode.map(|s| (s, Action::ToggleGameMode));
        if !self.switching_enabled {
            return game_mode.into_iter().collect();
        }
        let targets = self.client_manager.jump_targets();
        let lock_all = [settings.lock_all, settings.system_lock.keys_here()]
            .into_iter()
            .flatten()
            .map(|s| (s, Action::LockAll));
        game_mode
            .into_iter()
            .chain(lock_all)
            .chain(scheme_actions(&settings, &targets, self.desk.own_place()))
            .collect()
    }

    /// Needed after every change to what [`Self::shortcut_actions`] depends on.
    pub(super) fn update_shortcuts(&mut self) {
        self.previous_home_shortcut = self.config.shortcuts().home;
        self.previous_system_lock = self.config.shortcuts().system_lock;
        let shortcuts = self.shortcut_actions().into_iter().map(|(s, _)| s);
        self.capture.set_shortcuts(shortcuts.collect());
    }

    /// The shortcut that returns control to this computer, if it can be used.
    pub(super) fn home_shortcut(&self) -> Option<Shortcut> {
        self.shortcut_actions()
            .into_iter()
            .find_map(|(s, action)| (action == Action::ReturnHome).then_some(s))
    }

    pub(super) fn pause_shortcuts(&mut self, paused: bool) {
        self.shortcuts_paused = paused;
        self.update_shortcuts();
    }

    /// The user changed the shortcuts that do not belong to a client.
    pub(super) fn set_shortcuts(&mut self, settings: ShortcutSettings) {
        // before the new settings are written over the current ones
        let lock_keys_changed = settings.system_lock != self.config.shortcuts().system_lock;
        let (home, changed_at) = self.own_shortcut();
        if settings.home == home {
            self.config.set_shortcuts(&settings, changed_at);
        } else {
            let changed_at = time_of_choice(changed_at);
            self.config.set_shortcuts(&settings, changed_at);
            self.send_own_shortcut(None);
        }
        self.set_shared_desk_map(settings.shared_desk_map);
        if lock_keys_changed {
            let changed_at = time_of_choice(self.system_lock_time());
            self.config
                .set_system_lock(settings.system_lock, changed_at);
            self.send_system_lock(None);
        }
        self.shortcuts_changed();
    }

    /// A peer sent which system lock keys lock all computers.
    pub(super) fn apply_system_lock(&mut self, from: &str, choice: u8, changed_at: u64) {
        // a choice from a newer version leaves ours
        let Some(&choice) = SystemLock::ALL.get(choice as usize) else {
            return;
        };
        let ours = (self.config.shortcuts().system_lock, self.system_lock_time());
        let theirs = Synced::new(place(choice), changed_at);
        if !newer_or_larger(&Synced::new(place(ours.0), ours.1), &theirs) {
            return;
        }
        log::info!("{from} chose {choice:?} for the lock keys");
        self.config.set_system_lock(choice, changed_at);
        for peer in self.share_peers.keys().filter(|p| *p != from) {
            self.share
                .send_system_lock(peer.clone(), place(choice), changed_at);
        }
        self.shortcuts_changed();
    }

    fn system_lock_time(&self) -> u64 {
        self.config.system_lock_changed_at()
    }

    /// Send the choice about the lock keys to one peer, or to all.
    pub(super) fn send_system_lock(&self, peer: Option<&str>) {
        let changed_at = self.system_lock_time();
        // nobody has chosen it
        if changed_at == 0 {
            return;
        }
        let choice = place(self.config.shortcuts().system_lock);
        for fingerprint in self.share_peers.keys() {
            if peer.is_none_or(|p| p == fingerprint) {
                self.share
                    .send_system_lock(fingerprint.clone(), choice, changed_at);
            }
        }
    }

    /// The user chose a shortcut for a client.
    pub(super) fn set_client_shortcut(&mut self, handle: ClientHandle, shortcut: Option<Shortcut>) {
        let Some((current, changed_at)) = self.client_manager.shortcut(handle) else {
            return;
        };
        if current != shortcut {
            let changed_at = time_of_choice(changed_at);
            self.client_manager
                .set_shortcut(handle, shortcut, changed_at);
            if let Some(fingerprint) = self.share_peer(handle) {
                self.share
                    .send_shortcut(fingerprint.clone(), false, to_text(shortcut), changed_at);
                self.peer_shortcuts
                    .insert(fingerprint, (shortcut, changed_at));
            }
            self.save_config();
            self.update_shortcuts();
        }
        self.broadcast_client(handle);
    }

    /// A peer sent the shortcut that it knows for itself (`of_sender`) or for this computer.
    pub(super) fn apply_shortcut(
        &mut self,
        fingerprint: &str,
        of_sender: bool,
        text: &str,
        changed_at: u64,
    ) {
        let shortcut = if text.is_empty() {
            None
        } else {
            match text.parse() {
                Ok(shortcut) => Some(shortcut),
                Err(e) => {
                    log::warn!("ignoring the shortcut {text:?} from {fingerprint}: {e}");
                    return;
                }
            }
        };
        let received = (shortcut, changed_at);
        if !of_sender {
            if supersedes(&synced(self.own_shortcut()), &synced(received), Tie::Ours) {
                log::info!("{fingerprint} set the shortcut for this computer to {text:?}");
                self.set_own_shortcut(received, Some(fingerprint));
            }
            return;
        }
        self.peer_shortcuts.insert(fingerprint.to_owned(), received);
        self.resolve_conflict(fingerprint, received);
        if let Some(handle) = self.client_of_share_peer(fingerprint) {
            self.adopt_peer_shortcut(handle, received);
        }
    }

    /// Make sure that this computer and a peer do not use the same shortcut. The peer does the same
    /// with swapped roles.
    fn resolve_conflict(&mut self, fingerprint: &str, theirs: TimedShortcut) {
        let ours = self.own_shortcut();
        if ours.0.is_none() || ours.0 != theirs.0 {
            return;
        }
        if keeps_shortcut(
            ours.1,
            theirs.1,
            self.public_key_fingerprint.as_str() < fingerprint,
        ) {
            if ours.1 == 0 {
                // from now on, it is the next computer that has to give way
                self.set_own_shortcut((ours.0, time_of_choice(0)), None);
            } else {
                // the peer may not know that there is a conflict
                self.share
                    .send_shortcut(fingerprint.to_owned(), true, to_text(ours.0), ours.1);
            }
        } else {
            // The shortcut that this computer has for the peer becomes free, because the peer keeps
            // the one that both have.
            let free = free_shortcut(&self.used_shortcuts(self.client_of_share_peer(fingerprint)));
            log::info!(
                "{fingerprint} has the same shortcut, using {:?} for this computer",
                to_text(free)
            );
            self.set_own_shortcut((free, time_of_choice(ours.1)), None);
        }
    }

    /// Tell a peer that has just connected which shortcuts this computer knows.
    pub(super) fn send_shortcuts(&mut self, fingerprint: &str) {
        self.send_own_shortcut(Some(fingerprint));
        self.send_system_lock(Some(fingerprint));
        let of_peer = self
            .client_of_share_peer(fingerprint)
            .and_then(|handle| self.client_manager.shortcut(handle));
        // one that nobody has chosen is only a guess
        if let Some((shortcut, changed_at)) = of_peer.filter(|(_, changed_at)| *changed_at != 0) {
            self.share
                .send_shortcut(fingerprint.to_owned(), false, to_text(shortcut), changed_at);
        }
    }

    /// Use the shortcuts that these clients sent before it was known that they are clients.
    pub(super) fn adopt_known_peer_shortcuts(&mut self, handles: &[ClientHandle]) {
        for &handle in handles {
            let fingerprint = self.share_peer(handle);
            let received = fingerprint.and_then(|fp| self.peer_shortcuts.get(&fp).copied());
            if let Some(received) = received {
                self.adopt_peer_shortcut(handle, received);
            }
        }
    }

    fn adopt_peer_shortcut(&mut self, handle: ClientHandle, received: TimedShortcut) {
        let Some(ours) = self.client_manager.shortcut(handle) else {
            return;
        };
        // between equally old ones, the computer that the shortcut belongs to is right
        let newer = supersedes(&synced(ours), &synced(received), Tie::Theirs);
        let (Some(shortcut), true) = (received.0, newer) else {
            if newer {
                self.set_client_shortcuts(vec![(handle, received)]);
            }
            return;
        };
        let settings = self.config.shortcuts();
        if settings.home == Some(shortcut) {
            return; // the peer is about to give way, see `resolve_conflict`
        }
        let mut used = self.used_shortcuts(Some(handle));
        used.insert(shortcut);
        if settings.game_mode == Some(shortcut) || settings.lock_all == Some(shortcut) {
            if ours.0.is_none() {
                let free = free_shortcut(&used);
                self.set_client_shortcuts(vec![(handle, (free, ours.1))]);
            }
            return;
        }
        let mut changes = vec![(handle, received)];
        // Another client has it if the two do not know of each other.
        for other in self.client_manager.registered_clients() {
            if let Some((Some(s), changed_at)) = self.client_manager.shortcut(other) {
                if other != handle && s == shortcut {
                    let free = free_shortcut(&used);
                    used.extend(free);
                    changes.push((other, (free, changed_at)));
                }
            }
        }
        self.set_client_shortcuts(changes);
    }

    fn set_client_shortcuts(&mut self, changes: Vec<(ClientHandle, TimedShortcut)>) {
        for &(handle, (shortcut, changed_at)) in &changes {
            self.client_manager
                .set_shortcut(handle, shortcut, changed_at);
            self.broadcast_client(handle);
        }
        self.save_config();
        self.update_shortcuts();
    }

    /// Give a shortcut to the clients that were just added.
    pub(super) fn assign_client_shortcuts(&mut self) {
        self.client_manager
            .assign_shortcuts(&self.config.shortcuts());
        self.update_shortcuts();
    }

    /// The configuration file was edited while Mousehole was running. As with the pointer speed, the
    /// user does not write the time. `previous` are the shortcuts of this computer and of the clients
    /// before. Returns whether the configuration has to be saved.
    pub(super) fn note_edited_shortcuts(
        &mut self,
        previous_home: Option<Shortcut>,
        previous: &HashSet<TimedShortcut>,
    ) -> bool {
        let mut edited = false;
        if self.config.shortcuts().system_lock != self.previous_system_lock {
            let choice = self.config.shortcuts().system_lock;
            let changed_at = time_of_choice(self.system_lock_time());
            self.config.set_system_lock(choice, changed_at);
            edited = true;
        }
        let (home, changed_at) = self.own_shortcut();
        if home != previous_home {
            let settings = self.config.shortcuts();
            self.config
                .set_shortcuts(&settings, time_of_choice(changed_at));
            edited = true;
        }
        for handle in self.client_manager.registered_clients() {
            let Some(shortcut) = self.client_manager.shortcut(handle) else {
                continue;
            };
            if !previous.contains(&shortcut) && !self.client_manager.lacks_shortcut(handle) {
                let changed_at = time_of_choice(shortcut.1);
                self.client_manager
                    .set_shortcut(handle, shortcut.0, changed_at);
                edited = true;
            }
        }
        edited
    }

    pub(super) fn own_shortcut(&self) -> TimedShortcut {
        (
            self.config.shortcuts().home,
            self.config.home_shortcut_changed_at(),
        )
    }

    /// Change the shortcut for this computer and tell the other ones, except for the one that the
    /// change came from.
    fn set_own_shortcut(&mut self, (home, changed_at): TimedShortcut, source: Option<&str>) {
        let settings = ShortcutSettings {
            home,
            ..self.config.shortcuts()
        };
        self.config.set_shortcuts(&settings, changed_at);
        for peer in self.share_peers.keys() {
            if source != Some(peer.as_str()) {
                self.share
                    .send_shortcut(peer.clone(), true, to_text(home), changed_at);
            }
        }
        self.shortcuts_changed();
    }

    /// Send the shortcut for this computer to one peer, or to all.
    fn send_own_shortcut(&self, peer: Option<&str>) {
        let (home, changed_at) = self.own_shortcut();
        for fingerprint in self.share_peers.keys() {
            if peer.is_none_or(|p| p == fingerprint) {
                self.share
                    .send_shortcut(fingerprint.clone(), true, to_text(home), changed_at);
            }
        }
    }

    fn shortcuts_changed(&mut self) {
        self.save_config();
        self.update_shortcuts();
        self.notify_frontend(FrontendEvent::Shortcuts(self.config.shortcuts()));
        // it says how to return
        self.notify_control_status();
    }

    /// The shortcuts that have a meaning already, not counting the one of the client `except`.
    fn used_shortcuts(&self, except: Option<ClientHandle>) -> HashSet<Shortcut> {
        let settings = self.config.shortcuts();
        self.client_manager.used_shortcuts(&settings, except)
    }
}

/// The place of a choice in [`SystemLock::ALL`], as it is sent.
fn place(choice: SystemLock) -> u8 {
    SystemLock::ALL
        .iter()
        .position(|c| *c == choice)
        .unwrap_or(0) as u8
}

fn synced((shortcut, changed_at): TimedShortcut) -> Synced<Option<Shortcut>> {
    Synced::new(shortcut, changed_at)
}

fn to_text(shortcut: Option<Shortcut>) -> String {
    shortcut.map(String::from).unwrap_or_default()
}

/// Which of two computers with the same shortcut keeps it: the one that has had it for longer. The
/// times are 0 if nobody has chosen it, which counts as the shortest. Both sides come to the same
/// result.
fn keeps_shortcut(ours: u64, theirs: u64, we_win_ties: bool) -> bool {
    let age = |changed_at| {
        if changed_at == 0 {
            u64::MAX
        } else {
            changed_at
        }
    };
    match age(ours).cmp(&age(theirs)) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => we_win_ties,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_shortcuts_of_the_chosen_kind_are_used() {
        let s = |text: &str| text.parse::<Shortcut>().unwrap();
        let targets = [(7, Some(s("Ctrl+Alt+2")), Slot::LEFT)];
        let mut settings = ShortcutSettings::default();
        assert_eq!(
            scheme_actions(&settings, &targets, Slot::MIDDLE),
            [
                (s("Ctrl+Alt+1"), Action::ReturnHome),
                (s("Ctrl+Alt+2"), Action::JumpTo(7)),
            ]
        );
        settings.scheme = ShortcutScheme::Position;
        // nobody is at the other places, so their shortcuts are left to the programs
        assert_eq!(
            scheme_actions(&settings, &targets, Slot::MIDDLE),
            [
                (s("Ctrl+Alt+1"), Action::ReturnHome),
                (s("Ctrl+Alt+Left"), Action::JumpTo(7)),
            ]
        );
        // On a shared map with this computer on the right of the middle, the other one is in the
        // middle, and the right is here.
        assert_eq!(
            scheme_actions(&settings, &targets, Slot::RIGHT),
            [
                (s("Ctrl+Alt+Right"), Action::ReturnHome),
                (s("Ctrl+Alt+1"), Action::JumpTo(7)),
            ]
        );
    }

    #[test]
    fn exactly_one_of_two_computers_gives_way() {
        for (a, b) in [(0, 0), (0, 5), (5, 0), (5, 5), (5, 6)] {
            assert_ne!(keeps_shortcut(a, b, true), keeps_shortcut(b, a, false));
        }
    }

    #[test]
    fn a_new_computer_gives_way_to_the_ones_that_already_met() {
        assert!(keeps_shortcut(5, 0, false));
        assert!(keeps_shortcut(5, 6, false));
    }
}
