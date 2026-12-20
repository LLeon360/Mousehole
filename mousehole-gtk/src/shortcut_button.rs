//! A button that shows a keyboard shortcut and lets the user press another one.

use std::{cell::Cell, rc::Rc};

use gtk::{
    gdk::{Key, ModifierType},
    glib::{self, Propagation, clone},
    prelude::*,
};
use input_event::scancode::Linux;
use mousehole_ipc::{Shortcut, ShortcutError};

const PROMPT: &str = "Press keys…";
const IDLE_TOOLTIP: &str = "Click to change";
const RECORDING_TOOLTIP: &str =
    "Press the new shortcut. Backspace removes it, Escape keeps the old one.";

/// What the user did with a [`ShortcutButton`].
pub enum ShortcutInput {
    /// The button waits for a shortcut. Until [`Self::Stopped`], pressing one that is in use must
    /// not have its usual effect.
    Started,
    Stopped,
    /// chosen, or removed (`None`)
    Chosen(Option<Shortcut>),
    /// the keys cannot be a shortcut
    Rejected(ShortcutError),
}

#[derive(Clone)]
pub struct ShortcutButton {
    button: gtk::Button,
    shortcut: Rc<Cell<Option<Shortcut>>>,
    recording: Rc<Cell<bool>>,
}

impl ShortcutButton {
    pub fn new(on_input: impl Fn(ShortcutInput) + 'static) -> Self {
        let button = gtk::Button::builder()
            .valign(gtk::Align::Center)
            .tooltip_text(IDLE_TOOLTIP)
            .build();
        let this = Self {
            button,
            shortcut: Default::default(),
            recording: Default::default(),
        };
        this.show_label();
        let on_input = Rc::new(on_input);

        this.button.connect_clicked(clone!(
            #[strong]
            on_input,
            #[strong(rename_to = shortcut)]
            this.shortcut,
            #[strong(rename_to = recording)]
            this.recording,
            move |button| {
                let this = Self {
                    button: button.clone(),
                    shortcut: shortcut.clone(),
                    recording: recording.clone(),
                };
                if recording.get() {
                    this.stop(&*on_input);
                } else {
                    button.grab_focus();
                    recording.set(true);
                    this.show_label();
                    on_input(ShortcutInput::Started);
                }
            }
        ));

        let keys = gtk::EventControllerKey::new();
        // before the button itself, which Enter and Space would press
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(clone!(
            #[weak(rename_to = button)]
            this.button,
            #[strong]
            on_input,
            #[strong(rename_to = shortcut)]
            this.shortcut,
            #[strong(rename_to = recording)]
            this.recording,
            #[upgrade_or]
            Propagation::Proceed,
            move |_, key, code, state| {
                if !recording.get() {
                    return Propagation::Proceed;
                }
                let Some(input) = read_keys(key, code, state) else {
                    return Propagation::Stop;
                };
                let this = Self {
                    button,
                    shortcut: shortcut.clone(),
                    recording: recording.clone(),
                };
                this.stop(&*on_input);
                if !matches!(input, ShortcutInput::Stopped) {
                    on_input(input);
                }
                Propagation::Stop
            }
        ));
        this.button.add_controller(keys);

        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(clone!(
            #[weak(rename_to = button)]
            this.button,
            #[strong(rename_to = shortcut)]
            this.shortcut,
            #[strong(rename_to = recording)]
            this.recording,
            move |_| {
                let this = Self {
                    button,
                    shortcut: shortcut.clone(),
                    recording: recording.clone(),
                };
                this.stop(&*on_input);
            }
        ));
        this.button.add_controller(focus);
        this
    }

    pub fn widget(&self) -> &gtk::Button {
        &self.button
    }

    /// Show the shortcut in use.
    pub fn show(&self, shortcut: Option<Shortcut>) {
        self.shortcut.set(shortcut);
        self.show_label();
    }

    fn stop(&self, on_input: &impl Fn(ShortcutInput)) {
        if self.recording.replace(false) {
            self.show_label();
            on_input(ShortcutInput::Stopped);
        }
    }

    fn show_label(&self) {
        let recording = self.recording.get();
        let label = match self.shortcut.get() {
            _ if recording => PROMPT.to_string(),
            Some(shortcut) => shortcut_label(&shortcut.to_string()),
            None => "None".to_string(),
        };
        self.button.set_label(&label);
        self.button.set_tooltip_text(Some(if recording {
            RECORDING_TOOLTIP
        } else {
            IDLE_TOOLTIP
        }));
    }
}

