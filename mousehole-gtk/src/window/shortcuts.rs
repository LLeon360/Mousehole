//! The keyboard shortcuts in the settings.

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;
use mousehole_ipc::{ClientHandle, FrontendRequest, Position, Shortcut, ShortcutSettings};

use super::Window;
use crate::{
    client_object::ClientObject,
    layout::EDGES,
    shortcut_button::{ShortcutButton, ShortcutInput, shortcut_label},
};

/// Most capture backends on Linux only see the keyboard while another computer is controlled.
const DESCRIPTION: &str = if cfg!(target_os = "linux") {
    "Switch computers without moving the mouse. On Linux, they only work while you control another \
     computer."
} else {
    "Switch computers without moving the mouse. A computer has the same shortcut on all of them."
};

/// What a shortcut is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    ThisComputer,
    Client(ClientHandle),
    Position(Position),
    GameMode,
}

/// The rows in the settings.
pub struct ShortcutRows {
    enabled: gtk::Switch,
    own: (adw::ActionRow, ShortcutButton),
    clients: Vec<(ClientHandle, adw::ActionRow, ShortcutButton)>,
    /// for all positions, closed at first because most people do not need them
    positions: adw::ExpanderRow,
    position_buttons: Vec<(Position, ShortcutButton)>,
    game_mode: (adw::ActionRow, ShortcutButton),
}

