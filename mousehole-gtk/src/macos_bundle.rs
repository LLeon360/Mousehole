//! Making GTK work from inside the macOS app bundle.

use std::env;
use std::path::Path;

use gtk::glib;

/// Point GTK at the schemas, icons and themes inside the bundle. Does nothing when the
/// program was not started from a bundle that has them.
pub fn configure_environment() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    // <bundle>.app/Contents/MacOS/mousehole
    let Some(contents) = exe.parent().and_then(Path::parent) else {
        return;
    };
    let resources = contents.join("Resources");
    let share = resources.join("share");
    if !share.exists() {
        return;
    }

    let schemas = share.join("glib-2.0").join("schemas");
    if schemas.exists() {
        env::set_var("GSETTINGS_SCHEMA_DIR", schemas);
    }
    env::set_var("XDG_DATA_DIRS", &share);
    env::set_var("GTK_DATA_PREFIX", resources);
}

/// Drop the warnings about CSS in the user's GTK theme, which Mousehole cannot fix.
pub fn install_log_filter() {
    glib::log_set_writer_func(|level, fields| {
        if level == glib::LogLevel::Warning && is_theme_parser_warning(fields) {
            return glib::LogWriterOutput::Handled;
        }
        glib::log_writer_default(level, fields)
    });
}

fn is_theme_parser_warning(fields: &[glib::LogField<'_>]) -> bool {
    let value = |key: &str| {
        fields
            .iter()
            .find(|field| field.key() == key)
            .and_then(|field| field.value_str())
    };
    value("GLIB_DOMAIN") == Some("Gtk")
        && value("MESSAGE").is_some_and(|m| m.starts_with("Theme parser warning: gtk.css:"))
}
