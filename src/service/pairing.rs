//! Computers discovered on the network, and the certificates the user has authorized.

use super::Service;
use crate::{config::ConfigClient, connect::spawn_pairing_probe, discovery::DiscoveryEvent};
use mousehole_ipc::{DEFAULT_POINTER_SPEED, FrontendEvent, Position, parse_fingerprint};
use std::{collections::HashMap, net::IpAddr};

/// A computer running Mousehole that was found on the network.
pub(super) struct DiscoveredPeer {
    name: String,
    addrs: Vec<IpAddr>,
    port: u16,
}

impl Service {
    pub(super) fn handle_discovery_event(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Found {
                name,
                fingerprint,
                addrs,
                port,
            } => {
                log::info!("discovered peer {name} ({fingerprint}) at {addrs:?}:{port}");
                self.discovered
                    .insert(fingerprint.clone(), DiscoveredPeer { name, addrs, port });
                self.notify_discovered_peer(fingerprint);
            }
            DiscoveryEvent::Lost { fingerprint } => {
                log::info!("discovered peer lost: {fingerprint}");
                self.discovered.remove(&fingerprint);
                self.notify_discovered_peer(fingerprint);
            }
        }
    }

    /// Offer a computer for pairing, or withdraw the offer if it is gone or already authorized.
    /// Pairing an authorized one again would create a second client for it.
    fn notify_discovered_peer(&mut self, fingerprint: String) {
        let event = match self.discovered.get(&fingerprint) {
            Some(peer) if !self.is_authorized(&fingerprint) => FrontendEvent::DiscoveredPeer {
                name: peer.name.clone(),
                fingerprint,
                addrs: peer.addrs.clone(),
                port: peer.port,
            },
            _ => FrontendEvent::DiscoveredPeerLost { fingerprint },
        };
        self.notify_frontend(event);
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
        self.add_authorized_key(name.clone(), fingerprint.clone());
        let handle = self.client_manager.add_with_config(ConfigClient {
            ips: addrs.into_iter().collect(),
            hostname: Some(name),
            port,
            pos: Position::default(),
            pos_changed_at: 0,
            pointer_speed: DEFAULT_POINTER_SPEED,
            pointer_speed_changed_at: 0,
            active: false,
            enter_hook: None,
            leave_hook: None,
            fingerprint: Some(parse_fingerprint(&fingerprint).unwrap_or(fingerprint)),
        });
        log::info!("added discovered client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
        self.update_data_connected();
    }

    pub(super) fn add_authorized_key(&mut self, desc: String, fp: String) {
        let Some(fp) = parse_fingerprint(&fp) else {
            log::warn!("not authorizing {desc:?}: {fp:?} is not a SHA-256 fingerprint");
            return;
        };
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        self.notify_authorized_keys();
    }

    pub(super) fn remove_authorized_key(&mut self, fp: String) {
        let fp = parse_fingerprint(&fp).unwrap_or(fp);
        self.reported_certificates.retain(|(_, f)| *f != fp);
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

    /// Report the authorized computers, and those nearby that can still be paired.
    pub(super) fn notify_authorized_keys(&mut self) {
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
        for fingerprint in self.discovered.keys().cloned().collect::<Vec<_>>() {
            self.notify_discovered_peer(fingerprint);
        }
    }

    fn is_authorized(&self, fingerprint: &str) -> bool {
        self.authorized_keys
            .read()
            .expect("lock")
            .contains_key(fingerprint)
    }
}
