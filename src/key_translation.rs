//! Changes keys on their way to another computer, see [`KeyboardSettings`].
//!
//! The translator keeps two lists: the modifier keys that are held on this keyboard, and those that
//! the other computer has been told are down. Every event makes the second one what the settings
//! ask for, so a key is always released under the code it was pressed with, even if the settings
//! changed in between.

use std::collections::HashMap;

use input_event::{Event, KeyboardEvent, PointerEvent, scancode::Linux, shortcut::Shortcut};
use mousehole_ipc::keyboard::{
    KeyboardSettings, Keys, ModifierLayout, Rule, RuleGroup, System, rules,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ctrl,
    Shift,
    Alt,
    Super,
}

impl Kind {
    /// The bit of [`KeyboardEvent::Modifiers`] for this key.
    const fn mask(self) -> u32 {
        match self {
            Kind::Shift => 0x1,
            Kind::Ctrl => 0x4,
            Kind::Alt => 0x8,
            Kind::Super => 0x40,
        }
    }
}

/// The kind of a modifier key, and whether it is on the right side.
fn modifier(key: Linux, mac: bool) -> Option<(Kind, bool)> {
    Some(match key {
        Linux::KeyLeftCtrl => (Kind::Ctrl, false),
        Linux::KeyRightCtrl => (Kind::Ctrl, true),
        Linux::KeyLeftShift => (Kind::Shift, false),
        Linux::KeyRightShift => (Kind::Shift, true),
        Linux::KeyLeftAlt => (Kind::Alt, false),
        // On other keyboards this is often AltGr, which types characters and is left alone.
        Linux::KeyRightalt if mac => (Kind::Alt, true),
        Linux::KeyLeftMeta => (Kind::Super, false),
        Linux::KeyRightmeta => (Kind::Super, true),
        _ => return None,
    })
}

fn code(kind: Kind, right: bool) -> Linux {
    match (kind, right) {
        (Kind::Ctrl, false) => Linux::KeyLeftCtrl,
        (Kind::Ctrl, true) => Linux::KeyRightCtrl,
        (Kind::Shift, false) => Linux::KeyLeftShift,
        (Kind::Shift, true) => Linux::KeyRightShift,
        // The right Alt key would type other characters.
        (Kind::Alt, _) => Linux::KeyLeftAlt,
        (Kind::Super, false) => Linux::KeyLeftMeta,
        (Kind::Super, true) => Linux::KeyRightmeta,
    }
}

fn laid_out(layout: ModifierLayout, kind: Kind) -> Kind {
    match (layout, kind) {
        (ModifierLayout::LikeThisKeyboard, Kind::Ctrl) => Kind::Super,
        (ModifierLayout::LikeThisKeyboard, Kind::Super) => Kind::Ctrl,
        (ModifierLayout::SamePosition, Kind::Alt) => Kind::Super,
        (ModifierLayout::SamePosition, Kind::Super) => Kind::Alt,
        _ => kind,
    }
}

/// How the keys of this keyboard are changed for one computer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Translation<'a> {
    pub(crate) settings: &'a KeyboardSettings,
    /// whether the keyboard belongs to a Mac
    pub(crate) mac: bool,
    /// `None` until the other computer has said what it is
    pub(crate) target: Option<System>,
}

impl Translation<'_> {
    /// The computer whose kind differs from this one, if it does. Only then is anything changed
    /// that the user did not set up.
    fn other_kind(&self) -> Option<System> {
        self.target.filter(|t| (*t == System::Mac) != self.mac)
    }

    fn layout(&self) -> ModifierLayout {
        match self.other_kind() {
            Some(_) => self.settings.from_keyboard(self.mac).modifiers,
            None => ModifierLayout::AsLabelled,
        }
    }

    /// The rules in the order in which they are tried: those of the user first.
    fn rules(&self) -> Vec<Rule> {
        let custom = self
            .settings
            .custom
            .iter()
            .filter(|rule| rule.system.is_none() || rule.system == self.target)
            .map(|rule| Rule {
                from: Keys::Chord(rule.from),
                to: Keys::Chord(rule.to),
                sticky: false,
            });
        let built_in = self.other_kind().into_iter().flat_map(|target| {
            RuleGroup::ALL
                .into_iter()
                .filter(|group| self.settings.from_keyboard(self.mac).uses(*group))
                .flat_map(move |group| rules(group, self.mac, target))
        });
        custom.chain(built_in).collect()
    }
}

