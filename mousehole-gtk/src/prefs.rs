//! Preferences that only the frontend uses. The daemon does not read them. Each one is a small
//! file in the config directory, like the theme in `gtk-theme`.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::{fs, path::PathBuf};

const RETURN_HINT_FILE: &str = "gtk-return-hint";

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

/// Whether to open a note under the menu bar icon, when this keyboard and mouse control another
/// computer, that says how to get back. On unless the user turned it off.
pub(crate) fn return_hint_enabled() -> bool {
    file(RETURN_HINT_FILE)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|contents| parse_flag(&contents))
        .unwrap_or(true)
}

pub(crate) fn set_return_hint_enabled(enabled: bool) {
    let Some(path) = file(RETURN_HINT_FILE) else {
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
