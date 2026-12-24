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

use super::{Window, help::help_button};

const MAC: bool = cfg!(target_os = "macos");

fn layout_name(layout: ModifierLayout, mac: bool) -> &'static str {
    match (layout, mac) {
        (ModifierLayout::LikeThisKeyboard, false) => "Ctrl works like Command",
        (ModifierLayout::LikeThisKeyboard, true) => "Command works like Ctrl",
        (ModifierLayout::SamePosition, _) => "Same finger position",
        (ModifierLayout::AsLabelled, _) => "As labelled",
    }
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
        "Chooses what your Command, Option and Control keys send to a PC.\n\nCommand works like \
         Ctrl: Command is sent as Ctrl, so Command+C copies on the PC. Control is sent as the \
         Windows key.\n\nSame finger position: Command is sent as Alt and Option as the Windows \
         key. You copy with Control+C.\n\nAs labelled: Command is sent as the Windows key and \
         Option as Alt. You copy with Control+C."
    } else {
        "Chooses what your Ctrl, Alt and Windows keys send to a Mac.\n\nCtrl works like Command: \
         Ctrl is sent as Command, so Ctrl+C copies on the Mac. The Windows key is sent as \
         Control.\n\nSame finger position: Alt is sent as Command and the Windows key as Option. \
         You copy with Alt+C.\n\nAs labelled: Ctrl is sent as Control and the Windows key as \
         Command. You copy with Windows+C."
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
            .title(if mac {
                "Command, Option and Control keys"
            } else {
                "Ctrl, Alt and Windows keys"
            })
            .model(&gtk::StringList::new(&names))
            // the choice goes under the title: beside it, it is cut off in a narrow window
            .use_subtitle(true)
            .build();
        modifiers.add_suffix(&help_button("the modifier keys", layout_help(mac)));
        section.add(&modifiers);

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
                 change chosen for the Command, Option and Control keys."
            } else {
                "Some commands use different keys on a Mac and a PC. For each row that is on, the \
                 shortcut you press on a PC keyboard runs the same command on the Mac. The switch \
                 turns all rows on or off.\n\nWhen it is off, your keys are sent with only the \
                 change chosen for the Ctrl, Alt and Windows keys."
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
                let selected = rows.modifiers.selected() as usize;
                let direction = settings.from_keyboard_mut(rows.mac);
                direction.modifiers =
                    ModifierLayout::ALL[selected.min(ModifierLayout::ALL.len() - 1)];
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