impl Window {
    pub(super) fn setup_shortcuts(&self) {
        let group = self.imp().shortcuts_group.get();
        group.set_description(Some(DESCRIPTION));

        let enabled = gtk::Switch::builder()
            .valign(gtk::Align::Center)
            .active(true)
            .build();
        let enabled_row = adw::ActionRow::builder()
            .title("Use shortcuts")
            .activatable_widget(&enabled)
            .build();
        enabled_row.add_suffix(&enabled);
        enabled.connect_active_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |switch| {
                let current = window.imp().shortcut_settings.borrow().clone();
                if current.enabled != switch.is_active() {
                    window.request(FrontendRequest::SetShortcuts(ShortcutSettings {
                        enabled: switch.is_active(),
                        ..current
                    }));
                }
            }
        ));
        group.add(&enabled_row);

        let own = self.shortcut_row("This computer", Target::ThisComputer);
        let positions = adw::ExpanderRow::builder()
            .title("Screen edges")
            .subtitle("Go to whichever computer is on that side")
            .build();
        let position_buttons = EDGES
            .into_iter()
            .map(|pos| {
                let (row, button) = self.shortcut_row(edge_name(pos), Target::Position(pos));
                positions.add_row(&row);
                (pos, button)
            })
            .collect();
        let game_mode = self.shortcut_row("Game mode", Target::GameMode);
        game_mode.0.set_subtitle(
            "Keeps the mouse on this computer and leaves all other shortcuts to the game, until you \
             press this again",
        );
        self.imp().shortcut_rows.replace(Some(ShortcutRows {
            enabled,
            own,
            clients: vec![],
            positions,
            position_buttons,
            game_mode,
        }));
        self.add_shortcut_rows();
        self.refresh_shortcuts();
    }

    fn shortcut_row(&self, title: &str, target: Target) -> (adw::ActionRow, ShortcutButton) {
        let button = ShortcutButton::new(clone!(
            #[weak(rename_to = window)]
            self,
            move |input| match input {
                ShortcutInput::Started => window.request(FrontendRequest::PauseShortcuts(true)),
                ShortcutInput::Stopped => window.request(FrontendRequest::PauseShortcuts(false)),
                ShortcutInput::Chosen(shortcut) => window.choose_shortcut(target, shortcut),
                ShortcutInput::Rejected(error) => {
                    let message = error.to_string();
                    let (first, rest) = message.split_at(1);
                    window.show_toast(&format!("{}{rest}", first.to_uppercase()));
                }
            }
        ));
        let row = adw::ActionRow::builder()
            // a name can contain characters that have a meaning in markup
            .use_markup(false)
            .title(title)
            .activatable_widget(button.widget())
            .build();
        row.add_suffix(button.widget());
        (row, button)
    }

    /// Add the rows to the group in their order, after the switch. Those of the clients change.
    fn add_shortcut_rows(&self) {
        let group = self.imp().shortcuts_group.get();
        let rows = self.imp().shortcut_rows.borrow();
        let Some(rows) = rows.as_ref() else { return };
        group.add(&rows.own.0);
        for (_, row, _) in &rows.clients {
            group.add(row);
        }
        group.add(&rows.positions);
        group.add(&rows.game_mode.0);
    }

    fn remove_shortcut_rows(&self) {
        let group = self.imp().shortcuts_group.get();
        let rows = self.imp().shortcut_rows.borrow();
        let Some(rows) = rows.as_ref() else { return };
        group.remove(&rows.own.0);
        for (_, row, _) in &rows.clients {
            group.remove(row);
        }
        group.remove(&rows.positions);
        group.remove(&rows.game_mode.0);
    }

    pub(super) fn set_shortcuts(&self, settings: ShortcutSettings) {
        self.imp().shortcut_settings.replace(settings);
        crate::tray::set_game_mode(self.game_mode(), self.game_mode_shortcut());
        // the layout shows the shortcuts too, and refreshes the settings
        self.refresh_layout();
    }

    /// Show the shortcuts in use. Needed after every change to them, or to the name or number of
    /// clients.
    pub(super) fn refresh_shortcuts(&self) {
        let names: Vec<(ClientHandle, String)> = self
            .clients()
            .iter::<ClientObject>()
            .flatten()
            .map(|client| (client.handle(), self.target_name(client.handle())))
            .collect();
        let listed = match self.imp().shortcut_rows.borrow().as_ref() {
            Some(rows) => rows
                .clients
                .iter()
                .map(|(handle, ..)| *handle)
                .eq(names.iter().map(|(handle, _)| *handle)),
            None => return,
        };
        if !listed {
            let clients = names
                .iter()
                .map(|(handle, name)| {
                    let (row, button) = self.shortcut_row(name, Target::Client(*handle));
                    (*handle, row, button)
                })
                .collect();
            self.remove_shortcut_rows();
            if let Some(rows) = self.imp().shortcut_rows.borrow_mut().as_mut() {
                rows.clients = clients;
            }
            self.add_shortcut_rows();
        }

        let settings = self.imp().shortcut_settings.borrow().clone();
        let of_clients = self.imp().client_shortcuts.borrow();
        let rows = self.imp().shortcut_rows.borrow();
        let Some(rows) = rows.as_ref() else { return };
        rows.enabled.set_active(settings.enabled);
        rows.own.1.show(settings.home);
        rows.game_mode.1.show(settings.game_mode);
        for ((handle, row, button), (_, name)) in rows.clients.iter().zip(&names) {
            row.set_title(name);
            button.show(of_clients.get(handle).copied().flatten());
        }
        for (pos, button) in &rows.position_buttons {
            button.show(settings.positions.get(pos).copied());
        }
        for widget in [
            rows.own.0.upcast_ref::<gtk::Widget>(),
            rows.positions.upcast_ref(),
            rows.game_mode.0.upcast_ref(),
        ]
        .into_iter()
        .chain(rows.clients.iter().map(|(_, row, _)| row.upcast_ref()))
        {
            widget.set_sensitive(settings.enabled);
        }
    }

    /// Use a shortcut for `target`. If it did something else before, it does not any more.
    fn choose_shortcut(&self, target: Target, shortcut: Option<Shortcut>) {
        let previous = shortcut
            .and_then(|s| self.target_of(s))
            .filter(|previous| *previous != target);
        if let Some(previous) = previous {
            self.request_shortcut(previous, None);
        }
        self.request_shortcut(target, shortcut);
        if let (Some(previous), Some(shortcut)) = (previous, shortcut) {
            self.show_toast(&format!(
                "{} was used for {}, which has no shortcut now",
                shortcut_label(&shortcut.to_string()),
                self.describe(previous)
            ));
        }
    }

    fn request_shortcut(&self, target: Target, shortcut: Option<Shortcut>) {
        if let Target::Client(handle) = target {
            self.request(FrontendRequest::SetClientShortcut(handle, shortcut));
            return;
        }
        // The daemon confirms this later, but a second request may follow before.
        let settings = {
            let mut settings = self.imp().shortcut_settings.borrow_mut();
            match target {
                Target::ThisComputer => settings.home = shortcut,
                Target::GameMode => settings.game_mode = shortcut,
                Target::Position(pos) => {
                    match shortcut {
                        Some(shortcut) => settings.positions.insert(pos, shortcut),
                        None => settings.positions.remove(&pos),
                    };
                }
                Target::Client(_) => {}
            }
            settings.clone()
        };
        self.request(FrontendRequest::SetShortcuts(settings));
    }

    fn target_of(&self, shortcut: Shortcut) -> Option<Target> {
        let settings = self.imp().shortcut_settings.borrow();
        if settings.home == Some(shortcut) {
            return Some(Target::ThisComputer);
        }
        if settings.game_mode == Some(shortcut) {
            return Some(Target::GameMode);
        }
        let position = settings.positions.iter().find(|(_, s)| **s == shortcut);
        if let Some((pos, _)) = position {
            return Some(Target::Position(*pos));
        }
        let of_clients = self.imp().client_shortcuts.borrow();
        of_clients
            .iter()
            .find(|(_, s)| **s == Some(shortcut))
            .map(|(handle, _)| Target::Client(*handle))
    }

    fn describe(&self, target: Target) -> String {
        match target {
            Target::ThisComputer => "this computer".to_string(),
            Target::Client(handle) => self.target_name(handle),
            Target::Position(pos) => format!("the {} edge", edge_name(pos).to_lowercase()),
            Target::GameMode => "game mode".to_string(),
        }
    }

    fn target_name(&self, handle: ClientHandle) -> String {
        self.client_by_handle(handle)
            .and_then(|client| client.display_name())
            .unwrap_or_else(|| "Unnamed computer".to_string())
    }

    pub(super) fn game_mode_shortcut(&self) -> Option<String> {
        let shortcut = self.imp().shortcut_settings.borrow().game_mode;
        self.layout_label(shortcut)
    }

    /// The text for a shortcut in the layout, if it can be used.
    pub(super) fn layout_label(&self, shortcut: Option<Shortcut>) -> Option<String> {
        let enabled = self.imp().shortcut_settings.borrow().enabled;
        shortcut
            .filter(|_| enabled)
            .map(|s| shortcut_label(&s.to_string()))
    }
}

fn edge_name(pos: Position) -> &'static str {
    match pos {
        Position::Left => "Left",
        Position::Right => "Right",
        Position::Top => "Top",
        Position::Bottom => "Bottom",
    }
}
