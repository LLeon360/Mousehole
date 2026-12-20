//! The icon in the notification area of Windows. Mousehole keeps running behind it when the
//! window is closed, and it shows whether another computer is being controlled and whether game
//! mode is on.
//!
//! An icon cannot take dropped files on Windows, and desktop notifications do not work well there.
//! A small window next to the icon, the [`Card`], does both.

mod card;

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io::Cursor;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::glib::{self, clone};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use self::card::{Card, CardEvent, Content};
use super::drag::{Action, DragWatcher, Pointer};
use super::placement::Rect;
use super::{ControlTarget, GameMode};
use crate::file_actions::file_count;
use crate::window::Window;

const ICON: &[u8] = include_bytes!("../../resources/tray.png");
const ICON_CONTROLLING: &[u8] = include_bytes!("../../resources/tray-controlling.png");
const ICON_GAME_MODE: &[u8] = include_bytes!("../../resources/tray-game-mode.png");

const OPEN: &str = "open";
const SEND_FILES: &str = "send-files";
const GAME_MODE: &str = "game-mode";
const QUIT: &str = "quit";

/// Windows cuts off a tooltip after this many UTF-16 units.
const MAX_TOOLTIP: usize = 127;
/// A longer name is cut off, so that the shortcut after it still fits into the tooltip.
const MAX_NAME: usize = 40;

const DROP_TEXT: &str = "Drop files here to send them to all connected computers";
const NO_COMPUTER_TEXT: &str = "No computer is connected";

/// How often to look whether something is dragged to the icon.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a message stays that closes by itself.
const MESSAGE_TIME: Duration = Duration::from_secs(5);

thread_local! {
    /// The icon belongs to the thread that runs the GTK main loop, which also delivers its
    /// window messages. Dropping it removes it from the notification area.
    ///
    /// Clone the `Rc` before calling Windows: a call can deliver messages that lead back here.
    static TRAY: RefCell<Option<Rc<Tray>>> = const { RefCell::new(None) };
}

enum TrayAction {
    Open,
    SendFiles,
    ToggleGameMode,
    Quit,
}

/// What the card next to the icon is used for now.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// How to return from the computer that is being controlled.
    ReturnNote,
    /// To drop files on, opened by a drag to the icon. [`DragWatcher`] decides when it closes.
    DragArea,
    /// To drop files on, opened from the menu. It stays until it is used or clicked.
    MenuArea,
    /// Closes by itself.
    Message,
}

struct Tray {
    icon: TrayIcon,
    game_mode_item: CheckMenuItem,
    /// `None` if it could not be created. The icon and its menu work without it.
    card: Option<Card>,
    window: glib::WeakRef<Window>,
    remote: RefCell<ControlTarget>,
    game_mode: RefCell<Option<GameMode>>,
    shown: Cell<Option<Shown>>,
    content: RefCell<Content>,
    /// Counts what the card showed, so that a timer does not close something newer.
    shown_count: Cell<u64>,
    watcher: Cell<DragWatcher>,
    /// Where the icon was when the mouse button was pressed. It is only looked up once for each
    /// press, because the Explorer has to answer.
    pressed_icon: Cell<Option<Rect>>,
    was_pressed: Cell<bool>,
}

