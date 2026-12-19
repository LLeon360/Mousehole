//! The theme chosen in the main menu: the light or dark style of libadwaita, or one of the
//! color themes in `resources/themes`. Only the window uses it, so it is kept in a file of
//! its own (`gtk-theme` in the config directory) instead of the daemon's config.

use std::{cell::RefCell, fs, path::PathBuf};

use adw::{ColorScheme, StyleManager};
use gtk::{CssProvider, gdk::Display};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ThemePref {
    /// Light or dark, as the desktop is set.
    #[default]
    System,
    Light,
    Dark,
    NeonTunnel,
    DuotoneBold,
    GradientLuxe,
}

thread_local! {
    /// Holds the CSS of the color theme, or nothing. Its priority is above that of
    /// `style.css`.
    static COLOR_PROVIDER: RefCell<Option<CssProvider>> = const { RefCell::new(None) };
}

impl ThemePref {
    /// The name used in the file and in the menu in `window.ui`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ThemePref::System => "system",
            ThemePref::Light => "light",
            ThemePref::Dark => "dark",
            ThemePref::NeonTunnel => "neon-tunnel",
            ThemePref::DuotoneBold => "duotone-bold",
            ThemePref::GradientLuxe => "gradient-luxe",
        }
    }

    fn from_token(token: &str) -> Option<Self> {
        match token.trim() {
            "system" => Some(ThemePref::System),
            "light" => Some(ThemePref::Light),
            "dark" => Some(ThemePref::Dark),
            "neon-tunnel" => Some(ThemePref::NeonTunnel),
            "duotone-bold" => Some(ThemePref::DuotoneBold),
            "gradient-luxe" => Some(ThemePref::GradientLuxe),
            _ => None,
        }
    }

    fn color_scheme(self) -> ColorScheme {
        match self {
            ThemePref::System => ColorScheme::Default,
            ThemePref::Light => ColorScheme::ForceLight,
            ThemePref::Dark => ColorScheme::ForceDark,
            ThemePref::NeonTunnel | ThemePref::DuotoneBold | ThemePref::GradientLuxe => {
                ColorScheme::ForceDark
            }
        }
    }

    fn css_resource(self) -> Option<&'static str> {
        match self {
            ThemePref::NeonTunnel => Some("dev/leonliu/Mousehole/themes/neon-tunnel.css"),
            ThemePref::DuotoneBold => Some("dev/leonliu/Mousehole/themes/duotone-bold.css"),
            ThemePref::GradientLuxe => Some("dev/leonliu/Mousehole/themes/gradient-luxe.css"),
            _ => None,
        }
    }

    pub(crate) fn apply(self) {
        StyleManager::default().set_color_scheme(self.color_scheme());

        COLOR_PROVIDER.with(|cell| {
            let mut slot = cell.borrow_mut();
            let provider = slot.get_or_insert_with(|| {
                let p = CssProvider::default();
                let display = Display::default().expect("Could not connect to a display");
                gtk::style_context_add_provider_for_display(
                    &display,
                    &p,
                    gtk::STYLE_PROVIDER_PRIORITY_USER,
                );
                p
            });
            match self.css_resource() {
                Some(resource) => provider.load_from_resource(resource),
                None => provider.load_from_data(""),
            }
        });
    }
}

fn theme_file() -> Option<PathBuf> {
    mousehole_ipc::config_dir()
        .ok()
        .map(|dir| dir.join("gtk-theme"))
}

pub(crate) fn load() -> ThemePref {
    theme_file()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|contents| ThemePref::from_token(&contents))
        .unwrap_or_default()
}

/// Apply and save the theme with this name. Returns `None` if there is none.
pub(crate) fn select(token: &str) -> Option<ThemePref> {
    let pref = ThemePref::from_token(token)?;
    pref.apply();
    save(pref);
    Some(pref)
}

fn save(pref: ThemePref) {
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
        for pref in [
            ThemePref::System,
            ThemePref::Light,
            ThemePref::Dark,
            ThemePref::NeonTunnel,
            ThemePref::DuotoneBold,
            ThemePref::GradientLuxe,
        ] {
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
        // Editors add a newline at the end of the file.
        assert_eq!(ThemePref::from_token("dark\n"), Some(ThemePref::Dark));
        assert_eq!(
            ThemePref::from_token("neon-tunnel\n"),
            Some(ThemePref::NeonTunnel)
        );
    }

    #[test]
    fn default_is_system() {
        assert_eq!(ThemePref::default(), ThemePref::System);
    }

    #[test]
    fn color_themes_force_dark() {
        assert_eq!(ThemePref::NeonTunnel.color_scheme(), ColorScheme::ForceDark);
        assert_eq!(
            ThemePref::DuotoneBold.color_scheme(),
            ColorScheme::ForceDark
        );
        assert_eq!(
            ThemePref::GradientLuxe.color_scheme(),
            ColorScheme::ForceDark
        );
    }

    #[test]
    fn color_themes_have_css_resource() {
        assert!(ThemePref::NeonTunnel.css_resource().is_some());
        assert!(ThemePref::DuotoneBold.css_resource().is_some());
        assert!(ThemePref::GradientLuxe.css_resource().is_some());
        assert!(ThemePref::System.css_resource().is_none());
        assert!(ThemePref::Light.css_resource().is_none());
        assert!(ThemePref::Dark.css_resource().is_none());
    }
}
