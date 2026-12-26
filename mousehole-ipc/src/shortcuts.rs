//! Which shortcuts move control, and where the places are that a shortcut can name.

use std::collections::BTreeMap;

use input_event::{scancode::Linux, shortcut::Shortcut};
use serde::{Deserialize, Serialize};

use crate::Slot;

/// What the shortcuts that move control are bound to. Only those of one kind are in use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShortcutScheme {
    /// Each computer has a shortcut, wherever it is in the arrangement.
    #[default]
    Computer,
    /// Each place has a shortcut, for whichever computer is there.
    Position,
}

/// For which keyboards the system's own lock keys lock all computers: Windows+L on a PC keyboard,
/// Control+Command+Q on a Mac keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SystemLock {
    #[default]
    Off,
    Windows,
    Mac,
    Both,
}

impl SystemLock {
    /// In the order of the choices. Computers send each other a choice by its place here, so new
    /// ones go at the end.
    pub const ALL: [Self; 4] = [Self::Off, Self::Windows, Self::Mac, Self::Both];

    /// The keys of this computer's keyboard that lock all computers, if they do. Linux desktops
    /// use different keys for locking, and Mousehole only sees the keyboard there while it
    /// controls another computer.
    pub fn keys_here(self) -> Option<Shortcut> {
        let (ctrl, key) = if cfg!(windows) && matches!(self, Self::Windows | Self::Both) {
            (false, Linux::KeyL)
        } else if cfg!(target_os = "macos") && matches!(self, Self::Mac | Self::Both) {
            (true, Linux::KeyQ)
        } else {
            return None;
        };
        Some(Shortcut {
            ctrl,
            alt: false,
            shift: false,
            meta: true,
            key,
        })
    }
}

/// The shortcuts of this computer, except for those of the clients, see
/// [`crate::ClientConfig::shortcut`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutSettings {
    /// whether any shortcuts are in use, also those of the clients
    pub enabled: bool,
    pub scheme: ShortcutScheme,
    /// Whether places are those of one map that all computers share, so that a place means the
    /// same computer on every keyboard. Otherwise they are counted from the computer that is
    /// typed on. Only matters with [`ShortcutScheme::Position`].
    pub shared_desk_map: bool,
    /// moves control back to this computer, with [`ShortcutScheme::Computer`]
    pub home: Option<Shortcut>,
    /// turns game mode on and off
    pub game_mode: Option<Shortcut>,
    /// locks the screens of this computer and of all connected ones
    pub lock_all: Option<Shortcut>,
    /// Which of the keys with which a system locks its own screen lock all computers. All
    /// computers share this choice.
    pub system_lock: SystemLock,
    /// move control to whichever computer is at a place, with [`ShortcutScheme::Position`]
    pub positions: BTreeMap<Slot, Shortcut>,
}

impl ShortcutSettings {
    /// Switch to the other kind of shortcuts. Positions start out with the shared desk map.
    pub fn choose_scheme(&mut self, scheme: ShortcutScheme) {
        if scheme == ShortcutScheme::Position && self.scheme != scheme {
            self.shared_desk_map = true;
        }
        self.scheme = scheme;
    }

    /// Ctrl, Alt and an arrow for the places next to the middle, and for the middle the shortcut
    /// that [`Self::home`] starts with.
    pub fn default_positions() -> BTreeMap<Slot, Shortcut> {
        [
            (Slot::MIDDLE, Linux::Key1),
            (Slot::LEFT, Linux::KeyLeft),
            (Slot::RIGHT, Linux::KeyRight),
            (Slot::TOP, Linux::KeyUp),
            (Slot::BOTTOM, Linux::KeyDown),
        ]
        .into_iter()
        .map(|(slot, key)| (slot, Shortcut::ctrl_alt(key)))
        .collect()
    }
}

impl Default for ShortcutSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            scheme: ShortcutScheme::default(),
            shared_desk_map: false,
            home: Some(Shortcut::ctrl_alt(Linux::Key1)),
            game_mode: Some(Shortcut::ctrl_alt(Linux::Key0)),
            // locking by accident would be a nuisance, so the user chooses it
            lock_all: None,
            // it takes away locking one computer alone
            system_lock: SystemLock::Off,
            positions: Self::default_positions(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_sent_to_frontends_as_json() {
        // places are keys of a map in messages to frontends
        let settings = ShortcutSettings::default();
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(
            serde_json::from_str::<ShortcutSettings>(&json).unwrap(),
            settings
        );
    }

    #[test]
    fn choosing_positions_turns_on_the_shared_map() {
        let mut settings = ShortcutSettings::default();
        settings.choose_scheme(ShortcutScheme::Position);
        assert!(settings.shared_desk_map);
        // and it stays off if the user turns it off
        settings.shared_desk_map = false;
        settings.choose_scheme(ShortcutScheme::Position);
        assert!(!settings.shared_desk_map);
    }
}
