//! Recognizing the user's shortcuts among the keys that are pressed.

use std::time::{Duration, Instant};

use input_event::{
    scancode::Linux,
    shortcut::{Modifiers, Shortcut},
};
use tokio::sync::mpsc::UnboundedSender;

/// A held key repeats at least this often, also at the start, where the system waits longest.
const LONGEST_REPEAT_DELAY: Duration = Duration::from_millis(2000);

/// Picks the shortcuts out of the keys, and reports them.
#[derive(Debug, Default)]
pub(crate) struct ShortcutFilter {
    shortcuts: Vec<Shortcut>,
    pressed_tx: Option<UnboundedSender<Shortcut>>,
    /// The key that completed the last shortcut, while it is held, and when it was last seen.
    held_key: Option<(Linux, Instant)>,
}

impl ShortcutFilter {
    pub(crate) fn set(&mut self, shortcuts: Vec<Shortcut>, pressed_tx: UnboundedSender<Shortcut>) {
        self.shortcuts = shortcuts;
        self.pressed_tx = Some(pressed_tx);
    }

    /// Note that a key was pressed, which includes repeats, or released, while `held` are down.
    /// Returns whether it belongs to a shortcut, so that nothing else may see it.
    pub(crate) fn takes(
        &mut self,
        key: Linux,
        pressed: bool,
        held: Modifiers,
        now: Instant,
    ) -> bool {
        let continues = self.held_key.is_some_and(|(k, _)| k == key);
        if !pressed {
            if continues {
                self.held_key = None;
            }
            return continues;
        }
        // Systems hide keys from us while a password is typed, so the release may be missing.
        // A press that comes too late to be a repeat is then a new one.
        let repeats = continues
            && self
                .held_key
                .is_some_and(|(_, seen)| now.duration_since(seen) < LONGEST_REPEAT_DELAY);
        if repeats {
            self.held_key = Some((key, now));
            return true;
        }
        let Some(shortcut) = self.shortcuts.iter().find(|s| s.matches(held, key)) else {
            if continues {
                self.held_key = None;
            }
            return false;
        };
        self.held_key = Some((key, now));
        if let Some(tx) = &self.pressed_tx {
            // fails while the capture is shut down
            let _ = tx.send(*shortcut);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const CTRL_ALT: Modifiers = Modifiers::LEFT_CTRL.with(Modifiers::LEFT_ALT);

    fn filter() -> (ShortcutFilter, UnboundedReceiver<Shortcut>) {
        let (tx, rx) = unbounded_channel();
        let mut filter = ShortcutFilter::default();
        filter.set(vec![Shortcut::ctrl_alt(Linux::Key1)], tx);
        (filter, rx)
    }

    #[test]
    fn a_held_shortcut_is_reported_once_and_taken_until_released() {
        let (mut filter, mut rx) = filter();
        let now = Instant::now();
        assert!(filter.takes(Linux::Key1, true, CTRL_ALT, now));
        // the modifiers are released first
        assert!(filter.takes(Linux::Key1, true, Modifiers::none(), now));
        assert!(filter.takes(Linux::Key1, false, Modifiers::none(), now));
        assert_eq!(rx.try_recv(), Ok(Shortcut::ctrl_alt(Linux::Key1)));
        assert!(rx.try_recv().is_err());
        // afterwards the key types again
        assert!(!filter.takes(Linux::Key1, true, Modifiers::none(), now));
        assert!(!filter.takes(Linux::Key1, false, Modifiers::none(), now));
    }

    #[test]
    fn other_keys_pass() {
        let (mut filter, mut rx) = filter();
        let now = Instant::now();
        assert!(!filter.takes(Linux::Key2, true, CTRL_ALT, now));
        assert!(!filter.takes(Linux::Key1, true, Modifiers::LEFT_CTRL, now));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_missing_release_does_not_swallow_later_keys() {
        let (mut filter, _rx) = filter();
        let now = Instant::now();
        assert!(filter.takes(Linux::Key1, true, CTRL_ALT, now));
        let later = now + LONGEST_REPEAT_DELAY;
        assert!(!filter.takes(Linux::Key1, true, Modifiers::none(), later));
        assert!(!filter.takes(Linux::Key1, false, Modifiers::none(), later));
    }
}
