use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    rc::Rc,
};

use input_event::scancode::Linux;
use mousehole_ipc::{
    ClientConfig, ClientHandle, ClientState, DEFAULT_POINTER_SPEED, Shortcut, ShortcutSettings,
    Slot, keyboard::System,
};

use crate::config::ConfigClient;

/// The shortcut with Ctrl, Alt and the lowest number that is not in use.
pub(crate) fn free_shortcut(used: &HashSet<Shortcut>) -> Option<Shortcut> {
    (Linux::Key1 as u32..=Linux::Key9 as u32)
        .filter_map(|code| Linux::try_from(code).ok())
        .map(Shortcut::ctrl_alt)
        .find(|shortcut| !used.contains(shortcut))
}

#[derive(Clone)]
pub struct ClientManager {
    clients: Rc<RefCell<BTreeMap<ClientHandle, (ClientConfig, ClientState)>>>,
    /// Handles are not used again after a client is removed. A request that was made for it, such
    /// as sending a file that the user was still choosing, would otherwise reach another computer.
    next_handle: Rc<Cell<ClientHandle>>,
    /// The pointer speed of this computer. It is kept with those of the clients, because movement
    /// for a client depends on both.
    own_pointer_speed: Rc<Cell<u16>>,
    /// What each client said it runs. Handles are never used again, so nothing goes stale.
    peer_systems: Rc<RefCell<HashMap<ClientHandle, System>>>,
    /// clients that get a shortcut from [`ClientManager::assign_shortcuts`]
    without_shortcut: Rc<RefCell<Vec<ClientHandle>>>,
}

impl Default for ClientManager {
    fn default() -> Self {
        Self {
            clients: Default::default(),
            next_handle: Default::default(),
            own_pointer_speed: Rc::new(Cell::new(DEFAULT_POINTER_SPEED)),
            peer_systems: Default::default(),
            without_shortcut: Default::default(),
        }
    }
}

impl ClientManager {
    /// get all clients
    pub fn clients(&self) -> Vec<(ClientConfig, ClientState)> {
        self.clients.borrow().values().cloned().collect::<Vec<_>>()
    }

    pub fn add_with_config(&self, config_client: ConfigClient) -> ClientHandle {
        let config = ClientConfig {
            hostname: config_client.hostname,
            fix_ips: config_client.ips.into_iter().collect(),
            port: config_client.port,
            slot: config_client.slot,
            pos_changed_at: config_client.pos_changed_at,
            cmd: config_client.enter_hook,
            leave_cmd: config_client.leave_hook,
            fingerprint: config_client.fingerprint,
            pointer_speed: config_client.pointer_speed,
            pointer_speed_changed_at: config_client.pointer_speed_changed_at,
            shortcut: config_client.shortcut.and_then(|choice| choice.0),
            shortcut_changed_at: config_client.shortcut_changed_at,
        };
        let state = ClientState {
            active: config_client.active,
            ips: HashSet::from_iter(config.fix_ips.iter().cloned()),
            ..Default::default()
        };
        let handle = self.add_client();
        if config_client.shortcut.is_some() {
            self.without_shortcut.borrow_mut().retain(|h| *h != handle);
        }
        self.set_config(handle, config);
        self.set_state(handle, state);
        handle
    }

    /// add a new client to this manager
    pub fn add_client(&self) -> ClientHandle {
        let handle = self.next_handle.get();
        self.next_handle.set(handle + 1);
        self.clients.borrow_mut().insert(handle, Default::default());
        self.without_shortcut.borrow_mut().push(handle);
        handle
    }

    /// Give each new client the shortcut with the lowest free number. A client keeps its number
    /// when others are added, moved or removed.
    pub(crate) fn assign_shortcuts(&self, settings: &ShortcutSettings) {
        for handle in self.without_shortcut.take() {
            let free = free_shortcut(&self.used_shortcuts(settings, None));
            self.set_shortcut(handle, free, 0);
        }
    }

    /// Whether the client was just added and waits for [`Self::assign_shortcuts`].
    pub(crate) fn lacks_shortcut(&self, handle: ClientHandle) -> bool {
        self.without_shortcut.borrow().contains(&handle)
    }

