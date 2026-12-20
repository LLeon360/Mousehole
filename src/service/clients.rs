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
        self.assign_client_shortcuts();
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
            self.update_shortcuts();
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
            self.update_shortcuts();
            self.stop_share_peer(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");
        self.reported_certificates.retain(|(h, _)| *h != handle);

        self.resolve(handle);

        // only one client can be active at each edge
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        if self.client_manager.activate_client(handle) {
            self.capture.create(handle, pos, CaptureType::Default);
            self.update_shortcuts();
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

    /// Connect the data plane to where the client is now. The input connection
    /// checks the address itself.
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
        self.note_position_choice(handle);
        // the peer then places us at its opposite edge, so that both screens fit together
        if let Some(fp) = self.share_peer(handle) {
            // builds from before the claim know only this message
            self.share
                .send_reciprocal_position(fp, to_edge_pos(pos).opposite());
        }
        self.send_position_claim(handle);
        true
    }

    fn note_position_choice(&mut self, handle: ClientHandle) {
        let previous = self.client_manager.get_pos_changed_at(handle).unwrap_or(0);
        self.client_manager
            .set_pos_changed_at(handle, time_of_choice(previous));
    }

    /// Tell the computer behind `handle` where this one has to sit on its screen. It keeps its
    /// own choice if that is newer and answers with it. Nothing is sent if it is not connected;
    /// the claim is sent again when it connects.
    pub(super) fn send_position_claim(&mut self, handle: ClientHandle) {
        let (Some(fp), Some(pos), Some(changed_at)) = (
            self.share_peer(handle),
            self.client_manager.get_pos(handle),
            self.client_manager.get_pos_changed_at(handle),
        ) else {
            return;
        };
        self.share
            .send_position_claim(fp, to_edge_pos(pos).opposite(), changed_at);
    }

    /// A peer was moved to another edge of our screen by its own user, with a build from before
    /// position claims. Telling it about the change in turn would keep both computers answering
    /// each other.
    pub(super) fn apply_position_from_peer(&mut self, fingerprint: &str, pos: EdgePosition) {
        let Some(handle) = self.client_of_share_peer(fingerprint) else {
            log::debug!("received a position from {fingerprint}, which is not a client");
            return;
        };
        let pos = from_edge_pos(pos);
        if self.move_client(handle, pos) {
            log::info!("peer {fingerprint} set its position to {pos}");
            self.note_position_choice(handle);
            self.save_config();
        }
    }

    /// A peer said where it wants to sit on our screen. Both computers keep the newer of the
    /// two choices, so that a move made while they were apart is carried over when they connect.
    pub(super) fn apply_position_claim(
        &mut self,
        fingerprint: &str,
        edge: EdgePosition,
        changed_at: u64,
    ) {
        let Some(handle) = self.client_of_share_peer(fingerprint) else {
            log::debug!("received a position claim from {fingerprint}, which is not a client");
            return;
        };
        let (Some(ours), Some(our_changed_at)) = (
            self.client_manager.get_pos(handle),
            self.client_manager.get_pos_changed_at(handle),
        ) else {
            return;
        };
        let claimed = from_edge_pos(edge);
        let we_win_ties = self.public_key_fingerprint.as_str() < fingerprint;
        match judge_claim(ours, our_changed_at, claimed, changed_at, we_win_ties) {
            Claim::Agree => {}
            Claim::Assert => {
                log::info!("peer {fingerprint} has an older position, sending ours ({ours})");
                self.send_position_claim(handle);
            }
            Claim::Adopt => {
                // An edge already used by another computer is left alone. Taking it would turn
                // that one off without the user having done anything on this computer.
                if self
                    .client_manager
                    .client_at(claimed)
                    .is_some_and(|c| c != handle)
                {
                    log::warn!(
                        "peer {fingerprint} wants to be at {claimed}, which another computer uses"
                    );
                    return;
                }
                if self.move_client(handle, claimed) {
                    log::info!("peer {fingerprint} sits at {claimed}, as it chose last");
                }
                self.client_manager.set_pos_changed_at(handle, changed_at);
                self.save_config();
            }
        }
    }

    pub(super) fn client_of_share_peer(&self, fingerprint: &str) -> Option<ClientHandle> {
        self.share_peers
            .get(fingerprint)
            .and_then(|&ip| self.client_manager.client_of_peer(fingerprint, ip))
    }

    fn move_client(&mut self, handle: ClientHandle, pos: Position) -> bool {
        if self.client_manager.get_pos(handle) == Some(pos) {
            return false;
        }
        // activating the client again moves its capture to the new edge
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
                    // Windows now and then fails to find a `.local` name that it knows. If the
                    // computer was not discovered either, the last addresses stay in use.
                    Err(e) => {
                        log::warn!("could not resolve {hostname}: {e}");
                        self.use_discovered_addrs(handle);
                    }
                }
                self.address_changed(handle);
            }
        }
    }

    /// Give a client without an address the one that its computer announces on the network.
    pub(super) fn use_discovered_addrs_for_unresolved(&mut self) {
        for handle in self.client_manager.registered_clients() {
            let ips = self.client_manager.get_ips(handle);
            if ips.is_some_and(|ips| ips.is_empty()) && self.use_discovered_addrs(handle) {
                self.address_changed(handle);
            }
        }
    }

    /// Returns whether the computer of the client was discovered. The announcement may be forged,
    /// like the answer to a name lookup, so this only says where to connect to. The certificate is
    /// checked before anything is sent.
    fn use_discovered_addrs(&mut self, handle: ClientHandle) -> bool {
        let Some((client, _)) = self.client_manager.get_state(handle) else {
            return false;
        };
        let Some(hostname) = client.hostname else {
            return false;
        };
        let Some(addrs) = self.discovered_addrs(&hostname, client.fingerprint.as_deref()) else {
            return false;
        };
        log::info!("using the announced addresses of {hostname}: {addrs:?}");
        self.client_manager.set_dns_ips(handle, &hostname, addrs);
        true
    }
}

