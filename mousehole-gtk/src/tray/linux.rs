//! The Linux tray icon. It shows whether another computer is being controlled, which stays
//! visible when the window is hidden.
//!
//! The icon is a StatusNotifierItem, provided by `ksni`. It runs on a thread with its own
//! tokio runtime: `ashpd` enables the tokio support of `zbus` for the whole build, so the
//! `zbus` inside `ksni` needs a tokio reactor too, and the GTK main loop is not one.
//! Channels carry updates to that thread and clicks back.
//!
//! Desktops without a StatusNotifierItem host, such as GNOME without an extension, show no
//! icon.

use std::cell::RefCell;

use adw::prelude::*;
use gtk::glib;
use ksni::menu::StandardItem;
use ksni::{Category, MenuItem, Status, ToolTip, Tray, TrayMethods};

use crate::window::Window;

/// The name of the computer being controlled and the shortcut that returns control, or
/// `None` while this computer has control.
type ControlTarget = Option<(String, String)>;

thread_local! {
    /// Set on the GTK main thread once the tray thread runs.
    static TRAY_UPDATES: RefCell<Option<async_channel::Sender<ControlTarget>>> =
        const { RefCell::new(None) };
}

/// A standard icon, because the icon of Mousehole is only in the icon theme if the app was
/// installed with it.
const BASE_ICON: &str = "input-mouse";

/// Drawn on top of [`BASE_ICON`] while another computer is being controlled.
const ATTENTION_OVERLAY: &str = "emblem-important";

enum TrayAction {
    Show,
    Quit,
}

struct ControlTray {
    remote: ControlTarget,
    actions: async_channel::Sender<TrayAction>,
}

/// The title and description of the tooltip.
fn tool_tip_text(remote: Option<&(String, String)>) -> (String, String) {
    match remote {
        Some((name, bind)) => (
            format!("Controlling {name}"),
            format!("Press {bind} to return to this computer"),
        ),
        None => (
            "Mousehole".to_string(),
            "The keyboard and mouse control this computer".to_string(),
        ),
    }
}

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

    // Shown instead of `icon_name` while the status is `NeedsAttention`.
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

/// Show the tray icon, unless it is already there.
pub fn setup(app: &adw::Application, window: &Window) {
    if TRAY_UPDATES.with(|t| t.borrow().is_some()) {
        return;
    }

    let (action_tx, action_rx) = async_channel::unbounded::<TrayAction>();
    let (update_tx, update_rx) = async_channel::unbounded::<ControlTarget>();

    let spawned = std::thread::Builder::new()
        .name("mousehole-tray".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    log::warn!("no tray icon: {err}");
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
                        log::warn!("no tray icon: {err}");
                        return;
                    }
                };
                while let Ok(remote) = update_rx.recv().await {
                    handle
                        .update(move |tray: &mut ControlTray| tray.remote = remote)
                        .await;
                }
            });
        });
    if spawned.is_err() {
        log::warn!("no tray icon: could not start its thread");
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

/// Update the icon. Does nothing if there is none.
pub fn set_remote(remote: ControlTarget) {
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
    fn controlling_another_computer_needs_attention() {
        let remote = ("workstation".to_string(), "LeftCtrl+LeftAlt".to_string());
        let (title, description) = tool_tip_text(Some(&remote));
        assert_eq!(title, "Controlling workstation");
        assert!(description.contains("LeftCtrl+LeftAlt"));
        assert_eq!(control_status(true), Status::NeedsAttention);
    }

    #[test]
    fn controlling_this_computer_is_the_normal_state() {
        let (title, description) = tool_tip_text(None);
        assert_eq!(title, "Mousehole");
        assert!(!description.is_empty());
        assert_eq!(control_status(false), Status::Active);
    }
}
