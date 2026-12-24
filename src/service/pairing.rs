//! Computers discovered on the network, and the certificates the user has authorized.

use super::Service;
use crate::{config::ConfigClient, connect::pairing_probe, discovery::DiscoveryEvent};
use mousehole_ipc::{DEFAULT_POINTER_SPEED, FrontendEvent, Position, Slot, parse_fingerprint};
use std::{collections::HashMap, net::IpAddr};
use tokio::task::spawn_local;

/// A computer running Mousehole that was found on the network.
#[derive(PartialEq, Eq)]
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
                let peer = DiscoveredPeer { name, addrs, port };
                // computers repeat their announcements
                if self.discovered.get(&fingerprint) == Some(&peer) {
                    return;
                }
                let DiscoveredPeer { name, addrs, port } = &peer;
                log::info!("discovered peer {name} ({fingerprint}) at {addrs:?}:{port}");
                self.discovered.insert(fingerprint.clone(), peer);
                self.notify_discovered_peer(fingerprint);
                self.use_discovered_addrs_for_unresolved();
            }
            DiscoveryEvent::Lost { fingerprint } => {
                log::info!("discovered peer lost: {fingerprint}");
                self.discovered.remove(&fingerprint);
                self.notify_discovered_peer(fingerprint);
            }
        }
    }

    /// The IPv4 addresses that an authorized computer with this name announces. If `fingerprint` is
    /// given, it also has to be the one of that computer.
    pub(super) fn discovered_addrs(
        &self,
        hostname: &str,
        fingerprint: Option<&str>,
    ) -> Option<Vec<IpAddr>> {
        self.discovered
            .iter()
            .filter(|(fp, peer)| {
                self.is_authorized(fp)
                    && same_host(&peer.name, hostname)
                    && fingerprint.is_none_or(|f| f == fp.as_str())
            })
            .map(|(_, peer)| peer.addrs.iter().copied().filter(IpAddr::is_ipv4).collect())
            .find(|addrs: &Vec<_>| !addrs.is_empty())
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
        let probe = pairing_probe(self.cert.clone(), addrs, port);
        let unanswered = self.unanswered_pairing_tx.clone();
        spawn_local(async move {
            if !probe.await {
                let _ = unanswered.send(fingerprint);
            }
        });
    }

    /// Authorize a discovered peer and add a client for it, which the user can then activate. If
    /// there is one from an earlier pairing, it gets the current address instead.
    pub(super) fn add_discovered(
        &mut self,
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    ) {
        self.add_authorized_key(name.clone(), fingerprint.clone());
        let fingerprint = parse_fingerprint(&fingerprint).unwrap_or(fingerprint);
        // The user may have withdrawn the authorization and kept the client.
        if let Some(handle) = self.client_manager.client_paired_with(&fingerprint) {
            log::info!("client {handle} was paired again");
            self.update_fix_ips(handle, addrs);
            self.update_port(handle, port);
            return;
        }
        let handle = self.client_manager.add_with_config(ConfigClient {
            ips: addrs.into_iter().collect(),
            hostname: Some(name),
            port,
            slot: Slot::adjacent(Position::default()),
            pos_changed_at: 0,
            pointer_speed: DEFAULT_POINTER_SPEED,
            pointer_speed_changed_at: 0,
            active: false,
            enter_hook: None,
            leave_hook: None,
            fingerprint: Some(fingerprint),
            shortcut: None,
            shortcut_changed_at: 0,
        });
        self.assign_client_shortcuts();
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
        // It would let a client with an address of this computer send the input in a circle.
        if fp == self.public_key_fingerprint {
            log::warn!("not authorizing {desc:?}: the fingerprint is the one of this computer");
            return;
        }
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

/// Whether two names mean the same computer. Macs announce their name with `.local` and Windows
/// without it, and users type either.
fn same_host(a: &str, b: &str) -> bool {
    fn base(name: &str) -> String {
        let name = name.trim_end_matches('.').to_lowercase();
        name.strip_suffix(".local").unwrap_or(&name).to_owned()
    }
    base(a) == base(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_are_compared_without_local() {
        assert!(same_host("Desk-Mac.local", "desk-mac"));
        assert!(same_host("OfficePC", "officepc.local."));
        assert!(!same_host("mac-1.local", "mac-2.local"));
        assert!(!same_host("mac.example.org", "mac"));
    }
}
