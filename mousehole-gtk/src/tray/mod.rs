//! The icon that Mousehole keeps in the menu bar (macOS), the notification area (Windows)
//! or the system tray (Linux), and what it shows while this keyboard and mouse control
//! another computer, or while game mode is on.
//!
//! Each system has its own file because the three work differently and share no code. This
//! file is the only place that chooses between them, so the rest of the program calls
//! the functions here and has no per-system `cfg`.

use crate::window::Window;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

// Used by `windows.rs`. They only calculate, so their tests run on every system.
#[cfg(any(windows, test))]
mod drag;
#[cfg(any(windows, test))]
mod placement;

#[cfg(target_os = "linux")]
use self::linux as system;
#[cfg(target_os = "macos")]
use self::macos as system;
#[cfg(windows)]
use self::windows as system;

/// The name of the computer that is being controlled and the shortcut that returns, or
/// `None` while this computer is used by itself.
pub type ControlTarget = Option<(String, String)>;

/// Whether the icon opens a note by itself, with the shortcut that returns, while another
/// computer is controlled. Linux shows a desktop notification instead. The Settings switch for
/// it is shown only where this is true.
pub const SUPPORTS_RETURN_NOTE: bool = cfg!(any(target_os = "macos", windows));

/// Whether to use desktop notifications. GIO shows none on Windows before GLib 2.88. Since then,
/// it cannot withdraw them there, and adds a second Mousehole icon to the taskbar that does
/// nothing. What they would say is shown next to the icon instead.
pub const USES_NOTIFICATIONS: bool = cfg!(not(windows));

/// Put the icon in place. Call it once, when the window exists.
pub fn setup(app: &adw::Application, window: &Window) {
    system::setup(app, window);
}

/// Tell the icon which computer is controlled, or that none is.
pub fn set_remote(remote: ControlTarget) {
    system::set_remote(remote);
}

/// Show at the icon whether game mode is on. `shortcut` turns it off, if there is one.
pub fn set_game_mode(on: bool, shortcut: Option<String>) {
    system::set_game_mode(on.then_some(GameMode { shortcut }));
}

/// Game mode, while it is on.
#[derive(Clone, Default, PartialEq, Eq)]
struct GameMode {
    /// What turns it off.
    shortcut: Option<String>,
}

impl GameMode {
    fn text(&self) -> String {
        match &self.shortcut {
            Some(shortcut) => format!("Game mode is on. Press {shortcut} to turn it off."),
            None => "Game mode is on".to_string(),
        }
    }
}

/// Show a text next to the icon for a few seconds. Only where [`USES_NOTIFICATIONS`] is false.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn show_message(text: &str) {
    #[cfg(windows)]
    system::show_message(text);
}