/// Show the icon, and let the window close to it. Without an icon, closing the window quits.
pub fn setup(app: &adw::Application, window: &Window) {
    let (actions_tx, actions_rx) = async_channel::unbounded();
    let (icon, game_mode_item) = match create(actions_tx) {
        Ok(created) => created,
        Err(e) => {
            log::warn!("no icon in the notification area, closing the window will quit: {e}");
            return;
        }
    };
    let (card_tx, card_rx) = async_channel::unbounded();
    let card = Card::new(card_tx)
        .inspect_err(|e| log::warn!("cannot show notes or take files next to the icon: {e}"))
        .ok();
    let has_card = card.is_some();
    TRAY.set(Some(Rc::new(Tray {
        icon,
        game_mode_item,
        card,
        window: window.downgrade(),
        remote: RefCell::default(),
        game_mode: RefCell::default(),
        shown: Cell::new(None),
        content: RefCell::default(),
        shown_count: Cell::new(0),
        watcher: Cell::new(DragWatcher::new()),
        pressed_icon: Cell::new(None),
        was_pressed: Cell::new(false),
    })));
    app.connect_shutdown(|_| drop(TRAY.take()));

    window.connect_close_request(|window| {
        if tray().is_none_or(|tray| tray.icon.rect().is_none()) {
            // The user cannot click the icon now. `tray-icon` creates it without an error even
            // if the taskbar does not run, and adds it once the taskbar starts.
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
                    TrayAction::SendFiles => match tray() {
                        Some(tray) if tray.card.is_some() => tray.open_area(Shown::MenuArea),
                        _ => window.present(),
                    },
                    TrayAction::ToggleGameMode => {
                        window.toggle_game_mode();
                        // Windows has already changed the check mark. Show the real state until
                        // the daemon confirms the new one.
                        if let Some(tray) = tray() {
                            tray.game_mode_item.set_checked(window.game_mode());
                        }
                    }
                    TrayAction::Quit => app.quit(),
                }
            }
        }
    ));
    if !has_card {
        return;
    }
    glib::spawn_future_local(async move {
        while let Ok(event) = card_rx.recv().await {
            let Some(tray) = tray() else {
                break;
            };
            match event {
                CardEvent::Clicked => tray.hide(),
                CardEvent::Dropped(files) => tray.send_files(files),
                CardEvent::ScreensChanged => tray.show_again(),
            }
        }
    });
    glib::timeout_add_local(POLL_INTERVAL, || {
        let Some(tray) = tray() else {
            return glib::ControlFlow::Break;
        };
        tray.watch_for_drag();
        glib::ControlFlow::Continue
    });
}

fn tray() -> Option<Rc<Tray>> {
    TRAY.with_borrow(Clone::clone)
}