/// What to do with the position that a peer claims for itself.
#[derive(Debug, PartialEq, Eq)]
enum Claim {
    /// both computers already agree
    Agree,
    /// the peer chose later: do as it says
    Adopt,
    /// we chose later: tell the peer
    Assert,
}

/// Decides between two layouts that differ by when the user last chose them. A tie, which
/// happens for settings that never recorded a time, goes to one of the two computers, the same
/// one on both sides, so that they do not keep answering each other.
fn judge_claim(
    ours: Position,
    our_changed_at: u64,
    claimed: Position,
    claimed_at: u64,
    we_win_ties: bool,
) -> Claim {
    if ours == claimed {
        return Claim::Agree;
    }
    match claimed_at.cmp(&our_changed_at) {
        std::cmp::Ordering::Greater => Claim::Adopt,
        std::cmp::Ordering::Less => Claim::Assert,
        std::cmp::Ordering::Equal if we_win_ties => Claim::Assert,
        std::cmp::Ordering::Equal => Claim::Adopt,
    }
}

/// The time to save for a setting that the user has just changed, in milliseconds since the Unix
/// epoch. It is later than `previous`, the time of the last change: that one may come from a
/// computer whose clock was ahead, and would win over every change until then otherwise.
pub(super) fn time_of_choice(previous: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    now.max(previous.saturating_add(1))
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
    fn the_newer_layout_wins_and_ties_are_settled_the_same_way_on_both_sides() {
        use Position::{Left, Right};
        assert_eq!(judge_claim(Left, 5, Left, 9, true), Claim::Agree);
        assert_eq!(judge_claim(Left, 5, Right, 9, true), Claim::Adopt);
        assert_eq!(judge_claim(Left, 9, Right, 5, false), Claim::Assert);
        // neither side has a time: exactly one of the two gives way
        assert_eq!(judge_claim(Left, 0, Right, 0, true), Claim::Assert);
        assert_eq!(judge_claim(Right, 0, Left, 0, false), Claim::Adopt);
    }

    #[test]
    fn a_choice_is_newer_than_the_last_one_even_if_that_is_in_the_future() {
        let now = time_of_choice(0);
        assert!(now > 1_700_000_000_000);
        let future = now + 1_000_000_000;
        assert_eq!(time_of_choice(future), future + 1);
        assert_eq!(time_of_choice(u64::MAX), u64::MAX);
    }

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
