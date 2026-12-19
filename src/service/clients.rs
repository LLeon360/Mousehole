//! Adding, changing and activating clients, and finding their addresses.

use super::Service;
use crate::{capture::CaptureType, dns::DnsEvent};
use mousehole_ipc::{ClientHandle, FrontendEvent, Position};
use mousehole_share::EdgePosition;
use std::net::IpAddr;

impl Service {
    /// Activate the clients that the configuration marks as active.
    pub(super) fn activate_configured_clients(&mut self) {
        let active = self.client_manager.active_clients();
        // `activate_client` does nothing for a client that is already marked as active
        for handle in &active {
            self.client_manager.deactivate_client(*handle);
        }
        for handle in active {
            self.activate_client(handle);
        }
    }

    pub(super) fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    pub(super) fn remove_client(&mut self, handle: ClientHandle) {
        self.stop_share_peer(handle);
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    pub(super) fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.stop_share_peer(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");
        self.reported_unauthorized.retain(|(h, _)| *h != handle);

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");

            self.ensure_share_peer(handle);
        }
    }

    pub(super) fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.address_changed(handle);
    }

    pub(super) fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.address_changed(handle);
    }

    pub(super) fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.address_changed(handle);
    }

    /// Connect the data plane to where the client is now. Input needs nothing here: its
    /// connection checks the address itself.
    fn address_changed(&mut self, handle: ClientHandle) {
        if self.client_manager.active(handle) {
            self.ensure_share_peer(handle);
        }
        self.update_data_connected();
        self.broadcast_client(handle);
    }

    /// The user moved a client to another edge. Returns whether that changed anything.
    pub(super) fn update_pos(&mut self, handle: ClientHandle, pos: Position) -> bool {
        if !self.move_client(handle, pos) {
            return false;
        }
        // the peer then places us at its opposite edge, so that both screens fit together
        if let Some(fp) = self.share_peer(handle) {
            self.share
                .send_reciprocal_position(fp, to_edge_pos(pos).opposite());
        }
        true
    }

    /// A peer was moved to another edge of our screen by its own user. Telling it about the
    /// change in turn would keep both computers answering each other.
    pub(super) fn apply_position_from_peer(&mut self, fingerprint: &str, pos: EdgePosition) {
        let Some(handle) = self
            .share_peers
            .get(fingerprint)
            .and_then(|&ip| self.client_manager.handle_for_ip(ip))
        else {
            log::debug!("received a position from {fingerprint}, which is not a client");
            return;
        };
        let pos = from_edge_pos(pos);
        if self.move_client(handle, pos) {
            log::info!("peer {fingerprint} set its position to {pos}");
            self.save_config();
        }
    }

    fn move_client(&mut self, handle: ClientHandle, pos: Position) -> bool {
        if self.client_manager.get_pos(handle) == Some(pos) {
            return false;
        }
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
        true
    }

    pub(super) fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    pub(super) fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    pub(super) fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    pub(super) fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    /// Look up active clients without an address again. Their computer may have been off before.
    pub(super) fn retry_unresolved_clients(&self) {
        for handle in self.client_manager.active_clients() {
            let has_addr = self
                .client_manager
                .get_ips(handle)
                .is_some_and(|ips| !ips.is_empty());
            if !has_addr && !self.client_manager.resolving(handle) {
                self.resolve(handle);
            }
        }
    }

    pub(super) fn handle_resolver_event(&mut self, event: DnsEvent) {
        match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                self.broadcast_client(handle);
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                match ips {
                    Ok(ips) => self.client_manager.set_dns_ips(handle, &hostname, ips),
                    // Windows now and then fails to find a `.local` name that it knows, so
                    // the addresses from the last lookup stay in use.
                    Err(e) => log::warn!("could not resolve {hostname}: {e}"),
                }
                self.address_changed(handle);
            }
        }
    }
}

fn to_edge_pos(pos: Position) -> EdgePosition {
    match pos {
        Position::Left => EdgePosition::Left,
        Position::Right => EdgePosition::Right,
        Position::Top => EdgePosition::Top,
        Position::Bottom => EdgePosition::Bottom,
    }
}

fn from_edge_pos(pos: EdgePosition) -> Position {
    match pos {
        EdgePosition::Left => Position::Left,
        EdgePosition::Right => Position::Right,
        EdgePosition::Top => Position::Top,
        EdgePosition::Bottom => Position::Bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_positions_are_converted_both_ways() {
        for pos in [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ] {
            assert_eq!(from_edge_pos(to_edge_pos(pos)), pos);
            assert_eq!(from_edge_pos(to_edge_pos(pos).opposite()), pos.opposite());
        }
    }
}
