//! The keyboard shortcuts in the settings.

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;
use mousehole_ipc::{
    ClientHandle, FrontendRequest, Shortcut, ShortcutScheme, ShortcutSettings, Slot, SystemLock,
};

use super::{Window, help::help_button};
use crate::{
    client_object::ClientObject,
    shortcut_button::{ShortcutButton, ShortcutInput, shortcut_label},
};

/// Most capture backends on Linux only see the keyboard while another computer is controlled.
const DESCRIPTION: &str = if cfg!(target_os = "linux") {
    "Switch computers without moving the mouse. On Linux, they only work while you control another \
     computer."
} else {
    "Switch computers without moving the mouse."
};

/// The places that have a row, with their titles.
const PLACES: [(Slot, &str); 9] = [
    (Slot::MIDDLE, "Middle"),
    (Slot::LEFT, "Left"),
    (Slot::RIGHT, "Right"),
    (Slot::TOP, "Top"),
    (Slot::BOTTOM, "Bottom"),
    // the corners start without a shortcut
    (Slot::new(-1, -1), "Top left"),
    (Slot::new(1, -1), "Top right"),
    (Slot::new(-1, 1), "Bottom left"),
    (Slot::new(1, 1), "Bottom right"),
];

/// What a shortcut is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    ThisComputer,
    Client(ClientHandle),
    Place(Slot),
    GameMode,
    LockAll,
}

impl Target {
    /// Whether a shortcut cannot do both, because both are in use at the same time.
    fn excludes(self, other: Self) -> bool {
        let scheme = |target| match target {
            Self::ThisComputer | Self::Client(_) => Some(ShortcutScheme::Computer),
            Self::Place(_) => Some(ShortcutScheme::Position),
            Self::GameMode | Self::LockAll => None,
        };
        match (scheme(self), scheme(other)) {
            (Some(one), Some(two)) => one == two,
            _ => true,
        }
    }
}

/// The rows in the settings.
pub struct ShortcutRows {
    enabled: gtk::Switch,
    by_computer: (adw::ActionRow, gtk::CheckButton),
    by_position: (adw::ActionRow, gtk::CheckButton),
    shared_map: (adw::ActionRow, gtk::Switch),
    own: (adw::ActionRow, ShortcutButton),
    clients: Vec<(ClientHandle, adw::ActionRow, ShortcutButton)>,
    places: Vec<(Slot, adw::ActionRow, ShortcutButton)>,
    game_mode: (adw::ActionRow, ShortcutButton),
    lock_all: (adw::ActionRow, ShortcutButton),
    system_lock: adw::ComboRow,
}

fn choice_row(title: &str, subtitle: &str) -> (adw::ActionRow, gtk::CheckButton) {
    let check = gtk::CheckButton::builder()
        .valign(gtk::Align::Center)
        .build();
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable_widget(&check)
        .build();
    row.add_prefix(&check);
    (row, check)
}

