//! The settings for key translation: applying them, and keeping them the same on all computers.
//!
//! There is one set for Mac keyboards that control PCs and one for PC keyboards that control Macs,
//! and every computer has both, so that either can be set from anywhere. A user types on all
//! computers of one kind in the same way. The user's own rules belong to the computer and are not
//! sent.

use super::Service;
use crate::synced::{Synced, newer_or_larger, time_of_choice};
use mousehole_ipc::{
    FrontendEvent,
    keyboard::{Direction, KeyboardSettings, ModifierLayout},
};
use mousehole_share::DataMsg;

/// What is sent about one direction.
fn value(direction: &Direction) -> (u8, bool, u32) {
    let layout = ModifierLayout::ALL
        .iter()
        .position(|l| *l == direction.modifiers);
    (
        layout.unwrap_or(0) as u8,
        direction.system_shortcuts,
        direction.off_bits(),
    )
}

/// What the settings become when the user wants `wanted` and they are `current`. A direction that
/// changes gets the time of the choice.
fn chosen(current: &KeyboardSettings, mut wanted: KeyboardSettings) -> KeyboardSettings {
    for mac in [true, false] {
        let old = current.from_keyboard(mac);
        let new = wanted.from_keyboard_mut(mac);
        new.changed_at = if value(new) == value(old) {
            old.changed_at
        } else {
            time_of_choice(old.changed_at)
        };
    }
    wanted
}

impl Service {
    /// The user chose something in a frontend or in the file.
    pub(super) fn set_keyboard(&mut self, wanted: KeyboardSettings) {
        let new = chosen(&self.keyboard, wanted);
        let news: Vec<bool> = [true, false]
            .into_iter()
            .filter(|&mac| {
                new.from_keyboard(mac).changed_at != self.keyboard.from_keyboard(mac).changed_at
            })
            .collect();
        self.use_keyboard(new);
        for mac in news {
            self.publish_direction(mac, None);
        }
    }

    /// A peer sent the settings of one direction.
    pub(super) fn apply_key_translation(
        &mut self,
        from: &str,
        mac: bool,
        theirs: (u8, bool, u32),
        changed_at: u64,
    ) {
        let current = self.keyboard.from_keyboard(mac);
        let ours = Synced::new(value(current), current.changed_at);
        if !newer_or_larger(&ours, &Synced::new(theirs, changed_at)) {
            return;
        }
        let mut new = self.keyboard.clone();
        let direction = new.from_keyboard_mut(mac);
        let (layout, system_shortcuts, off) = theirs;
        // a layout from a newer version leaves ours
        if let Some(&layout) = ModifierLayout::ALL.get(layout as usize) {
            direction.modifiers = layout;
        }
        direction.system_shortcuts = system_shortcuts;
        direction.set_off_bits(off);
        direction.changed_at = changed_at;
        self.use_keyboard(new);
        self.publish_direction(mac, Some(from));
    }

    fn use_keyboard(&mut self, settings: KeyboardSettings) {
        self.keyboard = settings.clone();
        self.config.set_keyboard(&settings);
        self.capture.set_keyboard(settings);
        self.save_config();
        self.notify_frontend(FrontendEvent::Keyboard(self.config.keyboard()));
    }

    fn publish_direction(&self, mac: bool, except: Option<&str>) {
        for peer in self.share_peers.keys() {
            if except != Some(peer.as_str()) {
                self.send_direction(peer, mac);
            }
        }
    }

    pub(super) fn send_keyboard(&self, peer: &str) {
        for mac in [true, false] {
            self.send_direction(peer, mac);
        }
    }

    fn send_direction(&self, peer: &str, mac: bool) {
        let direction = self.keyboard.from_keyboard(mac);
        // nobody has ever chosen anything
        if direction.changed_at == 0 {
            return;
        }
        let (modifiers, system_shortcuts, off) = value(direction);
        self.share.send_layout(
            peer.to_owned(),
            DataMsg::KeyTranslation {
                from_mac: mac,
                modifiers,
                system_shortcuts,
                off,
                changed_at: direction.changed_at,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_direction_is_chosen_on_its_own() {
        let current = KeyboardSettings::default();
        let mut wanted = current.clone();
        wanted.mac_to_pc.system_shortcuts = true;
        let new = chosen(&current, wanted);
        assert_ne!(new.mac_to_pc.changed_at, 0);
        assert!(!new.pc_to_mac.system_shortcuts);
        assert_eq!(new.pc_to_mac.changed_at, 0);
    }
}
