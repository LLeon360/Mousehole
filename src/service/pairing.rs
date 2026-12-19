//! Computers discovered on the network, and the certificates the user has authorized.

use super::Service;
use crate::{config::ConfigClient, connect::spawn_pairing_probe, discovery::DiscoveryEvent};
use mousehole_ipc::{FrontendEvent, Position};
use std::{collections::HashMap, net::IpAddr};

impl Service {
    pub(super) fn handle_discovery_event(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Found {
                name,
                fingerprint,
                addrs,
                port,
            } => {
                if self.is_authorized(&fingerprint) {
                    // it was added before, and offering it again would create a second client
                    log::debug!("discovered peer {name} ({fingerprint}) is already authorized");
                    return;
                }
                log::info!("discovered peer {name} ({fingerprint}) at {addrs:?}:{port}");
                self.notify_frontend(FrontendEvent::DiscoveredPeer {
                    name,
                    fingerprint,
                    addrs,
                    port,
                });
            }
            DiscoveryEvent::Lost { fingerprint } => {
                log::info!("discovered peer lost: {fingerprint}");
                self.notify_frontend(FrontendEvent::DiscoveredPeerLost { fingerprint });
            }
        }
    }

    /// Let a discovered peer see our certificate, so that it can show the pairing code.
    /// This authorizes nothing.
    pub(super) fn initiate_pairing(&self, fingerprint: String, addrs: Vec<IpAddr>, port: u16) {
        log::info!("initiating pairing with {fingerprint} ({addrs:?}:{port})");
        spawn_pairing_probe(self.cert.clone(), addrs, port);
    }

    /// Authorize a discovered peer and add a client for it, which the user can then activate.
    pub(super) fn add_discovered(
        &mut self,
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    ) {
        self.add_authorized_key(name.clone(), fingerprint);
        let handle = self.client_manager.add_with_config(ConfigClient {
            ips: addrs.into_iter().collect(),
            hostname: Some(name),
            port,
            pos: Position::default(),
            active: false,
            enter_hook: None,
            leave_hook: None,
        });
        log::info!("added discovered client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
        self.update_data_connected();
    }

    pub(super) fn add_authorized_key(&mut self, desc: String, fp: String) {
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        self.notify_authorized_keys();
    }

    pub(super) fn remove_authorized_key(&mut self, fp: String) {
        self.reported_unauthorized.retain(|(_, f)| *f != fp);
        // the share manager relies on the key being gone before it disconnects
        self.authorized_keys.write().expect("lock").remove(&fp);
        self.share.disconnect_peer(fp);
        self.notify_authorized_keys();
    }

    /// Authorize exactly these certificates and disconnect all other peers.
    pub(super) fn replace_authorized_keys(&mut self, keys: HashMap<String, String>) {
        let previous = std::mem::replace(
            &mut *self.authorized_keys.write().expect("lock"),
            keys.clone(),
        );
        for fp in previous.into_keys() {
            if !keys.contains_key(&fp) {
                self.share.disconnect_peer(fp);
            }
        }
    }

    pub(super) fn notify_authorized_keys(&mut self) {
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn is_authorized(&self, fingerprint: &str) -> bool {
        self.authorized_keys
            .read()
            .expect("lock")
            .contains_key(fingerprint)
    }
}
