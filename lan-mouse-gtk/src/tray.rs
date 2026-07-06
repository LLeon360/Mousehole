//! Linux system tray (StatusNotifierItem / AppIndicator) reflecting whether
//! control (pointer/keyboard) is currently on a remote machine.
//!
//! The in-app toast and desktop notification fire at the *moment*
//! control crosses, but once the pointer is on another machine the Mousehole
//! window is backgrounded and those cues fade. A tray item is the persistent,
//! window-independent surface: it sits in the panel and "glows"
//! ([`Status::NeedsAttention`] + an attention overlay) for as long as control
//! is remote, naming the machine and the release bind in its tooltip.
//!
//! Implemented over the freedesktop StatusNotifierItem spec via `ksni` (pure
//! Rust, no libdbus). The SNI service runs on a dedicated thread that owns a
//! tokio runtime (the portal stack pulls `zbus` onto its tokio feature, and
//! feature unification gives one shared `zbus` build, so the tray must use a
//! tokio reactor). Control-location updates are pushed to that thread over an
//! `async-channel`; conversely, menu/activation callbacks fire on the SNI
//! thread and are marshalled back onto the GTK main loop over another channel.
//!
//! Best effort: if there is no StatusNotifierHost (e.g. bare GNOME without the
//! AppIndicator extension), [`setup`] logs and returns — the toast/notification
//! remain the primary cues.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::glib;
use ksni::menu::StandardItem;
use ksni::{Category, MenuItem, Status, ToolTip, Tray, TrayMethods};

use crate::window::Window;

/// Current control location pushed to the tray thread: `Some((device, bind))`
/// while remote, `None` when local.
type ControlUpdate = Option<(String, String)>;

thread_local! {
    /// Channel to the tray service thread, owned by the GTK main thread. `None`
    /// until [`setup`] runs (or if the tray thread couldn't be started).
    static TRAY_UPDATES: RefCell<Option<async_channel::Sender<ControlUpdate>>> =
        const { RefCell::new(None) };
}

/// Named icon shown in the panel. `input-mouse` is a standard freedesktop icon
/// present in common themes (Breeze, Adwaita), keeping the item recognizable
/// even before the app's own icon is installed into the icon theme.
const BASE_ICON: &str = "input-mouse";

/// Overlay badge drawn on top of [`BASE_ICON`] while control is remote — the
/// "glow" that flags, at a glance, that this machine is driving another.
const ATTENTION_OVERLAY: &str = "emblem-important";

/// Actions raised from the tray (menu clicks / left-click activation), which
/// run on the SNI service thread and are forwarded to the GTK main loop.
enum TrayAction {
    Show,
    Quit,
}

/// SNI model. `remote` is `Some((device_name, release_bind))` while control is
/// on another machine, `None` when it is local.
struct ControlTray {
    remote: ControlUpdate,
    actions: async_channel::Sender<TrayAction>,
}

/// Tooltip `(title, description)` for the current control location. Pure so it
/// can be unit-tested without a D-Bus / SNI host.
fn tool_tip_text(remote: Option<&(String, String)>) -> (String, String) {
    match remote {
        Some((name, bind)) => (
            format!("Controlling {name}"),
            format!("Press {bind} to return control to this machine"),
        ),
        None => (
            "Mousehole".to_string(),
            "Control is on this machine".to_string(),
        ),
    }
}

/// SNI status for the current control location: emphasized while remote.
fn control_status(is_remote: bool) -> Status {
    if is_remote {
        Status::NeedsAttention
    } else {
        Status::Active
    }
}

impl Tray for ControlTray {
    fn id(&self) -> String {
        "dev.leonliu.Mousehole".into()
    }

    fn title(&self) -> String {
        "Mousehole".into()
    }

    fn category(&self) -> Category {
        Category::ApplicationStatus
    }

    fn icon_name(&self) -> String {
        BASE_ICON.into()
    }

