//! The settings on the Keyboard page for how keys are changed between a Mac and other computers,
//! one section for each direction.

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;
use mousehole_ipc::{
    FrontendRequest,
    keyboard::{KeyboardSettings, ModifierLayout, RuleGroup},
};

use super::{Window, help::help_button, key_diagram::key_diagram};

const MAC: bool = cfg!(target_os = "macos");

/// The choices say which key becomes which, so that the one shown explains itself.
/// A line each, as the open list cuts off lines of more than about 20 characters.
pub(super) fn layout_name(layout: ModifierLayout, mac: bool) -> &'static str {
    match (layout, mac) {
        (ModifierLayout::LikeThisKeyboard, false) => {
            "Ctrl → Command\nAlt → Option\nWindows → Control"
        }
        (ModifierLayout::LikeThisKeyboard, true) => {
            "Command → Ctrl\nOption → Alt\nControl → Windows"
        }
        (ModifierLayout::SamePosition, false) => "Alt → Command\nWindows → Option\nCtrl → Control",
        (ModifierLayout::SamePosition, true) => "Command → Alt\nOption → Windows\nControl → Ctrl",
        (ModifierLayout::AsLabelled, false) => "Windows → Command\nAlt → Option\nCtrl → Control",
        (ModifierLayout::AsLabelled, true) => "Command → Windows\nOption → Alt\nControl → Ctrl",
    }
}

fn chosen_layout(row: &adw::ComboRow) -> ModifierLayout {
    ModifierLayout::ALL[(row.selected() as usize).min(ModifierLayout::ALL.len() - 1)]
}

/// The rows of one direction.
#[derive(Clone)]
struct DirectionRows {
    mac: bool,
    modifiers: adw::ComboRow,
    system_shortcuts: adw::ExpanderRow,
    groups: Vec<(RuleGroup, gtk::Switch)>,
}

/// The rows on the page, and what the daemon last reported.
pub struct KeyboardRows {
    settings: KeyboardSettings,
    directions: Vec<DirectionRows>,
    /// in the order of `RuleGroup::BOTH_WAYS`
    both_ways: Vec<gtk::Switch>,
    /// Set while the rows show a value from the daemon, so that it is not sent back.
    showing: bool,
}

fn switch_row(title: &str, subtitle: &str) -> (adw::ActionRow, gtk::Switch) {
    let switch = gtk::Switch::builder().valign(gtk::Align::Center).build();
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable_widget(&switch)
        .build();
    row.add_suffix(&switch);
    (row, switch)
}

fn layout_help(mac: bool) -> &'static str {
    if mac {
        "Chooses which key on the PC each of your Command, Option and Control keys acts as.\n\n\
         Command → Ctrl: Command+C copies on the PC, as it does on this Mac.\n\nCommand → Alt: \
         the key next to the space bar is Alt, as on a PC keyboard. You copy with Control+C.\n\n\
         Command → Windows: every key does what is printed on it. You copy with Control+C."
    } else {
        "Chooses which key on the Mac each of your Ctrl, Alt and Windows keys acts as.\n\n\
         Ctrl → Command: Ctrl+C copies on the Mac, as it does on this PC.\n\nAlt → Command: \
         the key next to the space bar is Command, as on a Mac keyboard. You copy with Alt+C.\n\n\
         Windows → Command: every key does what is printed on it. You copy with Windows+C."
    }
}

