//! The Mousehole window. It talks to the daemon over the socket in [`mousehole_ipc`]: the
//! daemon sends [`FrontendEvent`](mousehole_ipc::FrontendEvent)s, which `window::events`
//! handles, and the window sends back [`FrontendRequest`](mousehole_ipc::FrontendRequest)s.

mod authorization_window;
mod client_object;
mod client_row;
mod file_actions;
mod fingerprint_window;
mod key_object;
mod key_row;
mod layout;
mod layout_grid;
#[cfg(target_os = "macos")]
mod macos_bundle;
#[cfg(target_os = "macos")]
mod macos_privacy;
#[cfg(target_os = "macos")]
mod macos_status_item;
mod pairing;
mod pending_edit;
mod pointer_speed_row;
mod prefs;
mod theme;
mod tour;
#[cfg(target_os = "linux")]
mod tray;
mod window;
#[cfg(windows)]
mod windows_tray;

#[cfg(target_os = "macos")]
use std::env;
use std::{sync::OnceLock, time::Duration};

use adw::{Application, prelude::MessageDialogExt};
use gtk::{CssProvider, IconTheme, gdk::Display, gio, glib, glib::clone, prelude::*};
use mousehole_ipc::FrontendEventReader;
use thiserror::Error;

use client_object::ClientObject;
use key_object::KeyObject;
use window::Window;

/// The commit this program was built from, set by [`run`].
static LOCAL_COMMIT: OnceLock<[u8; 8]> = OnceLock::new();

fn local_commit() -> Option<String> {
    client_object::commit_to_string(LOCAL_COMMIT.get().copied())
}

/// How long the daemon may take to start. It usually needs less than a second.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Error, Debug)]
pub enum GtkError {
    #[error("gtk frontend exited with non zero exit code: {0}")]
    NonZeroExitCode(i32),
}

/// Show the window, and return when the user quits. The caller has to start the daemon.
pub fn run(local_commit: [u8; 8]) -> Result<(), GtkError> {
    log::debug!("running gtk frontend");
    LOCAL_COMMIT
        .set(local_commit)
        .expect("local_commit set once");

    #[cfg(windows)]
    let ret = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024) // https://gitlab.gnome.org/GNOME/gtk/-/commit/52dbb3f372b2c3ea339e879689c1de535ba2c2c3 -> caused crash on windows
        .name("gtk".into())
        .spawn(gtk_main)
        .unwrap()
        .join()
        .unwrap();
    #[cfg(not(windows))]
    let ret = gtk_main();

    match ret {
        glib::ExitCode::SUCCESS => Ok(()),
        e => Err(GtkError::NonZeroExitCode(e.value())),
    }
}

fn gtk_main() -> glib::ExitCode {
    #[cfg(target_os = "macos")]
    {
        macos_bundle::configure_environment();
        macos_bundle::install_log_filter();
    }

    gio::resources_register_include!("mousehole.gresource").expect("Failed to register resources.");

    let app = Application::builder()
        .application_id("dev.leonliu.Mousehole")
        .build();

    app.connect_startup(|app| {
        load_css();
        load_icons();
        setup_quit_action(app);
        setup_theme_action(app);
        setup_menu(app);
    });
    app.connect_activate(build_ui);

    let args: Vec<&'static str> = vec![];
    app.run_with_args(&args)
}

