//! The key combination that ends capture without going through Mousehole's main loop.
//!
//! The configurable release shortcut is checked by the main loop, which receives every key as an
//! event. While capture is active on Windows, the keyboard hook swallows all keys, so if the
//! main loop hangs, nothing could end the capture and the computer would stay unusable. The
//! hook therefore checks this fixed combination itself, which needs no other thread.
//! It is always on, whatever the user set as the release shortcut, because its job is to be
//! there when everything else is stuck.

use input_event::scancode::Linux;

/// Left Ctrl, left Shift, left Win/Command and left Alt held at once.
pub const KEYS: [Linux; 4] = [
    Linux::KeyLeftCtrl,
    Linux::KeyLeftShift,
    Linux::KeyLeftMeta,
    Linux::KeyLeftAlt,
];

/// Which of the [`KEYS`] are down, one bit each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chord(u8);

impl Chord {
    /// For a `const` initializer, which `Default` cannot be.
    #[cfg(windows)]
    pub const fn new() -> Self {
        Chord(0)
    }

    /// Note a key press (`state` 1) or release (`state` 0). Returns whether all keys are down.
    pub fn update(&mut self, key: u32, state: u8) -> bool {
        if let Some(bit) = KEYS.iter().position(|k| *k as u32 == key) {
            if state == 1 {
                self.0 |= 1 << bit;
            } else {
                self.0 &= !(1 << bit);
            }
        }
        self.0 == (1 << KEYS.len()) - 1
    }

    /// Forget which keys were down, for when capture starts: releases that happen outside of
    /// capture are not seen, so an old press must not count.
    pub fn reset(&mut self) {
        self.0 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_only_when_all_four_keys_are_down() {
        let mut chord = Chord::default();
        for key in &KEYS[..3] {
            assert!(!chord.update(*key as u32, 1));
        }
        // other keys do not count
        assert!(!chord.update(Linux::KeyA as u32, 1));
        assert!(chord.update(KEYS[3] as u32, 1));
    }

    #[test]
    fn releasing_a_key_breaks_the_chord() {
        let mut chord = Chord::default();
        for key in KEYS {
            chord.update(key as u32, 1);
        }
        assert!(!chord.update(Linux::KeyLeftShift as u32, 0));
        assert!(chord.update(Linux::KeyLeftShift as u32, 1));
    }

    #[test]
    fn reset_forgets_old_presses() {
        let mut chord = Chord::default();
        for key in &KEYS[..3] {
            chord.update(*key as u32, 1);
        }
        chord.reset();
        assert!(!chord.update(KEYS[3] as u32, 1));
    }
}