/// What pressing a key means while a button waits for a shortcut. `None` for a modifier, because
/// the key that completes the shortcut is still to come.
fn read_keys(key: Key, code: u32, state: ModifierType) -> Option<ShortcutInput> {
    let held = |modifier| state.contains(modifier);
    let (ctrl, alt) = (
        held(ModifierType::CONTROL_MASK),
        held(ModifierType::ALT_MASK),
    );
    let (shift, meta) = (
        held(ModifierType::SHIFT_MASK),
        // the Command key is Meta on a Mac, and the Windows or Super key is Super elsewhere
        held(ModifierType::META_MASK) || held(ModifierType::SUPER_MASK),
    );
    if !(ctrl || alt || shift || meta) {
        match key {
            Key::Escape => return Some(ShortcutInput::Stopped),
            Key::BackSpace => return Some(ShortcutInput::Chosen(None)),
            _ => {}
        }
    }
    let shortcut = Shortcut {
        ctrl,
        alt,
        shift,
        meta,
        key: key_from_code(code)?,
    };
    match shortcut.check() {
        Ok(()) => Some(ShortcutInput::Chosen(Some(shortcut))),
        Err(ShortcutError::NoKey) => None,
        Err(e) => Some(ShortcutInput::Rejected(e)),
    }
}

/// The key for the hardware code that GTK reports, which is a different number on every system.
fn key_from_code(code: u32) -> Option<Linux> {
    #[cfg(target_os = "macos")]
    {
        use keycode::{KeyMap, KeyMapping};
        let key = KeyMap::from_key_mapping(KeyMapping::Mac(code.try_into().ok()?)).ok()?;
        Linux::try_from(u32::from(key.evdev)).ok()
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            MAPVK_VK_TO_VSC, MapVirtualKeyW, VK_DELETE, VK_DOWN, VK_INSERT, VK_PRIOR,
        };
        // GTK reports virtual key codes. Some keys share their scan code with one on the number
        // pad and differ from it only by the prefix, which Windows leaves out here.
        let virtual_key = code as u16;
        let extended = (VK_PRIOR.0..=VK_DOWN.0).contains(&virtual_key)
            || virtual_key == VK_INSERT.0
            || virtual_key == VK_DELETE.0;
        let scan_code = unsafe { MapVirtualKeyW(code, MAPVK_VK_TO_VSC) };
        let scan_code = if extended {
            scan_code | 0xE000
        } else {
            scan_code
        };
        let key = input_event::scancode::Windows::try_from(scan_code).ok()?;
        key.try_into().ok()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        // X11 and Wayland add 8 to the code of the kernel
        Linux::try_from(code.checked_sub(8)?).ok()
    }
}

/// A shortcut as the system shows it. On a Mac, `Ctrl+Alt+1` becomes `⌃⌥1`.
pub fn shortcut_label(shortcut: &str) -> String {
    if cfg!(target_os = "macos") {
        mac_label(shortcut)
    } else {
        shortcut.to_string()
    }
}

fn mac_label(shortcut: &str) -> String {
    let (mut modifiers, mut keys) = (String::new(), Vec::new());
    for key in shortcut.split('+') {
        let key = key.trim();
        let name = key.trim_start_matches("Left").trim_start_matches("Right");
        match name {
            "Ctrl" | "Control" => modifiers.push('⌃'),
            "Shift" => modifiers.push('⇧'),
            "Meta" | "Super" | "Cmd" => modifiers.push('⌘'),
            "Alt" | "Option" => modifiers.push('⌥'),
            _ if !key.is_empty() => keys.push(key),
            _ => {}
        }
    }
    // The daemon sends words when it has no shortcut to name.
    if modifiers.is_empty() {
        return shortcut.to_string();
    }
    modifiers + &keys.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_become_mac_symbols() {
        assert_eq!(mac_label("LeftCtrl+LeftShift+LeftMeta+LeftAlt"), "⌃⇧⌘⌥");
        assert_eq!(mac_label("RightCtrl+RightAlt"), "⌃⌥");
        assert_eq!(mac_label("Ctrl+Alt+1"), "⌃⌥1");
        assert_eq!(mac_label("Ctrl+Alt+Left"), "⌃⌥Left");
    }

    #[test]
    fn other_texts_stay() {
        assert_eq!(mac_label("ScrollLock"), "ScrollLock");
        assert_eq!(mac_label("the release shortcut"), "the release shortcut");
    }

    #[test]
    fn plain_keys_cancel_and_remove() {
        let none = ModifierType::empty();
        assert!(matches!(
            read_keys(Key::Escape, 0, none),
            Some(ShortcutInput::Stopped)
        ));
        assert!(matches!(
            read_keys(Key::BackSpace, 0, none),
            Some(ShortcutInput::Chosen(None))
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn key_codes_of_the_mac_are_understood() {
        assert_eq!(key_from_code(0x12), Some(Linux::Key1));
        assert_eq!(key_from_code(0x7B), Some(Linux::KeyLeft));
        let held = ModifierType::CONTROL_MASK | ModifierType::ALT_MASK;
        assert!(matches!(
            read_keys(Key::_1, 0x12, held),
            Some(ShortcutInput::Chosen(Some(s))) if s == Shortcut::ctrl_alt(Linux::Key1)
        ));
        // the Control key itself
        assert!(read_keys(Key::Control_L, 0x3B, none_held()).is_none());
    }

    #[cfg(target_os = "macos")]
    fn none_held() -> ModifierType {
        ModifierType::empty()
    }
}
