//! Saving and reloading the configuration file.

use super::Service;
use crate::{
    config::{ConfigChange, ConfigClient, ShortcutChoice},
    desk::Desk,
};
use mousehole_ipc::FrontendEvent;
use mousehole_share::ClipboardSyncMode;
use std::collections::HashSet;

/// `auto` is the setting `clipboard_auto_sync`.
pub(super) fn clipboard_sync_mode(auto: bool) -> ClipboardSyncMode {
    if auto {
        ClipboardSyncMode::Auto
    } else {
        ClipboardSyncMode::Manual
    }
}

impl Service {
    pub(super) fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                slot: c.slot,
                pos_changed_at: c.pos_changed_at,
                pointer_speed: c.pointer_speed,
                pointer_speed_changed_at: c.pointer_speed_changed_at,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
                fingerprint: c.fingerprint,
                shortcut: Some(ShortcutChoice(c.shortcut)),
                shortcut_changed_at: c.shortcut_changed_at,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        let mode = self.desk.mode;
        self.config
            .set_desk_map(mode.value, mode.changed_at, self.desk.to_config());
        let problem = self.config.problem().map(str::to_owned);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
        if self.config.problem() != problem.as_deref() {
            self.notify_config_problem();
        }
    }

    pub(super) fn notify_config_problem(&mut self) {
        let problem = self.config.problem().map(str::to_owned);
        self.notify_frontend(FrontendEvent::ConfigProblem(problem));
    }

    /// Apply the configuration file after the user has edited it.
    pub(super) fn handle_config_change(&mut self, change: ConfigChange) {
        if change == ConfigChange::Problem {
            return self.notify_config_problem();
        }
        let previous_home = self.previous_home_shortcut;
        // The same for the desk map. The user writes only the setting and not the time, so it is
        // switched below like in the window, once the clients of the file are there.
        let previous_mode = self.desk.mode;
        let (shared, changed_at) = self.config.shared_desk_map();
        let mode_edited = shared != previous_mode.value && changed_at == previous_mode.changed_at;
        let mode = if mode_edited {
            (previous_mode.value, previous_mode.changed_at)
        } else {
            (shared, changed_at)
        };
        self.desk = Desk::new(
            self.public_key_fingerprint.clone(),
            mode,
            self.config.desk_map(),
        );
        // First, because some of the steps below save the configuration, which would otherwise
        // write the previous authorizations over the edited ones.
        self.replace_authorized_keys(self.config.authorized_fingerprints());
        let previous_places = self.client_slots();
        let mut previous_speeds = HashSet::new();
        let mut previous_shortcuts = HashSet::new();
        for h in self.client_manager.registered_clients() {
            previous_speeds.extend(self.client_manager.pointer_speed(h));
            previous_shortcuts.extend(self.client_manager.shortcut(h));
            self.remove_client(h);
        }
        let clients = self.config.clients().into_iter();
        let added: Vec<_> = clients
            .map(|c| self.client_manager.add_with_config(c))
            .collect();
        let shortcuts_edited = self.note_edited_shortcuts(previous_home, &previous_shortcuts);
        self.set_keyboard(self.config.keyboard());
        self.assign_client_shortcuts();
        for handle in added {
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let speeds_edited = self.note_edited_speeds(&previous_speeds);
        self.activate_configured_clients();
        self.update_data_connected();
        self.note_edited_places(&previous_places);
        if mode_edited {
            self.set_shared_desk_map(shared);
        } else {
            self.refresh_desk();
        }

        self.capture.set_release_bind(self.config.release_bind());
        self.capture.set_return_bind(self.config.return_bind());
        self.share
            .set_clipboard_sync_mode(clipboard_sync_mode(self.config.clipboard_auto_sync()));
        for fingerprint in self.share_peers.keys().cloned().collect::<Vec<_>>() {
            self.send_pointer_speeds(&fingerprint);
            self.send_shortcuts(&fingerprint);
            self.send_desk(&fingerprint);
            self.send_keyboard(&fingerprint);
        }
        self.update_pointer_suggestions();
        // Only if necessary, because saving removes the user's comments from the file.
        if speeds_edited || shortcuts_edited {
            self.save_config();
        }
        self.sync_frontend();
    }

    pub(super) fn set_clipboard_auto_sync(&mut self, auto: bool) {
        self.config.set_clipboard_auto_sync(auto);
        self.share
            .set_clipboard_sync_mode(clipboard_sync_mode(auto));
        self.save_config();
    }
}