/// The modifiers that the rule wants down, besides Shift.
fn modifiers_of(shortcut: Shortcut) -> Vec<Linux> {
    [
        (shortcut.ctrl, Kind::Ctrl),
        (shortcut.shift, Kind::Shift),
        (shortcut.alt, Kind::Alt),
        (shortcut.meta, Kind::Super),
    ]
    .into_iter()
    .filter(|(wanted, _)| *wanted)
    .map(|(_, kind)| code(kind, false))
    .collect()
}

#[derive(Debug)]
struct Override {
    down: Vec<Linux>,
    /// The kinds that have to stay held for a sticky override.
    trigger: Vec<Kind>,
    sticky: bool,
}

#[derive(Debug, Default)]
pub(crate) struct KeyTranslator {
    /// modifier keys held on this keyboard, in the order in which they were pressed
    held: Vec<Linux>,
    /// modifier keys that are down on the other computer
    sent: Vec<Linux>,
    /// other keys that are down: the code here and what was pressed there, if anything
    keys: HashMap<u32, Option<u32>>,
    over: Option<Override>,
    /// The Super key is down and nothing else has happened since.
    super_alone: bool,
    /// The shortcut for locking was pressed, see [`Self::take_lock_request`].
    lock_wanted: bool,
}

fn key_event(time: u32, key: u32, state: u8) -> Event {
    Event::Keyboard(KeyboardEvent::Key { time, key, state })
}

impl KeyTranslator {
    /// Forget everything. It belongs to the computer that control was on.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the last event asked for the screen of the controlled computer to be locked.
    pub(crate) fn take_lock_request(&mut self) -> bool {
        std::mem::take(&mut self.lock_wanted)
    }

