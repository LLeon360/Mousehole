//! How the keys of this keyboard are changed when it controls a Mac from another computer, or
//! another computer from a Mac. Between two computers of the same kind nothing is changed.

use input_event::{scancode::Linux, shortcut::Shortcut};
use serde::{Deserialize, Serialize};

/// What the Ctrl, Alt and Super keys become. Super is the Windows key or Command.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModifierLayout {
    /// Ctrl and Command change places, so that the usual shortcuts of this keyboard work: Ctrl+C
    /// on a PC copies on a Mac, and Command+C on a Mac copies on a PC.
    #[default]
    LikeThisKeyboard,
    /// The key next to the space bar stays the key next to the space bar: Alt and Command change
    /// places.
    SamePosition,
    /// Every key is what is printed on it.
    AsLabelled,
}

impl ModifierLayout {
    pub const ALL: [Self; 3] = [Self::LikeThisKeyboard, Self::SamePosition, Self::AsLabelled];
}

/// A group of system shortcuts that differ between a Mac and other computers, and that can be
/// turned on and off together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleGroup {
    AppSwitch,
    WindowSwitch,
    Close,
    Launcher,
    LineEnds,
    WordJump,
    Desktops,
    // New groups go at the end, because other computers know a group by its place.
    LockScreen,
}

impl RuleGroup {
    pub const ALL: [Self; 8] = [
        Self::AppSwitch,
        Self::WindowSwitch,
        Self::Close,
        Self::Launcher,
        Self::LineEnds,
        Self::WordJump,
        Self::Desktops,
        Self::LockScreen,
    ];

    /// Whether there is anything to translate for a keyboard of a Mac (`mac`) or another one.
    /// Windows and Linux have no keys for going through the windows of one program.
    pub fn applies(self, mac: bool) -> bool {
        !(mac && self == Self::WindowSwitch)
    }

    /// What one switch for both keyboards is called, the groups it turns on, and what to press.
    pub const BOTH_WAYS: [(&'static str, &'static str, &'static [Self]); 7] = [
        (
            "Switch programs and windows",
            "PC keyboard: Alt+Tab and Alt+`. Mac keyboard: Command+Tab.",
            &[Self::AppSwitch, Self::WindowSwitch],
        ),
        (
            "Quit a program",
            "PC keyboard: Alt+F4. Mac keyboard: Command+Q.",
            &[Self::Close],
        ),
        (
            "Search",
            "PC keyboard: Alt+Space or the Windows key. Mac keyboard: Command+Space.",
            &[Self::Launcher],
        ),
        (
            "Start and end of a line",
            "PC keyboard: Home and End. Mac keyboard: Command+arrows.",
            &[Self::LineEnds],
        ),
        (
            "Move by word",
            "PC keyboard: Ctrl+arrows. Mac keyboard: Option+arrows.",
            &[Self::WordJump],
        ),
        (
            "Switch desktops",
            "PC keyboard: Ctrl+Windows+arrows. Mac keyboard: Control+arrows.",
            &[Self::Desktops],
        ),
        (
            "Lock the screen",
            "PC keyboard: Windows+L. Mac keyboard: Control+Command+Q.",
            &[Self::LockScreen],
        ),
    ];

    /// What the group is called, and what to press on a keyboard of a Mac (`mac`) or another one.
    pub fn describe(self, mac: bool) -> (&'static str, &'static str) {
        match (self, mac) {
            (Self::AppSwitch, false) => ("Switch programs", "Alt+Tab switches programs on the Mac"),
            (Self::AppSwitch, true) => {
                ("Switch programs", "Command+Tab switches programs on the PC")
            }
            (Self::WindowSwitch, _) => (
                "Switch windows of one program",
                "Alt+` goes through the windows of the program on the Mac",
            ),
            (Self::Close, false) => ("Quit a program", "Alt+F4 quits the program on the Mac"),
            (Self::Close, true) => ("Quit a program", "Command+Q quits the program on the PC"),
            (Self::Launcher, false) => (
                "Search",
                "Alt+Space, or the Windows key alone, opens Spotlight",
            ),
            (Self::Launcher, true) => ("Search", "Command+Space opens the Start menu"),
            (Self::LineEnds, false) => (
                "Start and end of a line",
                "Home and End go there. With Ctrl, to the top and bottom of the text",
            ),
            (Self::LineEnds, true) => (
                "Start and end of a line",
                "Command+left and right go there. Up and down, to the top and bottom of the text",
            ),
            (Self::WordJump, false) => (
                "Move by word",
                "Ctrl+arrows move by a word, Ctrl+Backspace deletes one",
            ),
            (Self::WordJump, true) => (
                "Move by word",
                "Option+arrows move by a word, Option+Backspace deletes one",
            ),
            (Self::Desktops, false) => (
                "Switch desktops",
                "Ctrl+Windows+left and right switch desktops on the Mac",
            ),
            (Self::Desktops, true) => (
                "Switch desktops",
                "Control+left and right switch desktops on the PC",
            ),
            (Self::LockScreen, false) => (
                "Lock the screen",
                "Windows+L locks the Mac. Windows locks this PC as well, which cannot be prevented",
            ),
            (Self::LockScreen, true) => ("Lock the screen", "Control+Command+Q locks the PC"),
        }
    }
}

/// The kind of computer that is controlled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum System {
    Windows,
    Mac,
    Linux,
}