impl Window {
    pub(super) fn setup_shortcuts(&self) {
        let group = self.imp().shortcuts_group.get();
        group.set_description(Some(DESCRIPTION));
        group.set_header_suffix(Some(&help_button(
            "shortcuts",
            "For each computer: every computer has a number, and Ctrl+Alt with that number moves \
             control to it. The number stays the same when you move the computer in the \
             arrangement.\n\nFor each position: Ctrl+Alt with an arrow key moves control to the \
             computer on that side of the middle, and Ctrl+Alt+1 to the one in the middle. For \
             example, Ctrl+Alt+Left goes to the computer on the left.",
        )));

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

        let by_computer = choice_row(
            "A shortcut for each computer",
            "It goes to that computer, wherever it is in the arrangement",
        );
        let by_position = choice_row(
            "A shortcut for each position",
            "It goes to whichever computer is there",
        );
        by_position.1.set_group(Some(&by_computer.1));
        group.add(&by_computer.0);
        group.add(&by_position.0);
        for ((_, check), scheme) in [
            (&by_computer, ShortcutScheme::Computer),
            (&by_position, ShortcutScheme::Position),
        ] {
            check.connect_toggled(clone!(
                #[weak(rename_to = window)]
                self,
                move |check| {
                    if check.is_active() {
                        window.change_shortcut_settings(|s| s.choose_scheme(scheme));
                    }
                }
            ));
        }

        let shared_switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
        let shared_row = adw::ActionRow::builder()
            .title("Shared desk map")
            .activatable_widget(&shared_switch)
            .build();
        shared_row.add_suffix(&help_button(
            "the shared desk map",
            "On: all computers show one arrangement. Moving a computer on one of them moves it on \
             all, and a position means the same computer on every keyboard.\n\nOff: each \
             computer keeps its own arrangement, with positions relative to itself.",
        ));
        shared_row.add_suffix(&shared_switch);
        shared_switch.connect_active_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |switch| {
                let shared = switch.is_active();
                window.change_shortcut_settings(|s| s.shared_desk_map = shared);
            }
        ));
        group.add(&shared_row);

        let targets = self.imp().shortcut_targets_group.get();
        let own = self.shortcut_row("This computer", Target::ThisComputer);
        targets.add(&own.0);
        let places = PLACES
            .into_iter()
            .map(|(slot, title)| {
                let (row, button) = self.shortcut_row(title, Target::Place(slot));
                targets.add(&row);
                (slot, row, button)
            })
            .collect();
        let lock_all = self.shortcut_row("Lock all computers", Target::LockAll);
        lock_all
            .0
            .set_subtitle("Locks this screen and those of all connected computers");
        let system_lock = adw::ComboRow::builder()
            .title("Lock all with the usual lock keys")
            .subtitle("One press when you get up locks every computer")
            .model(&gtk::StringList::new(&[
                "Off",
                "Windows+L",
                "Control+Command+Q",
                "Both",
            ]))
            .build();
        system_lock.add_suffix(&help_button(
            "locking all computers",
            "Windows+L is for PC keyboards and Control+Command+Q for Mac keyboards. With a key \
             chosen here, pressing it locks that computer and every connected one, so it can no \
             longer lock a single computer. The choice is the same on all computers.\n\nYou can \
             also give locking all computers its own shortcut below.",
        ));
        system_lock.connect_selected_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |row| {
                let Some(&choice) = SystemLock::ALL.get(row.selected() as usize) else {
                    return;
                };
                window.change_shortcut_settings(|s| s.system_lock = choice);
            }
        ));
        self.imp().lock_group.add(&system_lock);
        self.imp().lock_group.add(&lock_all.0);
        let game_mode = self.shortcut_row("Game mode", Target::GameMode);
        game_mode.0.set_subtitle(
            "While on, the mouse stays on this computer, other computers cannot control it, and the \
             other Mousehole shortcuts reach the game. Press it again to turn it off.",
        );
        self.imp().game_mode_group.add(&game_mode.0);
        self.imp().shortcut_rows.replace(Some(ShortcutRows {
            enabled,
            by_computer,
            by_position,
            shared_map: (shared_row, shared_switch),
            own,
            clients: vec![],
            places,
            game_mode,
            lock_all,
            system_lock,
        }));
        self.refresh_shortcuts();
    }

    /// Change the settings of the daemon, if `change` makes a difference.
    fn change_shortcut_settings(&self, change: impl FnOnce(&mut ShortcutSettings)) {
        let settings = {
            let Ok(mut current) = self.imp().shortcut_settings.try_borrow_mut() else {
                return;
            };
            let mut settings = current.clone();
            change(&mut settings);
            if settings == *current {
                return;
            }
            // The daemon confirms this later, but a second request may follow before.
            current.clone_from(&settings);
            settings
        };
        self.request(FrontendRequest::SetShortcuts(settings));
        self.refresh_layout();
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
            let new: Vec<_> = names
                .iter()
                .map(|(handle, name)| {
                    let (row, button) = self.shortcut_row(name, Target::Client(*handle));
                    (*handle, row, button)
                })
                .collect();
            let group = self.imp().shortcut_targets_group.get();
            // The rows for places come before these, but are hidden whenever these are shown.
            let old = self
                .imp()
                .shortcut_rows
                .borrow_mut()
                .as_mut()
                .map(|rows| std::mem::replace(&mut rows.clients, new.clone()));
            for (_, row, _) in old.into_iter().flatten() {
                group.remove(&row);
            }
            for (_, row, _) in &new {
                group.add(row);
            }
        }

        let settings = self.imp().shortcut_settings.borrow().clone();
        let by_position = settings.scheme == ShortcutScheme::Position;
        // The widgets are changed without holding the borrow, as some of them call back.
        let Some((
            enabled,
            choice,
            shared_map,
            own,
            clients,
            places,
            game_mode,
            lock_all,
            system_lock,
        )) = self.imp().shortcut_rows.borrow().as_ref().map(|rows| {
            let choice = if by_position {
                rows.by_position.1.clone()
            } else {
                rows.by_computer.1.clone()
            };
            (
                rows.enabled.clone(),
                (
                    choice,
                    rows.by_computer.0.clone(),
                    rows.by_position.0.clone(),
                ),
                rows.shared_map.clone(),
                rows.own.clone(),
                rows.clients.clone(),
                rows.places.clone(),
                rows.game_mode.clone(),
                rows.lock_all.clone(),
                rows.system_lock.clone(),
            )
        })
        else {
            return;
        };
        enabled.set_active(settings.enabled);
        choice.0.set_active(true);
        shared_map.1.set_active(settings.shared_desk_map);
        // Another computer can turn the map on, so it must be possible to turn it off here even
        // with the other kind of shortcuts.
        shared_map
            .0
            .set_visible(by_position || settings.shared_desk_map);
        shared_map
            .0
            .set_subtitle(match (settings.shared_desk_map, by_position) {
                (true, true) => {
                    "On for position shortcuts, so that a position means the same computer on \
                     every keyboard"
                }
                (true, false) => "All computers show and change the same arrangement",
                (false, _) => "Off: positions are counted from the computer you are typing on",
            });
        let targets = self.imp().shortcut_targets_group.get();
        targets.set_title(if by_position {
            "Positions"
        } else {
            "Computers"
        });

        own.1.show(settings.home);
        own.0.set_visible(!by_position);
        game_mode.1.show(settings.game_mode);
        lock_all.1.show(settings.lock_all);
        let chosen = SystemLock::ALL
            .iter()
            .position(|c| *c == settings.system_lock);
        system_lock.set_selected(chosen.unwrap_or(0) as u32);
        let of_clients = self.imp().client_shortcuts.borrow().clone();
        for ((handle, row, button), (_, name)) in clients.iter().zip(&names) {
            row.set_title(name);
            button.show(of_clients.get(handle).copied().flatten());
            row.set_visible(!by_position);
        }
        for (slot, row, button) in &places {
            row.set_subtitle(&glib::markup_escape_text(&self.occupant(*slot)));
            button.show(settings.positions.get(slot).copied());
            row.set_visible(by_position);
        }
        for widget in [
            choice.1.upcast_ref::<gtk::Widget>(),
            choice.2.upcast_ref(),
            shared_map.0.upcast_ref(),
            targets.upcast_ref(),
            game_mode.0.upcast_ref(),
            lock_all.0.upcast_ref(),
            system_lock.upcast_ref(),
        ] {
            widget.set_sensitive(settings.enabled);
        }
    }

    /// The computer at a place, as far as a shortcut can reach it.
    fn occupant(&self, slot: Slot) -> String {
        let (_, this) = self.imp().desk_map.get();
        if slot == this {
            return "This computer".to_string();
        }
        let client = self
            .clients()
            .iter::<ClientObject>()
            .flatten()
            .find(|client| {
                let relative = client.position().parse::<Slot>().unwrap_or_default();
                client.active() && this + relative == slot
            });
        match client {
            Some(client) => self.target_name(client.handle()),
            None => "No computer there".to_string(),
        }
    }

    /// The shortcut that moves control to the client at an edge (`pos`) or to this computer, if
    /// `of_computer` is the one for that computer.
    pub(super) fn shortcut_to(
        &self,
        // as the arrangement shows it
        place: Slot,
        of_computer: Option<Shortcut>,
    ) -> Option<Shortcut> {
        let settings = self.imp().shortcut_settings.borrow();
        match settings.scheme {
            ShortcutScheme::Computer => of_computer,
            ShortcutScheme::Position => settings.positions.get(&place).copied(),
        }
    }

    /// Use a shortcut for `target`. Whatever else it did at the same time, it does not any more.
    fn choose_shortcut(&self, target: Target, shortcut: Option<Shortcut>) {
        let previous: Vec<Target> = shortcut
            .map(|s| self.targets_of(s))
            .unwrap_or_default()
            .into_iter()
            .filter(|previous| *previous != target && previous.excludes(target))
            .collect();
        for previous in &previous {
            self.request_shortcut(*previous, None);
        }
        self.request_shortcut(target, shortcut);
        if let (Some(previous), Some(shortcut)) = (previous.first(), shortcut) {
            self.show_toast(&format!(
                "{} was used for {}, which has no shortcut now",
                shortcut_label(&shortcut.to_string()),
                self.describe(*previous)
            ));
        }
    }

    fn request_shortcut(&self, target: Target, shortcut: Option<Shortcut>) {
        match target {
            Target::Client(handle) => {
                self.request(FrontendRequest::SetClientShortcut(handle, shortcut))
            }
            Target::ThisComputer => self.change_shortcut_settings(|s| s.home = shortcut),
            Target::GameMode => self.change_shortcut_settings(|s| s.game_mode = shortcut),
            Target::LockAll => self.change_shortcut_settings(|s| s.lock_all = shortcut),
            Target::Place(slot) => self.change_shortcut_settings(|s| {
                match shortcut {
                    Some(shortcut) => s.positions.insert(slot, shortcut),
                    None => s.positions.remove(&slot),
                };
            }),
        }
    }

    fn targets_of(&self, shortcut: Shortcut) -> Vec<Target> {
        let settings = self.imp().shortcut_settings.borrow();
        let own = [
            (settings.home, Target::ThisComputer),
            (settings.game_mode, Target::GameMode),
            (settings.lock_all, Target::LockAll),
        ];
        let places = settings
            .positions
            .iter()
            .map(|(slot, s)| (Some(*s), Target::Place(*slot)));
        let of_clients = self.imp().client_shortcuts.borrow();
        let clients = of_clients
            .iter()
            .map(|(handle, s)| (*s, Target::Client(*handle)));
        own.into_iter()
            .chain(places)
            .chain(clients)
            .filter_map(|(s, target)| (s == Some(shortcut)).then_some(target))
            .collect()
    }

    fn describe(&self, target: Target) -> String {
        match target {
            Target::ThisComputer => "this computer".to_string(),
            Target::Client(handle) => self.target_name(handle),
            Target::Place(slot) => {
                let title = PLACES.iter().find(|(s, _)| *s == slot);
                match title {
                    Some((_, title)) => format!("the {} position", title.to_lowercase()),
                    None => format!("the position {slot}"),
                }
            }
            Target::GameMode => "game mode".to_string(),
            Target::LockAll => "locking all computers".to_string(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shortcuts_in_use_together_exclude_each_other() {
        let place = Target::Place(Slot::MIDDLE);
        assert!(!place.excludes(Target::ThisComputer));
        assert!(Target::Client(1).excludes(Target::ThisComputer));
        assert!(place.excludes(Target::GameMode));
        assert!(Target::GameMode.excludes(Target::Client(1)));
    }
}
