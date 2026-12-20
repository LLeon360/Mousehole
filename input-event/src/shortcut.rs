//! Keyboard shortcuts that the user can choose, such as `Ctrl+Alt+1`.

use std::{
    fmt::{self, Display, Formatter},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::scancode::Linux;

/// The modifier keys that are held, left and right ones separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const LEFT_CTRL: Self = Self(1);
    pub const RIGHT_CTRL: Self = Self(1 << 1);
    pub const LEFT_SHIFT: Self = Self(1 << 2);
    pub const RIGHT_SHIFT: Self = Self(1 << 3);
    pub const LEFT_ALT: Self = Self(1 << 4);
    pub const RIGHT_ALT: Self = Self(1 << 5);
    pub const LEFT_META: Self = Self(1 << 6);
    pub const RIGHT_META: Self = Self(1 << 7);

    pub const fn none() -> Self {
        Self(0)
    }

    /// The modifier that a key is, `None` for every other key.
    pub fn of_key(key: Linux) -> Option<Self> {
        Some(match key {
            Linux::KeyLeftCtrl => Self::LEFT_CTRL,
            Linux::KeyRightCtrl => Self::RIGHT_CTRL,
            Linux::KeyLeftShift => Self::LEFT_SHIFT,
            Linux::KeyRightShift => Self::RIGHT_SHIFT,
            Linux::KeyLeftAlt => Self::LEFT_ALT,
            Linux::KeyRightalt => Self::RIGHT_ALT,
            Linux::KeyLeftMeta => Self::LEFT_META,
            Linux::KeyRightmeta => Self::RIGHT_META,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    const fn any_of(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

/// One key, held together with any of Ctrl, Alt, Shift and the Windows, Command or Super key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: Linux,
}

impl Shortcut {
    /// Ctrl, Alt and a key.
    pub const fn ctrl_alt(key: Linux) -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            meta: false,
            key,
        }
    }

    /// Whether pressing `key` while `held` are down is this shortcut. Other modifiers must not be
    /// held. The right Alt key only counts on a Mac: on many keyboards it is AltGr, which types
    /// characters and which Windows reports as Ctrl and Alt.
    pub fn matches(&self, held: Modifiers, key: Linux) -> bool {
        let ctrl = Modifiers::LEFT_CTRL.with(Modifiers::RIGHT_CTRL);
        let shift = Modifiers::LEFT_SHIFT.with(Modifiers::RIGHT_SHIFT);
        let meta = Modifiers::LEFT_META.with(Modifiers::RIGHT_META);
        let alt = if cfg!(target_os = "macos") {
            held.any_of(Modifiers::LEFT_ALT.with(Modifiers::RIGHT_ALT))
        } else if held.any_of(Modifiers::RIGHT_ALT) {
            return false;
        } else {
            held.any_of(Modifiers::LEFT_ALT)
        };
        self.key == key
            && self.ctrl == held.any_of(ctrl)
            && self.alt == alt
            && self.shift == held.any_of(shift)
            && self.meta == held.any_of(meta)
    }

    /// Why this cannot be a shortcut. It would be taken away from every program, so a key that
    /// types something or is needed to work with text has to be combined with a modifier.
    pub fn check(&self) -> Result<(), ShortcutError> {
        if Modifiers::of_key(self.key).is_some() {
            return Err(ShortcutError::NoKey);
        }
        if self.ctrl || self.alt || self.meta || works_alone(self.key) {
            return Ok(());
        }
        Err(ShortcutError::NeedsModifier)
    }
}

/// Function keys and others that type nothing and are rarely used.
fn works_alone(key: Linux) -> bool {
    let code = key as u32;
    (Linux::KeyF1 as u32..=Linux::KeyF10 as u32).contains(&code)
        || (Linux::KeyF13 as u32..=Linux::KeyF24 as u32).contains(&code)
        || matches!(
            key,
            Linux::KeyF11 | Linux::KeyF12 | Linux::KeyScrollLock | Linux::KeyPause
        )
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ShortcutError {
    #[error("a shortcut needs a key besides Ctrl, Alt, Shift and Win or Cmd")]
    NoKey,
    #[error("this key has to be combined with Ctrl, Alt, or Win or Cmd")]
    NeedsModifier,
    #[error("there is no key \"{0}\"")]
    UnknownKey(String),
}

const META_NAME: &str = if cfg!(target_os = "macos") {
    "Cmd"
} else if cfg!(windows) {
    "Win"
} else {
    "Super"
};

/// `KeyF1` without the prefix. The digits are `Key1`.
fn key_name(key: Linux) -> String {
    format!("{key:?}").trim_start_matches("Key").to_string()
}

fn key_by_name(name: &str) -> Option<Linux> {
    const LAST: u32 = Linux::KeyF24 as u32;
    (Linux::KeyEsc as u32..=LAST)
        .filter_map(|code| Linux::try_from(code).ok())
        .filter(|key| !key_name(*key).starts_with("Invalid"))
        .find(|key| key_name(*key).eq_ignore_ascii_case(name))
}

impl Display for Shortcut {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (held, name) in [
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
            (self.meta, META_NAME),
        ] {
            if held {
                write!(f, "{name}+")?;
            }
        }
        f.write_str(&key_name(self.key))
    }
}

impl FromStr for Shortcut {
    type Err = ShortcutError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (mut ctrl, mut alt, mut shift, mut meta, mut key) = (false, false, false, false, None);
        for part in s.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "option" => alt = true,
                "shift" => shift = true,
                "meta" | "super" | "win" | "cmd" | "command" => meta = true,
                _ => {
                    let found = key_by_name(part)
                        .ok_or_else(|| ShortcutError::UnknownKey(part.to_string()))?;
                    if let Some(earlier) = key.replace(found) {
                        // only one key can complete a shortcut
                        let both = format!("{}+{part}", key_name(earlier));
                        return Err(ShortcutError::UnknownKey(both));
                    }
                }
            }
        }
        let shortcut = Self {
            ctrl,
            alt,
            shift,
            meta,
            key: key.ok_or(ShortcutError::NoKey)?,
        };
        shortcut.check()?;
        Ok(shortcut)
    }
}