    // Keep the same glyph under NeedsAttention (hosts fall back to this when set)
    // so the item stays recognizable; the overlay below supplies the emphasis.
    fn attention_icon_name(&self) -> String {
        BASE_ICON.into()
    }

    fn overlay_icon_name(&self) -> String {
        if self.remote.is_some() {
            ATTENTION_OVERLAY.into()
        } else {
            String::new()
        }
    }

    fn status(&self) -> Status {
        control_status(self.remote.is_some())
    }

    fn tool_tip(&self) -> ToolTip {
        let (title, description) = tool_tip_text(self.remote.as_ref());
        ToolTip {
            icon_name: BASE_ICON.into(),
            icon_pixmap: Vec::new(),
            title,
            description,
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.try_send(TrayAction::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open Mousehole".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.try_send(TrayAction::Show);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit Mousehole".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.try_send(TrayAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Spawn the tray on its own tokio thread and start draining its menu actions
/// on the GTK main loop. Idempotent: a second call while the tray is live is a
/// no-op (GTK may re-activate the application).
pub fn setup(app: &adw::Application, window: &Window) {
    if TRAY_UPDATES.with(|t| t.borrow().is_some()) {
        return;
    }

    let (action_tx, action_rx) = async_channel::unbounded::<TrayAction>();
    let (update_tx, update_rx) = async_channel::unbounded::<ControlUpdate>();

    let spawned = std::thread::Builder::new()
        .name("mousehole-tray".into())
        .spawn(move || {
            // A single-threaded runtime is enough for one SNI service plus one
            // update channel; `enable_all` still provides the I/O reactor that
            // zbus needs.
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    log::warn!("tray runtime unavailable: {err}");
                    return;
                }
            };
            runtime.block_on(async move {
                let tray = ControlTray {
                    remote: None,
                    actions: action_tx,
                };
                let handle = match tray.spawn().await {
                    Ok(handle) => handle,
                    Err(err) => {
                        // No StatusNotifierHost — the tray is a best-effort
                        // enhancement, so degrade gracefully.
                        log::warn!("control-location tray unavailable (no SNI host?): {err}");
                        return;
                    }
                };
                log::debug!("control-location tray ready");
                // Apply control-location updates until the app shuts down and
                // the sender is dropped.
                while let Ok(remote) = update_rx.recv().await {
                    handle
                        .update(move |tray: &mut ControlTray| tray.remote = remote)
                        .await;
                }
            });
        });
    if spawned.is_err() {
        log::warn!("failed to spawn tray thread; control-location tray disabled");
        return;
    }
    TRAY_UPDATES.with(|t| *t.borrow_mut() = Some(update_tx));

    let app = app.downgrade();
    let window = window.downgrade();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(action) = action_rx.recv().await {
            match action {
                TrayAction::Show => {
                    if let Some(window) = window.upgrade() {
                        window.present();
                    }
                }
                TrayAction::Quit => {
                    if let Some(app) = app.upgrade() {
                        app.quit();
                    }
                }
            }
        }
    });
}

/// Reflect the current control location in the tray. `None` clears
/// the remote "glow"; `Some((device_name, release_bind))` shows control is on
/// `device_name`. No-op when the tray failed to initialize.
pub fn set_remote(remote: ControlUpdate) {
    TRAY_UPDATES.with(|t| {
        if let Some(tx) = t.borrow().as_ref() {
            let _ = tx.try_send(remote);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_control_emphasizes_and_names_the_target() {
        let remote = ("workstation".to_string(), "LeftCtrl+LeftAlt".to_string());
        let (title, description) = tool_tip_text(Some(&remote));
        assert_eq!(title, "Controlling workstation");
        assert!(description.contains("LeftCtrl+LeftAlt"));
        assert_eq!(control_status(true), Status::NeedsAttention);
    }

    #[test]
    fn local_control_is_calm_and_generic() {
        let (title, description) = tool_tip_text(None);
        assert_eq!(title, "Mousehole");
        assert!(!description.is_empty());
        assert_eq!(control_status(false), Status::Active);
    }
}