fn load_css() {
    let provider = CssProvider::default();
    provider.load_from_resource("dev/leonliu/Mousehole/style.css");
    gtk::style_context_add_provider_for_display(
        &Display::default().expect("Could not connect to a display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn load_icons() {
    let display = &Display::default().expect("Could not connect to a display.");
    let icon_theme = IconTheme::for_display(display);
    icon_theme.add_resource_path("/dev/leonliu/Mousehole/icons");
}

fn setup_quit_action(app: &adw::Application) {
    let action = gio::SimpleAction::new("quit", None);
    action.connect_activate(clone!(
        #[weak]
        app,
        move |_, _| app.quit()
    ));
    app.add_action(&action);
}

/// Apply the saved theme, and add the action behind the "Theme" menu.
fn setup_theme_action(app: &adw::Application) {
    let initial = theme::load();
    initial.apply();
    let action = gio::SimpleAction::new_stateful(
        "theme",
        Some(glib::VariantTy::STRING),
        &initial.as_str().to_variant(),
    );
    // Not `connect_activate`: GLib does not emit `activate` for an action whose parameter
    // has the same type as its state, it asks for a state change right away.
    action.connect_change_state(|action, param| {
        let Some(token) = param.and_then(glib::Variant::str) else {
            return;
        };
        if theme::select(token).is_some() {
            action.set_state(&token.to_variant());
        }
    });
    app.add_action(&action);
}

/// Set the menu bar, which only macOS shows.
fn setup_menu(app: &adw::Application) {
    let menu = gio::Menu::new();

    let file_menu = gio::Menu::new();
    file_menu.append(Some("Quit"), Some("app.quit"));
    menu.append_submenu(Some("_File"), &file_menu);

    app.set_menubar(Some(&menu))
}

fn build_ui(app: &Application) {
    // Starting Mousehole again only activates the instance that already runs.
    if let Some(window) = app.windows().first() {
        window.present();
        return;
    }

    let (events, requests) = match mousehole_ipc::connect(DAEMON_START_TIMEOUT) {
        Ok(connection) => connection,
        Err(e) => {
            log::error!("could not connect to the daemon: {e}");
            show_fatal_error(
                app,
                None,
                "Mousehole could not start",
                "The part of Mousehole that runs in the background did not start. Quit and open \
                 Mousehole again. If that does not help, start it from a terminal, where it \
                 prints the reason.",
            );
            return;
        }
    };
    let window = Window::new(app, requests);
    #[cfg(target_os = "linux")]
    tray::setup(app, &window);
    #[cfg(windows)]
    windows_tray::setup(app, window.upcast_ref());
    #[cfg(target_os = "macos")]
    setup_macos(app, &window);

    forward_events(app, events, &window);
    window.detect_firewall_status();

    // Lets a login item start Mousehole with only its menu bar icon.
    #[cfg(target_os = "macos")]
    if env::var_os("MOUSEHOLE_HIDDEN").is_some() {
        return;
    }
    window.present();
}

/// Show an error after which the window is of no use, and quit once the user has read it.
fn show_fatal_error(app: &Application, parent: Option<&Window>, heading: &str, body: &str) {
    let dialog = adw::MessageDialog::new(parent, Some(heading), Some(body));
    dialog.set_application(Some(app));
    dialog.add_response("quit", "Quit");
    dialog.connect_response(
        None,
        clone!(
            #[weak]
            app,
            move |_, _| app.quit()
        ),
    );
    dialog.present();
}

/// Pass the daemon's events to the window. When the connection to the daemon ends, tell the
/// user: a window that just disappears looks like a crash, and one that stays shows connections
/// that no longer exist.
fn forward_events(app: &Application, mut events: FrontendEventReader, window: &Window) {
    let (sender, receiver) = async_channel::bounded(10);

    gio::spawn_blocking(move || {
        while let Some(e) = events.next_event() {
            match e {
                Ok(e) => sender.send_blocking(e).unwrap(),
                Err(e) => {
                    log::error!("{e}");
                    break;
                }
            }
        }
    });

    glib::spawn_future_local(clone!(
        #[weak]
        app,
        #[weak]
        window,
        async move {
            while let Ok(event) = receiver.recv().await {
                window.handle_event(event);
            }
            log::error!("the connection to the daemon has ended");
            window.daemon_lost();
            // it may be hidden behind its tray or menu bar icon
            window.present();
            show_fatal_error(
                &app,
                Some(&window),
                "Mousehole has stopped",
                "The part of Mousehole that runs in the background has ended, so this computer \
                 is no longer connected to the others. Quit and open Mousehole again. If this \
                 keeps happening, start it from a terminal, where it prints the reason.",
            );
        }
    ));
}

#[cfg(target_os = "macos")]
fn setup_macos(app: &Application, window: &Window) {
    // Mousehole keeps running behind its menu bar icon when the window is closed.
    window.connect_close_request(|window| {
        window.set_visible(false);
        glib::Propagation::Stop
    });
    macos_status_item::setup(app, window);

    macos_privacy::request_permissions();
    macos_privacy::watch_accessibility(clone!(
        #[weak]
        app,
        #[weak]
        window,
        move |change| match change {
            macos_privacy::AccessibilityChange::Granted => {
                window.present();
                window.update_input_status();
            }
            macos_privacy::AccessibilityChange::Revoked => {
                log::warn!("Accessibility revoked, quitting so that input is not blocked");
                app.quit();
            }
        }
    ));
}
