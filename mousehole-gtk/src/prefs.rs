//! Preferences that only the frontend uses. The daemon does not read them. Each one is a small
//! file in the config directory, like the theme in `gtk-theme`.

use std::{fs, path::PathBuf};

const RETURN_HINT_FILE: &str = "gtk-return-hint";
const LARGER_LAYOUT_FILE: &str = "gtk-larger-layout";

fn file(name: &str) -> Option<PathBuf> {
    mousehole_ipc::config_dir().ok().map(|dir| dir.join(name))
}

fn parse_flag(contents: &str) -> Option<bool> {
    match contents.trim() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Whether to open a note next to the menu bar or tray icon, when this keyboard and mouse control
/// another computer, that says how to get back. On unless the user turned it off.
pub(crate) fn return_hint_enabled() -> bool {
    read_flag(RETURN_HINT_FILE).unwrap_or(true)
}

pub(crate) fn set_return_hint_enabled(enabled: bool) {
    write_flag(RETURN_HINT_FILE, enabled);
}

/// Whether the arrangement offers places further than one step from the middle. Off unless the
/// user turned it on.
pub(crate) fn larger_layout_enabled() -> bool {
    read_flag(LARGER_LAYOUT_FILE).unwrap_or(false)
}

pub(crate) fn set_larger_layout_enabled(enabled: bool) {
    write_flag(LARGER_LAYOUT_FILE, enabled);
}

fn read_flag(name: &str) -> Option<bool> {
    file(name)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|contents| parse_flag(&contents))
}

fn write_flag(name: &str, enabled: bool) {
    let Some(path) = file(name) else {
        return;
    };
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            log::warn!("could not create the config dir for a preference: {e}");
            return;
        }
    }
    if let Err(e) = fs::write(&path, if enabled { "on" } else { "off" }) {
        log::warn!("could not save a preference: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_is_on_or_off() {
        assert_eq!(parse_flag("on"), Some(true));
        assert_eq!(parse_flag("off\n"), Some(false));
    }

    #[test]
    fn anything_else_is_unset() {
        assert_eq!(parse_flag(""), None);
        assert_eq!(parse_flag("yes"), None);
    }
}