    /// The events to send for `event`.
    pub(crate) fn translate(&mut self, to: &Translation, event: Event) -> Vec<Event> {
        match event {
            Event::Keyboard(KeyboardEvent::Key { time, key, state }) => {
                let physical = Linux::try_from(key).ok();
                match physical.and_then(|k| modifier(k, to.mac).map(|m| (k, m.0))) {
                    Some((physical, kind)) => {
                        self.modifier_key(to, time, physical, kind, state != 0)
                    }
                    None if state != 0 => self.press(to, time, key, physical),
                    None => match self.keys.remove(&key) {
                        Some(Some(sent)) => vec![key_event(time, sent, 0)],
                        Some(None) => vec![],
                        None => vec![event],
                    },
                }
            }
            Event::Keyboard(KeyboardEvent::Modifiers {
                depressed,
                latched,
                locked,
                group,
            }) => vec![Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: self.mask(to, depressed),
                latched: self.mask(to, latched),
                locked,
                group,
            })],
            // Moving the mouse while the Super key is down does not use it, clicking and
            // scrolling do.
            Event::Pointer(PointerEvent::Motion { .. }) => vec![event],
            Event::Pointer(_) => {
                self.super_alone = false;
                vec![event]
            }
        }
    }

    /// The modifiers that are down on the other computer when no rule changes them.
    fn usual(&self, to: &Translation) -> Vec<Linux> {
        let mut down = vec![];
        for key in &self.held {
            if let Some((kind, right)) = modifier(*key, to.mac) {
                let sent = code(laid_out(to.layout(), kind), right);
                if !down.contains(&sent) {
                    down.push(sent);
                }
            }
        }
        down
    }

    fn holds(&self, kind: Kind, mac: bool) -> bool {
        self.held
            .iter()
            .any(|k| modifier(*k, mac).is_some_and(|(k, _)| k == kind))
    }

    /// Press and release modifiers on the other computer until `down` are the ones that are down.
    fn set_modifiers(&mut self, time: u32, down: Vec<Linux>, events: &mut Vec<Event>) {
        for key in self.sent.iter().filter(|k| !down.contains(k)) {
            events.push(key_event(time, *key as u32, 0));
        }
        for key in down.iter().filter(|k| !self.sent.contains(k)) {
            events.push(key_event(time, *key as u32, 1));
        }
        self.sent = down;
    }

    fn modifier_key(
        &mut self,
        to: &Translation,
        time: u32,
        physical: Linux,
        kind: Kind,
        pressed: bool,
    ) -> Vec<Event> {
        let launcher = !pressed
            && self.super_alone
            && kind == Kind::Super
            && to.rules().iter().any(|r| r.from == Keys::SuperAlone);
        self.super_alone =
            pressed && kind == Kind::Super && self.held.is_empty() && self.keys.is_empty();
        self.held.retain(|k| *k != physical);
        if pressed {
            self.held.push(physical);
        }
        let keep = self
            .over
            .as_ref()
            .is_some_and(|over| over.sticky && over.trigger.iter().all(|k| self.holds(*k, to.mac)));
        let down = match &self.over {
            Some(over) if keep => {
                let mut down = over.down.clone();
                // Shift goes back and forth through a program switcher.
                if kind == Kind::Shift {
                    down.retain(|k| *k != physical);
                    if pressed {
                        down.push(physical);
                    }
                }
                down
            }
            _ => {
                self.over = None;
                self.usual(to)
            }
        };
        let mut events = vec![];
        self.set_modifiers(time, down, &mut events);
        if launcher {
            events.extend(self.tap_for_super(to, time));
        }
        events
    }

    /// What is pressed instead of the Super key that was pressed alone.
    fn tap_for_super(&mut self, to: &Translation, time: u32) -> Vec<Event> {
        let Some(Keys::Chord(tap)) = to
            .rules()
            .into_iter()
            .find(|r| r.from == Keys::SuperAlone)
            .map(|r| r.to)
        else {
            return vec![];
        };
        let mut events = vec![];
        self.set_modifiers(time, modifiers_of(tap), &mut events);
        events.push(key_event(time, tap.key as u32, 1));
        events.push(key_event(time, tap.key as u32, 0));
        let usual = self.usual(to);
        self.set_modifiers(time, usual, &mut events);
        events
    }

    fn matches(&self, mac: bool, shortcut: Shortcut, key: Linux) -> bool {
        key == shortcut.key
            && self.holds(Kind::Ctrl, mac) == shortcut.ctrl
            && self.holds(Kind::Alt, mac) == shortcut.alt
            && self.holds(Kind::Super, mac) == shortcut.meta
            && (!shortcut.shift || self.holds(Kind::Shift, mac))
    }

    fn press(
        &mut self,
        to: &Translation,
        time: u32,
        key: u32,
        physical: Option<Linux>,
    ) -> Vec<Event> {
        self.super_alone = false;
        let rule = physical.and_then(|physical| {
            to.rules().into_iter().find_map(|rule| match rule.from {
                Keys::Chord(from) if self.matches(to.mac, from, physical) => Some((from, rule)),
                _ => None,
            })
        });
        let mut events = vec![];
        let Some((from, rule)) = rule else {
            let kept = self
                .over
                .as_ref()
                .filter(|over| over.sticky && over.trigger.iter().all(|k| self.holds(*k, to.mac)));
            let mut down = match kept {
                Some(over) => over.down.clone(),
                None => {
                    self.over = None;
                    self.usual(to)
                }
            };
            // Both systems switch tabs with Control+Tab. Control+` opens the terminal of common
            // code editors on a Mac, once Alt+` is there to go through windows.
            let stays_control = physical == Some(Linux::KeyTab)
                || (physical == Some(Linux::KeyGrave)
                    && to
                        .settings
                        .from_keyboard(to.mac)
                        .uses(RuleGroup::WindowSwitch));
            if stays_control
                && self.holds(Kind::Ctrl, to.mac)
                && to.layout() == ModifierLayout::LikeThisKeyboard
                && self.over.is_none()
            {
                down.retain(|k| *k != Linux::KeyLeftMeta && *k != Linux::KeyRightmeta);
                down.push(Linux::KeyLeftCtrl);
            }
            self.set_modifiers(time, down, &mut events);
            self.keys.insert(key, Some(key));
            events.push(key_event(time, key, 1));
            return events;
        };
        if rule.to == Keys::LockScreen {
            // nothing is pressed there, so nothing has to be released
            self.lock_wanted = true;
            self.keys.insert(key, None);
            return events;
        }
        // Shift stays as it is held, unless the rule is about it.
        let shift = self.held.iter().copied().filter(|k| {
            !from.shift && modifier(*k, to.mac).is_some_and(|(kind, _)| kind == Kind::Shift)
        });
        let (down, pressed) = match rule.to {
            Keys::Chord(to_keys) => {
                let mut down = modifiers_of(to_keys);
                down.extend(shift);
                (down, Some(to_keys.key as u32))
            }
            Keys::SuperAlone => (vec![Linux::KeyLeftMeta], None),
            Keys::LockScreen => unreachable!("handled above"),
        };
        self.set_modifiers(time, down.clone(), &mut events);
        let trigger = [
            (from.ctrl, Kind::Ctrl),
            (from.alt, Kind::Alt),
            (from.meta, Kind::Super),
        ]
        .into_iter()
        .filter_map(|(held, kind)| held.then_some(kind))
        .collect();
        self.over = Some(Override {
            down,
            trigger,
            sticky: rule.sticky,
        });
        if let Some(pressed) = pressed {
            events.push(key_event(time, pressed, 1));
        } else {
            // The Super key alone was wanted: let go of it at once.
            self.set_modifiers(time, vec![], &mut events);
        }
        self.keys.insert(key, pressed);
        events
    }

    fn mask(&self, to: &Translation, mask: u32) -> u32 {
        let kinds = [Kind::Ctrl, Kind::Alt, Kind::Super];
        let changeable = kinds.iter().fold(0, |all, k| all | k.mask());
        let mut result = mask & !changeable;
        if self.over.is_some() {
            for key in &self.sent {
                if let Some((kind, _)) = modifier(*key, to.mac) {
                    result |= mask & Kind::Shift.mask() | kind.mask();
                }
            }
        } else {
            for kind in kinds.into_iter().filter(|k| mask & k.mask() != 0) {
                result |= laid_out(to.layout(), kind).mask();
            }
        }
        result
    }

    /// The keys to release on the other computer, given those that are down on this one.
    pub(crate) fn release_all(&mut self, pressed: &[u32]) -> Vec<u32> {
        let mut released: Vec<u32> = self
            .sent
            .iter()
            .map(|k| *k as u32)
            .chain(self.keys.values().copied().flatten())
            .collect();
        // Keys that went down before the other computer answered were never sent. Releasing
        // them there does no harm, and it is safer than missing one.
        released.extend(pressed.iter().copied().filter(|key| {
            !self.keys.contains_key(key) && !self.held.iter().any(|h| *h as u32 == *key)
        }));
        released.sort_unstable();
        released.dedup();
        self.reset();
        released
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Linux::{
        KeyC, KeyF4, KeyHome, KeyLeft, KeyLeftAlt as Alt, KeyLeftCtrl as Ctrl, KeyLeftMeta as Meta,
        KeyLeftShift as Shift, KeyQ, KeyRight, KeySpace, KeyTab,
    };
    use mousehole_ipc::keyboard::Direction;

    fn settings(system_shortcuts: bool) -> KeyboardSettings {
        let direction = Direction {
            system_shortcuts,
            ..Default::default()
        };
        KeyboardSettings {
            mac_to_pc: direction.clone(),
            pc_to_mac: direction,
            ..Default::default()
        }
    }

    /// Press (`true`) and release keys on a keyboard of a Mac (`mac`) that controls `target`,
    /// and return what is sent.
    fn send(
        translator: &mut KeyTranslator,
        settings: &KeyboardSettings,
        mac: bool,
        target: System,
        input: &[(Linux, bool)],
    ) -> Vec<(Linux, bool)> {
        let to = Translation {
            settings,
            mac,
            target: Some(target),
        };
        input
            .iter()
            .flat_map(|&(key, down)| {
                translator.translate(&to, key_event(0, key as u32, down.into()))
            })
            .map(|event| match event {
                Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                    (Linux::try_from(key).unwrap(), state != 0)
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    fn from_pc(system_shortcuts: bool, input: &[(Linux, bool)]) -> Vec<(Linux, bool)> {
        let settings = settings(system_shortcuts);
        send(
            &mut KeyTranslator::default(),
            &settings,
            false,
            System::Mac,
            input,
        )
    }

    fn from_mac(input: &[(Linux, bool)]) -> Vec<(Linux, bool)> {
        let settings = settings(true);
        send(
            &mut KeyTranslator::default(),
            &settings,
            true,
            System::Windows,
            input,
        )
    }

    fn down(key: Linux) -> (Linux, bool) {
        (key, true)
    }

    fn up(key: Linux) -> (Linux, bool) {
        (key, false)
    }

    #[test]
    fn ctrl_and_command_change_places_only_between_a_mac_and_another_computer() {
        let copy = [down(Ctrl), down(KeyC), up(KeyC), up(Ctrl)];
        let swapped = [down(Meta), down(KeyC), up(KeyC), up(Meta)];
        assert_eq!(from_pc(false, &copy), swapped);
        let mut translator = KeyTranslator::default();
        let got = send(
            &mut translator,
            &settings(true),
            false,
            System::Linux,
            &copy,
        );
        assert_eq!(got, copy);
    }

    #[test]
    fn programs_are_switched_while_the_key_is_held() {
        let pressed = [
            down(Alt),
            down(KeyTab),
            up(KeyTab),
            down(Shift),
            down(KeyTab),
            up(KeyTab),
            up(Shift),
            up(Alt),
        ];
        let expected = [
            down(Alt),
            up(Alt),
            down(Meta),
            down(KeyTab),
            up(KeyTab),
            down(Shift),
            down(KeyTab),
            up(KeyTab),
            up(Shift),
            up(Meta),
        ];
        assert_eq!(from_pc(true, &pressed), expected);
    }

    #[test]
    fn locking_is_asked_for_instead_of_pressed() {
        let settings = settings(true);
        let translation = Translation {
            settings: &settings,
            mac: false,
            target: Some(System::Mac),
        };
        let mut translator = KeyTranslator::default();
        let key = |key: Linux, state| key_event(0, key as u32, state);
        translator.translate(&translation, key(Linux::KeyLeftMeta, 1));
        assert!(!translator.take_lock_request());
        assert_eq!(translator.translate(&translation, key(Linux::KeyL, 1)), []);
        assert!(translator.take_lock_request());
        // and nothing is released that was never pressed
        assert_eq!(translator.translate(&translation, key(Linux::KeyL, 0)), []);
        assert!(!translator.take_lock_request());
    }

    #[test]
    fn system_shortcuts_of_a_mac_are_those_of_windows() {
        // Command is sent as Ctrl until the key that makes a shortcut of it is pressed.
        let got = from_mac(&[down(Meta), down(KeyQ), up(KeyQ), up(Meta)]);
        assert_eq!(
            got,
            [
                down(Ctrl),
                up(Ctrl),
                down(Alt),
                down(KeyF4),
                up(KeyF4),
                up(Alt)
            ]
        );
        let got = from_mac(&[down(Meta), down(KeyLeft), up(KeyLeft), down(KeyC)]);
        assert_eq!(
            got,
            [
                down(Ctrl),
                up(Ctrl),
                down(KeyHome),
                up(KeyHome),
                down(Ctrl),
                down(KeyC)
            ]
        );
        let got = from_mac(&[down(Meta), down(KeySpace), up(KeySpace), up(Meta)]);
        assert_eq!(got, [down(Ctrl), up(Ctrl), down(Meta), up(Meta)]);
        // Control+arrows switch desktops on Windows.
        let got = from_mac(&[down(Ctrl), down(KeyRight), up(KeyRight), up(Ctrl)]);
        assert!(
            got.ends_with(&[down(KeyRight), up(KeyRight), up(Meta), up(Ctrl)])
                || got.ends_with(&[down(KeyRight), up(KeyRight), up(Ctrl), up(Meta)]),
            "{got:?}"
        );
    }

    #[test]
    fn the_windows_key_alone_opens_search_on_a_mac() {
        let got = from_pc(true, &[down(Meta), up(Meta)]);
        assert_eq!(
            got,
            [
                down(Ctrl),
                up(Ctrl),
                down(Meta),
                down(KeySpace),
                up(KeySpace),
                up(Meta)
            ]
        );
        let used = from_pc(true, &[down(Meta), down(KeyC), up(KeyC), up(Meta)]);
        assert!(!used.contains(&down(KeySpace)));
    }

    #[test]
    fn scrolling_with_the_windows_key_does_not_open_search() {
        let settings = settings(true);
        let to = Translation {
            settings: &settings,
            mac: false,
            target: Some(System::Mac),
        };
        let mut translator = KeyTranslator::default();
        translator.translate(&to, key_event(0, Meta as u32, 1));
        let scroll = Event::Pointer(PointerEvent::AxisDiscrete120 {
            axis: 0,
            value: 120,
        });
        translator.translate(&to, scroll);
        let released = translator.translate(&to, key_event(0, Meta as u32, 0));
        assert_eq!(released, [key_event(0, Ctrl as u32, 0)]);
    }

    #[test]
    fn control_tab_stays_control_tab() {
        let got = from_pc(false, &[down(Ctrl), down(KeyTab), up(KeyTab), down(KeyC)]);
        assert_eq!(
            got,
            [
                down(Meta),
                up(Meta),
                down(Ctrl),
                down(KeyTab),
                up(KeyTab),
                up(Ctrl),
                down(Meta),
                down(KeyC)
            ]
        );
    }

    #[test]
    fn windows_of_a_program_are_switched_with_alt_and_the_key_above_tab() {
        use Linux::KeyGrave;
        let got = from_pc(true, &[down(Alt), down(KeyGrave), up(KeyGrave), up(Alt)]);
        let expected = [
            down(Alt),
            up(Alt),
            down(Meta),
            down(KeyGrave),
            up(KeyGrave),
            up(Meta),
        ];
        assert_eq!(got, expected);
        let got = from_pc(true, &[down(Ctrl), down(KeyGrave)]);
        assert_eq!(got, [down(Meta), up(Meta), down(Ctrl), down(KeyGrave)]);
        // without the rule, Ctrl+` is the only way to the windows
        let got = from_pc(false, &[down(Ctrl), down(KeyGrave)]);
        assert_eq!(got, [down(Meta), down(KeyGrave)]);
    }

    #[test]
    fn rules_of_the_user_come_first() {
        let mut settings = settings(true);
        settings.custom.push(mousehole_ipc::keyboard::CustomRule {
            from: "Alt+F4".parse().unwrap(),
            to: "Ctrl+C".parse().unwrap(),
            system: None,
        });
        let got = send(
            &mut KeyTranslator::default(),
            &settings,
            false,
            System::Mac,
            &[down(Alt), down(KeyF4)],
        );
        assert_eq!(got, [down(Alt), up(Alt), down(Ctrl), down(KeyC)]);
    }

    #[test]
    fn keys_are_released_as_they_were_pressed() {
        let mut translator = KeyTranslator::default();
        let settings = settings(false);
        send(
            &mut translator,
            &settings,
            false,
            System::Mac,
            &[down(Ctrl), down(KeyC)],
        );
        let released = translator.release_all(&[Ctrl as u32, KeyC as u32]);
        assert_eq!(released, {
            let mut keys = vec![Meta as u32, KeyC as u32];
            keys.sort_unstable();
            keys
        });
    }

    #[test]
    fn modifier_state_is_changed_like_the_keys() {
        let settings = settings(false);
        let to = Translation {
            settings: &settings,
            mac: false,
            target: Some(System::Mac),
        };
        let state = |depressed| {
            Event::Keyboard(KeyboardEvent::Modifiers {
                depressed,
                latched: 0,
                locked: 0x2,
                group: 0,
            })
        };
        let got = KeyTranslator::default().translate(&to, state(0x4 | 0x1));
        assert_eq!(got, [state(0x40 | 0x1)]);
    }
}
