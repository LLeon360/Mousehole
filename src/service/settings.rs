//! Saving and reloading the configuration file.

use super::Service;
use crate::config::ConfigClient;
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
                pos: c.pos,
                pos_changed_at: c.pos_changed_at,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
                fingerprint: c.fingerprint,
            })
            .collect();
        self.config.set_clients(clients);
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    /// Apply the configuration file after the user has edited it.
    pub(super) fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        self.activate_configured_clients();
        self.update_data_connected();

        self.capture.set_release_bind(self.config.release_bind());
        self.capture.set_return_bind(self.config.return_bind());
        self.replace_authorized_keys(self.config.authorized_fingerprints());
        self.share
            .set_clipboard_sync_mode(clipboard_sync_mode(self.config.clipboard_auto_sync()));
        self.sync_frontend();
    }

    pub(super) fn set_clipboard_auto_sync(&mut self, auto: bool) {
        self.config.set_clipboard_auto_sync(auto);
        self.share
            .set_clipboard_sync_mode(clipboard_sync_mode(auto));
        self.save_config();
    }
}