    /// The shortcuts of all clients, if necessary without one of them, and those of `settings` that
    /// are in use together with them. Those for places never are.
    pub(crate) fn used_shortcuts(
        &self,
        settings: &ShortcutSettings,
        except: Option<ClientHandle>,
    ) -> HashSet<Shortcut> {
        self.clients
            .borrow()
            .iter()
            .filter(|(handle, _)| Some(**handle) != except)
            .filter_map(|(_, (c, _))| c.shortcut)
            .chain(settings.home)
            .chain(settings.game_mode)
            .chain(settings.lock_all)
            .collect()
    }

    /// The shortcut of the client and when it was chosen, see
    /// [`ClientConfig::shortcut_changed_at`].
    pub(crate) fn shortcut(&self, handle: ClientHandle) -> Option<(Option<Shortcut>, u64)> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(c, _)| (c.shortcut, c.shortcut_changed_at))
    }

    pub(crate) fn set_shortcut(
        &self,
        handle: ClientHandle,
        shortcut: Option<Shortcut>,
        changed_at: u64,
    ) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            c.shortcut = shortcut;
            c.shortcut_changed_at = changed_at;
        }
    }

    /// The clients that control can move to, with their shortcuts and their slots relative to
    /// this computer.
    pub(crate) fn jump_targets(&self) -> Vec<(ClientHandle, Option<Shortcut>, Slot)> {
        self.clients
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.active)
            .map(|(handle, (c, _))| (*handle, c.shortcut, c.slot))
            .collect()
    }

    /// set the config of the given client
    pub fn set_config(&self, handle: ClientHandle, config: ClientConfig) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            *c = config;
        }
    }

    /// set the state of the given client
    pub fn set_state(&self, handle: ClientHandle, state: ClientState) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            *s = state;
        }
    }

    /// activate the given client
    /// returns, whether the client was activated
    pub fn activate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(&handle) {
            Some((_, s)) if !s.active => {
                s.active = true;
                true
            }
            _ => false,
        }
    }

    /// deactivate the given client
    /// returns, whether the client was deactivated
    pub fn deactivate_client(&self, handle: ClientHandle) -> bool {
        let mut clients = self.clients.borrow_mut();
        match clients.get_mut(&handle) {
            Some((_, s)) if s.active => {
                s.active = false;
                true
            }
            _ => false,
        }
    }

    /// find a client by its address
    pub fn get_client(&self, addr: SocketAddr) -> Option<ClientHandle> {
        // since there shouldn't be more than a handful of clients at any given
        // time this is likely faster than using a HashMap
        self.clients.borrow().iter().find_map(|(k, (_, s))| {
            if s.active && s.ips.contains(&addr.ip()) {
                Some(*k)
            } else {
                None
            }
        })
    }

    /// The client that a computer connected for clipboard and files belongs to, whether it is
    /// active or not.
    pub(crate) fn client_of_peer(&self, fingerprint: &str, ip: IpAddr) -> Option<ClientHandle> {
        let clients = self.clients.borrow();
        let paired = clients
            .iter()
            .find(|(_, (c, _))| c.fingerprint.as_deref() == Some(fingerprint));
        paired
            .or_else(|| {
                clients
                    .iter()
                    .find(|(_, (c, s))| is_peer(c, s, fingerprint, ip))
            })
            .map(|(k, _)| *k)
    }

    /// The fingerprint of the client among the computers connected for clipboard and files, given
    /// with their addresses.
    pub(crate) fn peer_of_client(
        &self,
        handle: ClientHandle,
        peers: &HashMap<String, IpAddr>,
    ) -> Option<String> {
        let clients = self.clients.borrow();
        let (c, s) = clients.get(&handle)?;
        connected_peer(c, s, peers).cloned()
    }

    /// the client that was added by pairing with the computer that has this fingerprint
    pub(crate) fn client_paired_with(&self, fingerprint: &str) -> Option<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .find(|(_, (c, _))| c.fingerprint.as_deref() == Some(fingerprint))
            .map(|(k, _)| *k)
    }

    /// The active client in a slot, relative to this computer.
    pub fn client_at(&self, slot: Slot) -> Option<ClientHandle> {
        self.clients.borrow().iter().find_map(|(k, (c, s))| {
            if s.active && c.slot == slot {
                Some(*k)
            } else {
                None
            }
        })
    }

    pub(crate) fn get_hostname(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow_mut()
            .get_mut(&handle)
            .and_then(|(c, _)| c.hostname.clone())
    }

    /// Where the client is relative to this computer.
    pub(crate) fn get_slot(&self, handle: ClientHandle) -> Option<Slot> {
        self.clients.borrow().get(&handle).map(|(c, _)| c.slot)
    }

    /// remove a client from the list
    pub fn remove_client(&self, client: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow_mut().remove(&client)
    }

    /// get the config & state of the given client
    pub fn get_state(&self, handle: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.clients.borrow().get(&handle).cloned()
    }

    /// get the current config & state of all clients
    pub fn get_client_states(&self) -> Vec<(ClientHandle, ClientConfig, ClientState)> {
        self.clients
            .borrow()
            .iter()
            .map(|(k, v)| (*k, v.0.clone(), v.1.clone()))
            .collect()
    }

    /// update the fix ips of the client
    pub fn set_fix_ips(&self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            c.fix_ips = fix_ips
        }
        self.update_ips(handle);
    }

    /// update the dns-ips of the client, if `hostname` is still its name
    ///
    /// The client may have been renamed during the lookup, and must not be connected to the
    /// addresses that belong to its old name.
    pub fn set_dns_ips(&self, handle: ClientHandle, hostname: &str, dns_ips: Vec<IpAddr>) {
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(&handle) {
            if c.hostname.as_deref() != Some(hostname) {
                return;
            }
            s.dns_ips = dns_ips
        }
        self.update_ips(handle);
    }

    fn update_ips(&self, handle: ClientHandle) {
        if let Some((c, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.ips = c
                .fix_ips
                .iter()
                .cloned()
                .chain(s.dns_ips.iter().cloned())
                .collect::<HashSet<_>>();
            if s.active_addr.is_some_and(|a| !s.ips.contains(&a.ip())) {
                forget_connection(s);
            }
        }
    }

    /// update the hostname of the given client
    /// this automatically clears the active ip address and ips from dns
    pub fn set_hostname(&self, handle: ClientHandle, hostname: Option<String>) -> bool {
        let mut clients = self.clients.borrow_mut();
        let Some((c, s)) = clients.get_mut(&handle) else {
            return false;
        };

        // hostname changed
        if c.hostname != hostname {
            c.hostname = hostname;
            forget_connection(s);
            s.dns_ips.clear();
            drop(clients);
            self.update_ips(handle);
            true
        } else {
            false
        }
    }

    /// update the port of the client
    pub(crate) fn set_port(&self, handle: ClientHandle, port: u16) {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, s)) if c.port != port => {
                c.port = port;
                forget_connection(s);
            }
            _ => {}
        };
    }

    /// When the user last chose the position of the client, see [`ClientConfig::pos_changed_at`].
    pub(crate) fn get_pos_changed_at(&self, handle: ClientHandle) -> Option<u64> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(c, _)| c.pos_changed_at)
    }

    /// Note that the position was chosen at `changed_at`, without changing it.
    pub(crate) fn set_pos_changed_at(&self, handle: ClientHandle, changed_at: u64) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            c.pos_changed_at = changed_at;
        }
    }

    /// update the slot of the client
    /// returns true, if its captures have to be updated (slot changed & client is active)
    pub(crate) fn set_slot(&self, handle: ClientHandle, slot: Slot) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((c, s)) if c.slot != slot => {
                log::info!("client {handle} moved from {} to {slot}", c.slot);
                c.slot = slot;
                s.active
            }
            _ => false,
        }
    }

    pub(crate) fn own_pointer_speed(&self) -> u16 {
        self.own_pointer_speed.get()
    }

    pub(crate) fn set_own_pointer_speed(&self, percent: u16) {
        self.own_pointer_speed.set(percent);
    }

    /// The pointer speed of the client in percent, and when it was chosen, see
    /// [`ClientConfig::pointer_speed_changed_at`].
    pub(crate) fn pointer_speed(&self, handle: ClientHandle) -> Option<(u16, u64)> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(c, _)| (c.pointer_speed, c.pointer_speed_changed_at))
    }

    pub(crate) fn set_pointer_speed(&self, handle: ClientHandle, percent: u16, changed_at: u64) {
        if let Some((c, _)) = self.clients.borrow_mut().get_mut(&handle) {
            c.pointer_speed = percent;
            c.pointer_speed_changed_at = changed_at;
        }
    }

    /// By how much movement of this computer's mouse has to be multiplied so that the pointer is
    /// as fast on the client as here. Called for every movement.
    pub(crate) fn pointer_factor(&self, handle: ClientHandle) -> f64 {
        let own = self.own_pointer_speed.get();
        match self.clients.borrow().get(&handle) {
            Some((c, _)) if own != 0 => f64::from(c.pointer_speed) / f64::from(own),
            _ => 1.0,
        }
    }

    /// update the enter hook command of the client
    pub(crate) fn set_enter_hook(&self, handle: ClientHandle, enter_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.cmd = enter_hook;
        }
    }

    /// update the leave hook command of the client
    pub(crate) fn set_leave_hook(&self, handle: ClientHandle, leave_hook: Option<String>) {
        if let Some((c, _s)) = self.clients.borrow_mut().get_mut(&handle) {
            c.leave_cmd = leave_hook;
        }
    }

    /// set resolving status of the client
    pub(crate) fn set_resolving(&self, handle: ClientHandle, status: bool) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.resolving = status;
        }
    }

    /// whether a dns resolution is currently in flight for the client
    pub(crate) fn resolving(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .is_some_and(|(_, s)| s.resolving)
    }

    /// get the enter hook command
    pub(crate) fn get_enter_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.cmd.clone())
    }

    /// get the leave hook command
    pub(crate) fn get_leave_cmd(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.leave_cmd.clone())
    }

    /// returns all clients that are currently registered
    pub(crate) fn registered_clients(&self) -> Vec<ClientHandle> {
        self.clients.borrow().keys().copied().collect()
    }

    /// returns all clients that are currently active
    pub(crate) fn active_clients(&self) -> Vec<ClientHandle> {
        self.clients
            .borrow()
            .iter()
            .filter(|(_, (_, s))| s.active)
            .map(|(h, _)| *h)
            .collect()
    }

    /// whether `addr` is one of the addresses the client is configured to use
    pub(crate) fn has_addr(&self, handle: ClientHandle, addr: SocketAddr) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .is_some_and(|(c, s)| c.port == addr.port() && s.ips.contains(&addr.ip()))
    }

    /// The certificate the client must have, if it was added by pairing.
    pub(crate) fn fingerprint(&self, handle: ClientHandle) -> Option<String> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(c, _)| c.fingerprint.clone())
    }

    pub(crate) fn set_active_addr(&self, handle: ClientHandle, addr: Option<SocketAddr>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.active_addr = addr;
        }
    }

    /// Set whether the client can replay input (`None` if unknown). Returns whether that changed.
    pub(crate) fn set_alive(&self, handle: ClientHandle, alive: Option<bool>) -> bool {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            let changed = s.alive != alive;
            s.alive = alive;
            changed
        } else {
            false
        }
    }

    /// Set whether the client says that it is in game mode. Returns whether that changed.
    pub(crate) fn set_game_mode(&self, handle: ClientHandle, game_mode: bool) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((_, s)) => std::mem::replace(&mut s.game_mode, game_mode) != game_mode,
            None => false,
        }
    }

    pub(crate) fn game_mode(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .is_some_and(|(_, s)| s.game_mode)
    }

    /// Update which clients have a data connection, given all connected peers with their
    /// addresses. Returns the clients for which this changed.
    pub(crate) fn update_data_connected(
        &self,
        peers: &HashMap<String, IpAddr>,
    ) -> Vec<ClientHandle> {
        let mut changed = vec![];
        for (k, (c, s)) in self.clients.borrow_mut().iter_mut() {
            let connected = connected_peer(c, s, peers).is_some();
            if s.data_connected != connected {
                s.data_connected = connected;
                changed.push(*k);
            }
        }
        changed
    }

    /// Returns whether the suggestion changed.
    pub(crate) fn set_suggested_pointer_speed(
        &self,
        handle: ClientHandle,
        percent: Option<u16>,
    ) -> bool {
        match self.clients.borrow_mut().get_mut(&handle) {
            Some((_, s)) if s.suggested_pointer_speed != percent => {
                s.suggested_pointer_speed = percent;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn peer_system(&self, handle: ClientHandle) -> Option<System> {
        self.peer_systems.borrow().get(&handle).copied()
    }

    pub(crate) fn set_peer_system(&self, handle: ClientHandle, system: Option<System>) {
        let mut systems = self.peer_systems.borrow_mut();
        match system {
            Some(system) => systems.insert(handle, system),
            None => systems.remove(&handle),
        };
    }

    pub(crate) fn set_peer_commit(&self, handle: ClientHandle, commit: Option<[u8; 8]>) {
        if let Some((_, s)) = self.clients.borrow_mut().get_mut(&handle) {
            s.peer_commit = commit;
        }
    }

    pub(crate) fn active_addr(&self, handle: ClientHandle) -> Option<SocketAddr> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(_, s)| s.active_addr)
    }

    pub(crate) fn active(&self, handle: ClientHandle) -> bool {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
    }

    pub(crate) fn alive(&self, handle: ClientHandle) -> Option<bool> {
        self.clients
            .borrow()
            .get(&handle)
            .and_then(|(_, s)| s.alive)
    }

    pub(crate) fn get_port(&self, handle: ClientHandle) -> Option<u16> {
        self.clients.borrow().get(&handle).map(|(c, _)| c.port)
    }

    pub(crate) fn get_ips(&self, handle: ClientHandle) -> Option<HashSet<IpAddr>> {
        self.clients
            .borrow()
            .get(&handle)
            .map(|(_, s)| s.ips.clone())
    }
}

