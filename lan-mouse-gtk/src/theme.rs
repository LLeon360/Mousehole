//! Frontend-only light / dark / system theme override.
//!
//! libadwaita already follows the system light/dark preference by default;
//! this lets the user force a scheme from the app menu. The choice is a pure
//! GUI preference (it never reaches the daemon), so it is persisted in a small
//! `gtk-theme` file next to the daemon config rather than round-tripped through
//! IPC.

use std::{env, fs, path::PathBuf};

use adw::{ColorScheme, StyleManager};

/// User-selectable theme preference. Serialized as its [`as_str`] token.
///
/// [`as_str`]: ThemePref::as_str
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ThemePref {
    /// Follow the system light/dark setting (libadwaita default).
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    /// Stable token used both for persistence and for the menu action's
    /// string state.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ThemePref::System => "system",
            ThemePref::Light => "light",
            ThemePref::Dark => "dark",
        }
    }

    fn from_token(token: &str) -> Option<Self> {
        match token.trim() {
            "system" => Some(ThemePref::System),
            "light" => Some(ThemePref::Light),
            "dark" => Some(ThemePref::Dark),
            _ => None,
        }
    }

    fn color_scheme(self) -> ColorScheme {
        match self {
            ThemePref::System => ColorScheme::Default,
            ThemePref::Light => ColorScheme::ForceLight,
            ThemePref::Dark => ColorScheme::ForceDark,
        }
    }

    /// Apply this preference to the running application's libadwaita
    /// [`StyleManager`].
    pub(crate) fn apply(self) {
        StyleManager::default().set_color_scheme(self.color_scheme());
    }
}

/// Directory the daemon config lives in, mirroring `crate::config`'s
/// `default_path` so the frontend preference sits alongside `config.toml`.
/// Returns `None` if the environment doesn't define the needed variables
/// (in which case the preference simply isn't persisted).
fn config_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let xdg = env::var("XDG_CONFIG_HOME")
            .ok()
            .or_else(|| env::var("HOME").ok().map(|home| format!("{home}/.config")))?;
        Some(PathBuf::from(xdg).join("lan-mouse"))
    }
    #[cfg(not(unix))]
    {
        let base = env::var("LOCALAPPDATA").ok().or_else(|| {
            env::var("USERPROFILE")
                .ok()
                .map(|profile| format!("{profile}\\.config"))
        })?;
        Some(PathBuf::from(base).join("lan-mouse"))
    }
}

fn theme_file() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("gtk-theme"))
}

/// Load the persisted preference, defaulting to [`ThemePref::System`] when no
/// (valid) file exists.
pub(crate) fn load() -> ThemePref {
    theme_file()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|contents| ThemePref::from_token(&contents))
        .unwrap_or_default()
}

/// Apply and persist the preference named by `token`, returning it on
/// success. Unknown tokens are rejected (returning `None`) so a bad menu
/// target or stale file can't leave the UI in an undefined state.
pub(crate) fn select(token: &str) -> Option<ThemePref> {
    let pref = ThemePref::from_token(token)?;
    pref.apply();
    save(pref);
    Some(pref)
}

/// Persist the preference. Best-effort: a write failure is logged but not
/// fatal — the override still applies for the current session.
pub(crate) fn save(pref: ThemePref) {
    let Some(path) = theme_file() else {
        return;
    };
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            log::warn!("could not create config dir for theme preference: {e}");
            return;
        }
    }
    if let Err(e) = fs::write(&path, pref.as_str()) {
        log::warn!("could not persist theme preference: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_roundtrip_is_stable() {
        for pref in [ThemePref::System, ThemePref::Light, ThemePref::Dark] {
            assert_eq!(ThemePref::from_token(pref.as_str()), Some(pref));
        }
    }

    #[test]
    fn unknown_or_blank_token_is_none() {
        assert_eq!(ThemePref::from_token("sepia"), None);
        assert_eq!(ThemePref::from_token(""), None);
    }

    #[test]
    fn whitespace_is_tolerated() {
        // `save` writes the bare token, but a hand-edited file may have a
        // trailing newline.
        assert_eq!(ThemePref::from_token("dark\n"), Some(ThemePref::Dark));
    }

    #[test]
    fn default_is_system() {
        assert_eq!(ThemePref::default(), ThemePref::System);
    }
}