impl System {
    /// The system that this computer runs.
    pub const fn local() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// A rule of the user's: pressing `from` on this keyboard presses `to` on the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRule {
    pub from: Shortcut,
    pub to: Shortcut,
    /// only while a computer of this kind is controlled; any if `None`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<System>,
}

/// The settings for one direction: a Mac keyboard that controls a PC, or a PC keyboard that
/// controls a Mac. They are about different habits, so each is chosen on its own.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Direction {
    pub modifiers: ModifierLayout,
    /// Whether system shortcuts such as Alt+Tab and Command+Tab stand for each other.
    pub system_shortcuts: bool,
    /// groups of system shortcuts that stay off although `system_shortcuts` is on
    pub off: Vec<RuleGroup>,
    /// when a user chose these, in milliseconds since the Unix epoch
    pub changed_at: u64,
}

impl Direction {
    pub fn uses(&self, group: RuleGroup) -> bool {
        self.system_shortcuts && !self.off.contains(&group)
    }

    /// Turn one group on or off. Turning on the first one of a direction leaves the others off.
    pub fn set_group(&mut self, group: RuleGroup, on: bool) {
        if on && !self.system_shortcuts {
            self.system_shortcuts = true;
            self.off = RuleGroup::ALL.into();
        }
        self.off.retain(|g| *g != group);
        if !on {
            self.off.push(group);
        }
        self.off.sort_by_key(|g| *g as u32);
    }

    /// The groups that are off, one bit each, as they are sent to other computers.
    pub fn off_bits(&self) -> u32 {
        self.off
            .iter()
            .fold(0, |bits, group| bits | 1 << *group as u32)
    }