/// Whether a computer connected for clipboard and files is this client. A paired client is known
/// by its certificate, any other only by its addresses.
fn is_peer(config: &ClientConfig, state: &ClientState, fingerprint: &str, ip: IpAddr) -> bool {
    match &config.fingerprint {
        Some(expected) => expected == fingerprint,
        None => state.ips.contains(&ip),
    }
}

fn connected_peer<'a>(
    config: &ClientConfig,
    state: &ClientState,
    peers: &'a HashMap<String, IpAddr>,
) -> Option<&'a String> {
    peers
        .iter()
        .find(|(fingerprint, ip)| is_peer(config, state, fingerprint, **ip))
        .map(|(fingerprint, _)| fingerprint)
}

/// The client has another address now, so nothing that was reported through the connection to the
/// old one applies any more.
fn forget_connection(state: &mut ClientState) {
    state.active_addr = None;
    state.alive = None;
    state.game_mode = false;
    state.peer_commit = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        [192, 168, 0, last].into()
    }

    #[test]
    fn set_alive_reports_changes() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        assert!(!clients.set_alive(handle, None));
        assert!(clients.set_alive(handle, Some(true)));
        assert_eq!(clients.alive(handle), Some(true));
        assert!(!clients.set_alive(handle, Some(true)));
        assert!(clients.set_alive(handle, Some(false)));
        assert_eq!(clients.alive(handle), Some(false));

        assert!(!clients.set_alive(handle + 1, Some(true)), "unknown client");
    }

    #[test]
    fn late_lookup_result_does_not_reach_another_client() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_hostname(handle, Some("old".into()));
        clients.remove_client(handle);
        let removed = handle;
        let handle = clients.add_client();
        assert_ne!(handle, removed, "a late request would reach the new client");

        clients.set_dns_ips(removed, "old", vec![ip(1)]);
        assert_eq!(clients.get_ips(handle), Some(HashSet::new()));

        clients.set_hostname(handle, Some("new".into()));
        clients.set_dns_ips(handle, "old", vec![ip(1)]);
        clients.set_dns_ips(handle, "new", vec![ip(2)]);
        assert_eq!(clients.get_ips(handle), Some(HashSet::from([ip(2)])));
    }

    #[test]
    fn no_input_is_sent_to_an_address_that_was_removed() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![ip(1), ip(2)]);
        let addr = SocketAddr::new(ip(1), 4242);
        clients.set_active_addr(handle, Some(addr));
        clients.set_alive(handle, Some(true));

        clients.set_fix_ips(handle, vec![ip(1)]);
        assert_eq!(clients.active_addr(handle), Some(addr));
        clients.set_fix_ips(handle, vec![ip(2)]);
        assert_eq!(clients.active_addr(handle), None);
        assert_eq!(clients.alive(handle), None);
    }

    /// The old connection stays open until the client answers the next ping. Until then nothing
    /// may take it for the connection to the new port.
    #[test]
    fn changing_the_port_forgets_the_connection() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        clients.set_fix_ips(handle, vec![ip(1)]);
        let addr = SocketAddr::new(ip(1), mousehole_ipc::DEFAULT_PORT);
        clients.set_active_addr(handle, Some(addr));
        clients.set_alive(handle, Some(true));

        clients.set_port(handle, addr.port());
        assert_eq!(clients.active_addr(handle), Some(addr));
        clients.set_port(handle, 5000);
        assert_eq!(clients.active_addr(handle), None);
        assert_eq!(clients.alive(handle), None);
    }

    #[test]
    fn paired_client_is_known_by_its_certificate() {
        let clients = ClientManager::default();
        let by_hand = clients.add_client();
        clients.set_fix_ips(by_hand, vec![ip(1)]);
        let paired = clients.add_client();
        let config = ClientConfig {
            fingerprint: Some("b".into()),
            fix_ips: vec![ip(1)],
            ..Default::default()
        };
        clients.set_config(paired, config);
        clients.set_fix_ips(paired, vec![ip(1)]);

        // another computer at its address is not taken for it
        let peers = HashMap::from([("a".to_owned(), ip(1))]);
        assert_eq!(clients.peer_of_client(paired, &peers), None);
        assert_eq!(clients.peer_of_client(by_hand, &peers), Some("a".into()));
        assert_eq!(clients.client_of_peer("a", ip(1)), Some(by_hand));
        assert_eq!(clients.update_data_connected(&peers), vec![by_hand]);

        // it is found at an address that is not known yet
        let peers = HashMap::from([("a".to_owned(), ip(1)), ("b".to_owned(), ip(9))]);
        assert_eq!(clients.peer_of_client(paired, &peers), Some("b".into()));
        assert_eq!(clients.client_of_peer("b", ip(9)), Some(paired));
        assert_eq!(clients.client_of_peer("b", ip(1)), Some(paired));
        assert_eq!(clients.update_data_connected(&peers), vec![paired]);
    }

    #[test]
    fn data_connection_follows_addresses_and_peers() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        let connected = |peers: &[IpAddr]| {
            let peers = peers.iter().map(|ip| (ip.to_string(), *ip)).collect();
            let changed = clients.update_data_connected(&peers) == vec![handle];
            (changed, clients.get_state(handle).unwrap().1.data_connected)
        };
        assert_eq!(connected(&[ip(1)]), (false, false));
        // the peer was connected before the client got its address
        clients.set_fix_ips(handle, vec![ip(1)]);
        assert_eq!(connected(&[ip(1), ip(2)]), (true, true));
        assert_eq!(connected(&[ip(1)]), (false, true));
        assert_eq!(connected(&[]), (true, false));
    }

    #[test]
    fn new_clients_get_the_lowest_free_number() {
        let clients = ClientManager::default();
        let settings = ShortcutSettings::default();
        let shortcut = |handle| {
            let (config, _) = clients.get_state(handle).unwrap();
            config.shortcut.map(|s| s.to_string())
        };
        let (a, b) = (clients.add_client(), clients.add_client());
        clients.assign_shortcuts(&settings);
        assert_eq!(shortcut(a).as_deref(), Some("Ctrl+Alt+2"));
        assert_eq!(shortcut(b).as_deref(), Some("Ctrl+Alt+3"));

        // the others keep theirs, and one that was turned off stays off
        clients.remove_client(a);
        clients.set_shortcut(b, None, 1);
        let c = clients.add_client();
        clients.assign_shortcuts(&settings);
        assert_eq!(shortcut(b), None);
        assert_eq!(shortcut(c).as_deref(), Some("Ctrl+Alt+2"));
    }
}
