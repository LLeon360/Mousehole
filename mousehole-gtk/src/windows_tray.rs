//! The icon in the notification area of Windows. Mousehole keeps running behind it when the
//! window is closed, and it shows whether another computer is being controlled.

use std::cell::RefCell;
use std::error::Error;
use std::io::Cursor;

use adw::prelude::*;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::glib::{self, clone};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// The name of the computer being controlled and the shortcut that returns control, or
/// `None` while this computer has control.
type ControlTarget = Option<(String, String)>;

const ICON: &[u8] = include_bytes!("../resources/tray.png");
const ICON_CONTROLLING: &[u8] = include_bytes!("../resources/tray-controlling.png");

const OPEN: &str = "open";
const QUIT: &str = "quit";

/// Windows cuts off a tooltip after this many UTF-16 units.
const MAX_TOOLTIP: usize = 127;

thread_local! {
    /// The icon belongs to the thread that runs the GTK main loop, which also delivers its
    /// window messages. Dropping it removes it from the notification area.
    static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
}

enum TrayAction {
    Open,
    Quit,
}

/// Show the icon, and let the window close to it. Without an icon, closing the window quits.
pub fn setup(app: &adw::Application, window: &gtk::Window) {
    let (actions_tx, actions_rx) = async_channel::unbounded();
    let tray = match create(actions_tx) {
        Ok(tray) => tray,
        Err(e) => {
            log::warn!("no icon in the notification area, closing the window will quit: {e}");
            return;
        }
    };
    TRAY.set(Some(tray));
    app.connect_shutdown(|_| TRAY.set(None));

    window.connect_close_request(|window| {
        if !is_shown() {
            return glib::Propagation::Proceed;
        }
        window.set_visible(false);
        glib::Propagation::Stop
    });

    glib::spawn_future_local(clone!(
        #[weak]
        app,
        #[weak]
        window,
        async move {
            while let Ok(action) = actions_rx.recv().await {
                match action {
                    TrayAction::Open => window.present(),
                    TrayAction::Quit => app.quit(),
                }
            }
        }
    ));
}

fn create(actions: async_channel::Sender<TrayAction>) -> Result<TrayIcon, Box<dyn Error>> {
    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id(OPEN, "Open Mousehole", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(QUIT, "Quit Mousehole", true, None),
    ])?;

    // The handlers run inside a window procedure, so they leave the work to the main loop.
    MenuEvent::set_event_handler(Some({
        let actions = actions.clone();
        move |event: MenuEvent| {
            let action = match event.id().as_ref() {
                OPEN => TrayAction::Open,
                QUIT => TrayAction::Quit,
                _ => return,
            };
            let _ = actions.try_send(action);
        }
    }));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = actions.try_send(TrayAction::Open);
        }
    }));

    let tray = TrayIconBuilder::new()
        .with_icon(decode(ICON)?)
        .with_tooltip(tooltip(None))
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    Ok(tray)
}

/// Whether the user can click the icon now. `tray-icon` creates it without an error even if
/// the taskbar does not run, and adds it once the taskbar starts.
fn is_shown() -> bool {
    TRAY.with_borrow(|tray| tray.as_ref().is_some_and(|tray| tray.rect().is_some()))
}

/// Update the icon. Does nothing if there is none.
pub fn set_remote(remote: ControlTarget) {
    TRAY.with_borrow(|tray| {
        let Some(tray) = tray else {
            return;
        };
        let icon = if remote.is_some() {
            ICON_CONTROLLING
        } else {
            ICON
        };
        let updated = decode(icon)
            .and_then(|icon| Ok(tray.set_icon(Some(icon))?))
            .and_then(|()| Ok(tray.set_tooltip(Some(tooltip(remote.as_ref())))?));
        if let Err(e) = updated {
            log::warn!("could not update the icon in the notification area: {e}");
        }
    });
}

fn decode(png: &'static [u8]) -> Result<Icon, Box<dyn Error>> {
    let image = Pixbuf::from_read(Cursor::new(png))?;
    let (width, height) = (image.width() as u32, image.height() as u32);
    Ok(Icon::from_rgba(
        image.read_pixel_bytes().to_vec(),
        width,
        height,
    )?)
}

fn tooltip(remote: Option<&(String, String)>) -> String {
    let text = match remote {
        Some((name, bind)) => format!("Controlling {name}\nPress {bind} to return"),
        None => "Mousehole".to_string(),
    };
    let mut length = 0;
    text.chars()
        .take_while(|c| {
            length += c.len_utf16();
            length <= MAX_TOOLTIP
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_can_be_decoded() {
        for png in [ICON, ICON_CONTROLLING] {
            decode(png).unwrap();
        }
    }

    #[test]
    fn tooltip_names_the_controlled_computer_and_fits() {
        assert_eq!(tooltip(None), "Mousehole");
        let remote = ("laptop".to_string(), "LeftCtrl+LeftAlt".to_string());
        assert_eq!(
            tooltip(Some(&remote)),
            "Controlling laptop\nPress LeftCtrl+LeftAlt to return"
        );
        let long = ("💻".repeat(100), String::new());
        assert!(tooltip(Some(&long)).encode_utf16().count() <= MAX_TOOLTIP);
    }
}