impl Window {
    pub(super) fn setup_keyboard(&self) {
        let imp = self.imp();
        // the direction of this keyboard first
        let sections = [
            (MAC, imp.translation_group.get()),
            (!MAC, imp.system_shortcuts_group.get()),
        ];
        let directions: Vec<_> = sections
            .into_iter()
            .map(|(mac, section)| self.direction_rows(mac, &section))
            .collect();
        imp.system_shortcuts_group.add(
            &adw::ActionRow::builder()
                .title("Other shortcuts")
                .subtitle(
                    "Add your own under [keyboard] in config.toml. A coding agent can write them \
                     if you tell it what you want to press and what should happen.",
                )
                .build(),
        );
        imp.both_ways_group.set_description(Some(
            "These settings apply when you control a Mac from a PC, or a PC from a Mac. A \
             computer's own keyboard works as before.",
        ));
        let both = adw::ExpanderRow::builder()
            .title("Shortcuts for both keyboards")
            .subtitle("Each row applies to your PC keyboard and your Mac keyboard")
            .expanded(true)
            .build();
        both.add_action(&help_button(
            "shortcuts for both keyboards",
            "You can set a Windows shortcut to run the equivalent Mac command on a Mac you \
             control, and a Mac shortcut to run the equivalent Windows command on a PC. For \
             example, Alt+F4 on your PC keyboard quits the app on the Mac: it is sent as \
             Command+Q.\n\nTurning a row on here applies to both keyboards. To set it for one \
             keyboard only, use the sections below.",
        ));
        let both_ways: Vec<_> = RuleGroup::BOTH_WAYS
            .into_iter()
            .map(|(title, keys, groups)| {
                let (row, switch) = switch_row(title, keys);
                both.add_row(&row);
                switch.connect_active_notify(clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |switch| window.send_both_ways(groups, switch.is_active())
                ));
                switch
            })
            .collect();
        imp.both_ways_group.add(&both);
        imp.keyboard_rows.replace(Some(KeyboardRows {
            settings: Default::default(),
            directions,
            both_ways,
            showing: false,
        }));
        self.show_keyboard(Default::default());
    }

    fn direction_rows(&self, mac: bool, section: &adw::PreferencesGroup) -> DirectionRows {
        section.set_title(if mac {
            "Mac keyboard controlling a PC"
        } else {
            "PC keyboard controlling a Mac"
        });

        section.set_description(Some(if mac == MAC {
            "The keyboard of this computer"
        } else if mac {
            "The keyboard of your Mac, when it controls this PC"
        } else {
            "The keyboard of your PC, when it controls this Mac"
        }));

        let names: Vec<&str> = ModifierLayout::ALL
            .map(|layout| layout_name(layout, mac))
            .to_vec();
        let modifiers = adw::ComboRow::builder()
            .title("Modifier key mapping")
            .model(&gtk::StringList::new(&names))
            // the choice goes under the title: beside it, it is cut off in a narrow window
            .use_subtitle(true)
            // without this the line under the title stays empty
            .expression(gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                None::<gtk::Expression>,
                "string",
            ))
            .build();
        modifiers.add_suffix(&help_button("the modifier keys", layout_help(mac)));
        section.add(&modifiers);
        let diagram = key_diagram(
            mac,
            clone!(
                #[weak]
                modifiers,
                #[upgrade_or_default]
                move || chosen_layout(&modifiers)
            ),
        );
        modifiers.connect_selected_notify(clone!(
            #[weak]
            diagram,
            move |_| diagram.queue_draw()
        ));
        // for those who cannot see it, the row above says the same
        let picture = adw::PreferencesRow::builder()
            .activatable(false)
            .focusable(false)
            .child(&diagram)
            .build();
        section.add(&picture);

        let system = adw::ExpanderRow::builder()
            .title("System shortcuts")
            .subtitle("For this keyboard only")
            .show_enable_switch(true)
            .build();
        system.add_action(&help_button(
            "system shortcuts",
            if mac {
                "Some commands use different keys on a Mac and a PC. For each row that is on, the \
                 shortcut you press on a Mac keyboard runs the same command on the PC. The switch \
                 turns all rows on or off.\n\nWhen it is off, your keys are sent with only the \
                 modifier key mapping above."
            } else {
                "Some commands use different keys on a Mac and a PC. For each row that is on, the \
                 shortcut you press on a PC keyboard runs the same command on the Mac. The switch \
                 turns all rows on or off.\n\nWhen it is off, your keys are sent with only the \
                 modifier key mapping above."
            },
        ));
        let groups: Vec<_> = RuleGroup::ALL
            .into_iter()
            .filter(|rule| rule.applies(mac))
            .map(|rule| {
                let (title, subtitle) = rule.describe(mac);
                let (row, switch) = switch_row(title, subtitle);
                system.add_row(&row);
                switch.connect_active_notify(clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |_| window.send_keyboard()
                ));
                (rule, switch)
            })
            .collect();
        section.add(&system);

        modifiers.connect_selected_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.send_keyboard()
        ));
        system.connect_enable_expansion_notify(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.send_keyboard()
        ));
        DirectionRows {
            mac,
            modifiers,
            system_shortcuts: system,
            groups,
        }
    }

    /// Show what the daemon reports.
    pub(super) fn show_keyboard(&self, settings: KeyboardSettings) {
        // The rows are filled in without holding the borrow, as changing them calls back.
        let Some((directions, both_ways)) =
            self.imp().keyboard_rows.borrow_mut().as_mut().map(|rows| {
                rows.showing = true;
                rows.settings = settings.clone();
                (rows.directions.clone(), rows.both_ways.clone())
            })
        else {
            return;
        };
        for (switch, (_, _, groups)) in both_ways.iter().zip(RuleGroup::BOTH_WAYS) {
            let on = groups.iter().all(|&group| {
                [true, false]
                    .into_iter()
                    .all(|mac| !group.applies(mac) || settings.from_keyboard(mac).uses(group))
            });
            switch.set_active(on);
        }
        for rows in directions {
            let direction = settings.from_keyboard(rows.mac);
            let layout = ModifierLayout::ALL
                .iter()
                .position(|l| *l == direction.modifiers);
            rows.modifiers.set_selected(layout.unwrap_or(0) as u32);
            // switching the row on also unfolds it, which the user did not ask for here
            let expanded = rows.system_shortcuts.is_expanded();
            rows.system_shortcuts
                .set_enable_expansion(direction.system_shortcuts);
            rows.system_shortcuts.set_expanded(expanded);
            for (group, switch) in rows.groups {
                switch.set_active(!direction.off.contains(&group));
            }
        }
        if let Some(rows) = self.imp().keyboard_rows.borrow_mut().as_mut() {
            rows.showing = false;
        }
    }

    /// Turn a group on or off in both directions.
    fn send_both_ways(&self, groups: &[RuleGroup], on: bool) {
        let settings = {
            let rows = self.imp().keyboard_rows.borrow();
            let Some(rows) = rows.as_ref().filter(|rows| !rows.showing) else {
                return;
            };
            let mut settings = rows.settings.clone();
            for mac in [true, false] {
                for &group in groups.iter().filter(|group| group.applies(mac)) {
                    settings.from_keyboard_mut(mac).set_group(group, on);
                }
            }
            settings
        };
        self.request(FrontendRequest::SetKeyboard(settings));
    }

    fn send_keyboard(&self) {
        let settings = {
            let rows = self.imp().keyboard_rows.borrow();
            let Some(rows) = rows.as_ref().filter(|rows| !rows.showing) else {
                return;
            };
            // the file and the daemon have the rest
            let mut settings = rows.settings.clone();
            for rows in &rows.directions {
                let direction = settings.from_keyboard_mut(rows.mac);
                direction.modifiers = chosen_layout(&rows.modifiers);
                direction.system_shortcuts = rows.system_shortcuts.enables_expansion();
                // a group without a row stays as it is
                for (group, switch) in &rows.groups {
                    direction.off.retain(|g| g != group);
                    if !switch.is_active() {
                        direction.off.push(*group);
                    }
                }
                direction.off.sort_by_key(|g| *g as u32);
            }
            settings
        };
        self.request(FrontendRequest::SetKeyboard(settings));
    }
}