fn create(
    actions: async_channel::Sender<TrayAction>,
) -> Result<(TrayIcon, CheckMenuItem), Box<dyn Error>> {
    let game_mode_item = CheckMenuItem::with_id(GAME_MODE, "Game mode", true, false, None);
    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id(OPEN, "Open Mousehole", true, None),
        &MenuItem::with_id(SEND_FILES, "Send files…", true, None),
        &game_mode_item,
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(QUIT, "Quit Mousehole", true, None),
    ])?;

    // The handlers run inside a window procedure, so they leave the work to the main loop.
    MenuEvent::set_event_handler(Some({
        let actions = actions.clone();
        move |event: MenuEvent| {
            let action = match event.id().as_ref() {
                OPEN => TrayAction::Open,
                SEND_FILES => TrayAction::SendFiles,
                GAME_MODE => TrayAction::ToggleGameMode,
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
        .with_tooltip(tooltip(None, None))
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()?;
    Ok((tray, game_mode_item))
}

/// Update the icon, and open or close the note that says how to return. Does nothing if there is
/// no icon.
pub fn set_remote(remote: ControlTarget) {
    if let Some(tray) = tray() {
        tray.set_remote(remote);
    }
}

pub fn set_game_mode(game_mode: Option<GameMode>) {
    if let Some(tray) = tray() {
        tray.game_mode_item.set_checked(game_mode.is_some());
        if tray.game_mode.replace(game_mode.clone()) != game_mode {
            tray.refresh_icon();
        }
    }
}

pub fn show_message(text: &str) {
    if let Some(tray) = tray() {
        tray.show_message(text.to_string());
    }
}

impl Tray {
    fn set_remote(&self, remote: ControlTarget) {
        if *self.remote.borrow() == remote {
            // Do not open the note again after a click closed it.
            return;
        }
        self.remote.replace(remote.clone());
        self.refresh_icon();

        match remote {
            Some(remote) if crate::prefs::return_hint_enabled() => {
                let text = control_text(&remote);
                self.show(Shown::ReturnNote, text, false);
            }
            // nobody can drop files here now
            Some(_) => self.hide(),
            None if self.shown.get() == Some(Shown::ReturnNote) => self.hide(),
            None => {}
        }
    }

    /// Show in the icon and its tooltip what is controlled and whether game mode is on.
    fn refresh_icon(&self) {
        let (remote, game_mode) = (
            self.remote.borrow().clone(),
            self.game_mode.borrow().clone(),
        );
        let icon = if remote.is_some() {
            ICON_CONTROLLING
        } else if game_mode.is_some() {
            ICON_GAME_MODE
        } else {
            ICON
        };
        let text = tooltip(remote.as_ref(), game_mode.as_ref());
        let updated = decode(icon)
            .and_then(|icon| Ok(self.icon.set_icon(Some(icon))?))
            .and_then(|()| Ok(self.icon.set_tooltip(Some(text))?));
        if let Err(e) = updated {
            log::warn!("could not update the icon in the notification area: {e}");
        }
    }

    /// Where the icon is, or the arrow (^) if Windows hides the icon behind it: the Explorer then
    /// names the place of the arrow. Microsoft does not document this, but Windows 11 does it.
    fn icon_rect(&self) -> Option<Rect> {
        let rect = card::in_real_pixels(|| self.icon.rect())?;
        let (left, top) = (rect.position.x as i32, rect.position.y as i32);
        Some(Rect {
            left,
            top,
            right: left + rect.size.width as i32,
            bottom: top + rect.size.height as i32,
        })
    }

    fn show(&self, shown: Shown, text: String, accepts_files: bool) {
        let content = Content {
            text,
            is_area: matches!(shown, Shown::DragArea | Shown::MenuArea),
            accepts_files,
            dark: adw::StyleManager::default().is_dark(),
        };
        self.shown.set(Some(shown));
        self.shown_count.set(self.shown_count.get() + 1);
        self.content.replace(content);
        self.show_again();
    }

    /// Put the card in its place, if it is open.
    fn show_again(&self) {
        if let (Some(card), Some(_)) = (&self.card, self.shown.get()) {
            card.show(self.content.borrow().clone(), self.icon_rect());
        }
    }

    fn hide(&self) {
        self.shown.set(None);
        self.shown_count.set(self.shown_count.get() + 1);
        if let Some(card) = &self.card {
            card.hide();
        }
    }

    fn show_message(&self, text: String) {
        self.show(Shown::Message, text, false);
        let count = self.shown_count.get();
        glib::timeout_add_local_once(MESSAGE_TIME, move || {
            if let Some(tray) = tray().filter(|tray| tray.shown_count.get() == count) {
                tray.hide();
            }
        });
    }

    fn is_connected(&self) -> bool {
        self.window
            .upgrade()
            .is_some_and(|window| window.has_connected_computer())
    }

    fn open_area(&self, shown: Shown) {
        match (self.is_connected(), shown) {
            (true, Shown::MenuArea) => {
                self.show(shown, format!("{DROP_TEXT}\n\nClick here to close"), true);
            }
            (true, _) => self.show(shown, DROP_TEXT.to_string(), true),
            (false, Shown::DragArea) => self.show(shown, NO_COMPUTER_TEXT.to_string(), false),
            (false, _) => self.show_message(NO_COMPUTER_TEXT.to_string()),
        }
    }

    /// The main window may be hidden, so the card also says what happens.
    fn send_files(&self, files: Vec<PathBuf>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if window.has_connected_computer() {
            self.show_message(format!(
                "Sending {} to all connected computers",
                file_count(files.len())
            ));
            window.send_files_to_all(files);
        } else {
            self.show_message(format!("Nothing was sent. {NO_COMPUTER_TEXT}."));
        }
    }

    fn watch_for_drag(&self) {
        let mut watcher = self.watcher.get();
        let free = matches!(self.shown.get(), None | Some(Shown::DragArea));
        if !free || self.remote.borrow().is_some() {
            watcher.reset();
            self.watcher.set(watcher);
            return;
        }
        let pressed = card::button_pressed();
        if pressed && !self.was_pressed.get() {
            self.pressed_icon.set(self.icon_rect());
        }
        self.was_pressed.set(pressed);
        let pointer = if pressed {
            self.pointer()
        } else {
            Pointer::Elsewhere
        };
        let now = Duration::from_micros(glib::monotonic_time().unsigned_abs());
        let action = watcher.poll(now, pressed, pointer);
        self.watcher.set(watcher);
        match action {
            Some(Action::Open) => self.open_area(Shown::DragArea),
            Some(Action::Close) => self.hide(),
            None => {}
        }
    }

    fn pointer(&self) -> Pointer {
        let Some((x, y)) = card::pointer_position() else {
            return Pointer::Elsewhere;
        };
        let on_icon = self
            .pressed_icon
            .get()
            .is_some_and(|icon| icon.contains(x, y));
        let area = match self.shown.get() {
            Some(_) => self.card.as_ref(),
            None => None,
        };
        if on_icon {
            Pointer::OnIcon
        } else if area.is_some_and(|card| card.contains((x, y))) {
            Pointer::OnArea
        } else {
            Pointer::Elsewhere
        }
    }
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

/// Which computer is being controlled and how to return.
fn control_text((name, bind): &(String, String)) -> String {
    let short = cut_off(name, MAX_NAME);
    let dots = if short.len() < name.len() { "…" } else { "" };
    // What other systems call Meta is the Windows key here.
    let bind = bind.replace("Meta", "Win");
    format!("Controlling {short}{dots}\nPress {bind} to return")
}

fn tooltip(remote: Option<&(String, String)>, game_mode: Option<&GameMode>) -> String {
    let text = match (remote, game_mode) {
        (Some(remote), _) => control_text(remote),
        (None, Some(game_mode)) => game_mode.text(),
        (None, None) => "Mousehole".to_string(),
    };
    cut_off(&text, MAX_TOOLTIP).to_string()
}

/// The beginning of `text` that has at most `max` UTF-16 units.
fn cut_off(text: &str, max: usize) -> &str {
    let mut length = 0;
    let end = text.char_indices().find(|(_, c)| {
        length += c.len_utf16();
        length > max
    });
    end.map_or(text, |(index, _)| &text[..index])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_can_be_decoded() {
        for png in [ICON, ICON_CONTROLLING, ICON_GAME_MODE] {
            decode(png).unwrap();
        }
    }

    #[test]
    fn tooltip_names_the_controlled_computer_and_fits() {
        assert_eq!(tooltip(None, None), "Mousehole");
        let remote = ("laptop".to_string(), "LeftCtrl+LeftAlt".to_string());
        assert_eq!(
            tooltip(Some(&remote), None),
            "Controlling laptop\nPress LeftCtrl+LeftAlt to return"
        );
        let long = ("💻".repeat(100), "x".repeat(200));
        assert!(tooltip(Some(&long), None).encode_utf16().count() <= MAX_TOOLTIP);
    }

    #[test]
    fn tooltip_shows_game_mode_unless_another_computer_is_controlled() {
        let game_mode = GameMode {
            shortcut: Some("Ctrl+Alt+0".to_string()),
        };
        assert_eq!(
            tooltip(None, Some(&game_mode)),
            "Game mode is on. Press Ctrl+Alt+0 to turn it off."
        );
        let remote = ("laptop".to_string(), "Ctrl+Alt+1".to_string());
        assert!(tooltip(Some(&remote), Some(&game_mode)).starts_with("Controlling laptop"));
    }

    #[test]
    fn a_long_name_leaves_room_for_the_shortcut() {
        let bind = "LeftCtrl+LeftShift+LeftMeta+LeftAlt";
        for name in ["n".repeat(100), "💻".repeat(100)] {
            let text = tooltip(Some(&(name, bind.to_string())), None);
            assert!(text.ends_with("…\nPress LeftCtrl+LeftShift+LeftWin+LeftAlt to return"));
        }
    }
}