    pub fn set_off_bits(&mut self, bits: u32) {
        let is_off = |group: &RuleGroup| bits & (1 << *group as u32) != 0;
        self.off = RuleGroup::ALL.into_iter().filter(is_off).collect();
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardSettings {
    pub mac_to_pc: Direction,
    pub pc_to_mac: Direction,
    // a list of tables, which has to come last in the file
    pub custom: Vec<CustomRule>,
}

impl KeyboardSettings {
    /// The settings for keyboards of Macs (`mac`) or of PCs.
    pub fn from_keyboard(&self, mac: bool) -> &Direction {
        if mac {
            &self.mac_to_pc
        } else {
            &self.pc_to_mac
        }
    }

    pub fn from_keyboard_mut(&mut self, mac: bool) -> &mut Direction {
        if mac {
            &mut self.mac_to_pc
        } else {
            &mut self.pc_to_mac
        }
    }
}

/// What has to be pressed, or what is pressed for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    Chord(Shortcut),
    /// the Windows or Command key, pressed and released with nothing else
    SuperAlone,
    /// Not keys: the controlled computer is asked to lock its screen. Keys would not do it, as
    /// Windows does not let a program press Windows+L.
    LockScreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub from: Keys,
    pub to: Keys,
    /// The modifiers stay as the rule changed them until they are released, as a program switcher
    /// closes when they are.
    pub sticky: bool,
}

const fn chord(ctrl: bool, alt: bool, meta: bool, key: Linux) -> Keys {
    Keys::Chord(Shortcut {
        ctrl,
        alt,
        shift: false,
        meta,
        key,
    })
}

/// The built-in rules of a group for a keyboard of a Mac (`mac`) or another one, when a computer
/// of the other kind, `target`, is controlled. Shift passes through them.
pub fn rules(group: RuleGroup, mac: bool, target: System) -> Vec<Rule> {
    use Linux::*;
    let rule = |from, to| Rule {
        from,
        to,
        sticky: false,
    };
    let ctrl = |key| chord(true, false, false, key);
    let alt = |key| chord(false, true, false, key);
    let meta = |key| chord(false, false, true, key);
    let plain = |key| chord(false, false, false, key);
    match (group, mac) {
        (RuleGroup::AppSwitch, false) => vec![Rule {
            sticky: true,
            ..rule(alt(KeyTab), meta(KeyTab))
        }],
        // Command+` goes through the windows of one program.
        (RuleGroup::WindowSwitch, false) => vec![Rule {
            sticky: true,
            ..rule(alt(KeyGrave), meta(KeyGrave))
        }],
        (RuleGroup::WindowSwitch, true) => vec![],
        (RuleGroup::AppSwitch, true) => vec![Rule {
            sticky: true,
            ..rule(meta(KeyTab), alt(KeyTab))
        }],
        (RuleGroup::Close, false) => vec![rule(alt(KeyF4), meta(KeyQ))],
        (RuleGroup::Close, true) => vec![rule(meta(KeyQ), alt(KeyF4))],
        // Alt is where Command is on a Mac keyboard.
        (RuleGroup::Launcher, false) => vec![
            rule(alt(KeySpace), meta(KeySpace)),
            rule(Keys::SuperAlone, meta(KeySpace)),
        ],
        (RuleGroup::Launcher, true) => vec![rule(meta(KeySpace), Keys::SuperAlone)],
        (RuleGroup::LineEnds, false) => vec![
            rule(plain(KeyHome), meta(KeyLeft)),
            rule(plain(KeyEnd), meta(KeyRight)),
            rule(ctrl(KeyHome), meta(KeyUp)),
            rule(ctrl(KeyEnd), meta(KeyDown)),
        ],
        (RuleGroup::LineEnds, true) => vec![
            rule(meta(KeyLeft), plain(KeyHome)),
            rule(meta(KeyRight), plain(KeyEnd)),
            rule(meta(KeyUp), ctrl(KeyHome)),
            rule(meta(KeyDown), ctrl(KeyEnd)),
        ],
        (RuleGroup::WordJump, false) => [KeyLeft, KeyRight, KeyBackspace]
            .map(|key| rule(ctrl(key), alt(key)))
            .to_vec(),
        (RuleGroup::WordJump, true) => [KeyLeft, KeyRight, KeyBackspace]
            .map(|key| rule(alt(key), ctrl(key)))
            .to_vec(),
        (RuleGroup::Desktops, false) => [KeyLeft, KeyRight]
            .map(|key| rule(chord(true, false, true, key), ctrl(key)))
            .to_vec(),
        (RuleGroup::Desktops, true) if target == System::Windows => [KeyLeft, KeyRight]
            .map(|key| rule(ctrl(key), chord(true, false, true, key)))
            .to_vec(),
        (RuleGroup::Desktops, true) => vec![],
        (RuleGroup::LockScreen, false) => vec![rule(meta(KeyL), Keys::LockScreen)],
        (RuleGroup::LockScreen, true) => {
            vec![rule(chord(true, false, true, KeyQ), Keys::LockScreen)]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_on_one_group_leaves_the_others_off() {
        let mut direction = Direction::default();
        direction.set_group(RuleGroup::Close, true);
        for group in RuleGroup::ALL {
            assert_eq!(direction.uses(group), group == RuleGroup::Close);
        }
        direction.set_group(RuleGroup::WordJump, true);
        direction.set_group(RuleGroup::Close, false);
        assert!(direction.uses(RuleGroup::WordJump) && !direction.uses(RuleGroup::Close));
    }
}