impl TryFrom<String> for Shortcut {
    type Error = ShortcutError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Shortcut> for String {
    fn from(shortcut: Shortcut) -> Self {
        shortcut.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Shortcut {
        s.parse().unwrap()
    }

    #[test]
    fn text_form_round_trips() {
        for s in [
            "Ctrl+Alt+1",
            "Ctrl+Shift+M",
            "F13",
            "Ctrl+Alt+Left",
            "Pause",
        ] {
            assert_eq!(parse(s).to_string(), s);
        }
        assert_eq!(parse("control + option + m"), parse("Ctrl+Alt+M"));
        for meta in ["win+F1", "Cmd+F1", "super+F1"] {
            assert!(parse(meta).meta);
        }
        assert_eq!(parse("Ctrl+Alt+1"), Shortcut::ctrl_alt(Linux::Key1));
    }

    #[test]
    fn every_key_can_be_saved_and_read_again() {
        for code in Linux::KeyEsc as u32..=Linux::KeyF24 as u32 {
            let Ok(key) = Linux::try_from(code) else {
                continue;
            };
            let shortcut = Shortcut::ctrl_alt(key);
            if shortcut.check().is_ok() && !key_name(key).starts_with("Invalid") {
                assert_eq!(parse(&shortcut.to_string()), shortcut);
            }
        }
    }

    #[test]
    fn typing_is_never_taken_away() {
        for s in ["1", "Shift+A", "Enter"] {
            assert_eq!(s.parse::<Shortcut>(), Err(ShortcutError::NeedsModifier));
        }
        assert_eq!("Ctrl+Alt".parse::<Shortcut>(), Err(ShortcutError::NoKey));
        assert_eq!("".parse::<Shortcut>(), key_error(""));
        assert_eq!("Ctrl+A+B".parse::<Shortcut>(), key_error("A+B"));
    }

    fn key_error(name: &str) -> Result<Shortcut, ShortcutError> {
        Err(ShortcutError::UnknownKey(name.to_string()))
    }

    #[test]
    fn only_the_exact_modifiers_match() {
        let shortcut = parse("Ctrl+Alt+1");
        let held = Modifiers::RIGHT_CTRL.with(Modifiers::LEFT_ALT);
        assert!(shortcut.matches(held, Linux::Key1));
        assert!(!shortcut.matches(held, Linux::Key2));
        assert!(!shortcut.matches(Modifiers::LEFT_CTRL, Linux::Key1));
        assert!(!shortcut.matches(held.with(Modifiers::LEFT_SHIFT), Linux::Key1));
        assert!(!shortcut.matches(held.without(Modifiers::LEFT_ALT), Linux::Key1));
    }

    #[test]
    fn altgr_is_no_alt() {
        let altgr = Modifiers::LEFT_CTRL.with(Modifiers::RIGHT_ALT);
        let matches = parse("Ctrl+Alt+1").matches(altgr, Linux::Key1);
        assert_eq!(matches, cfg!(target_os = "macos"));
    }
}
