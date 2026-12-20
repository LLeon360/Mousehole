//! Finds other computers that run Mousehole on the local network, over mDNS / DNS-SD.
//!
//! Every daemon announces its name, port and certificate fingerprint, so that the user can pick a
//! computer from a list and does not have to type its address. Anyone on the network can announce
//! anything, so this decides nothing about trust: a connection still requires that the user has
//! authorized the certificate (see [`crate::crypto`]).

use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    time::Duration,
};

use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};

/// The name may be at most 15 bytes long (RFC 6763).
const SERVICE_TYPE: &str = "_mousehole._udp.local.";

/// How often to repeat the announcement. Others forget an address after two minutes, and on some
/// networks the question whether it is still valid, which they send before that, never arrives.
pub(crate) const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(45);

/// A label in DNS is at most this many bytes long.
const MAX_LABEL: usize = 63;

// keys of the TXT records
const TXT_FINGERPRINT: &str = "fp";
const TXT_NAME: &str = "name";
const TXT_VERSION: &str = "ver";

#[derive(Debug, thiserror::Error)]
pub(crate) enum DiscoveryError {
    #[error("mdns error: {0}")]
    Mdns(#[from] mdns_sd::Error),
}

#[derive(Debug, Clone)]
pub(crate) enum DiscoveryEvent {
    Found {
        /// name to show to the user
        name: String,
        /// SHA-256 fingerprint of the peer's certificate
        fingerprint: String,
        addrs: Vec<IpAddr>,
        /// the port the peer listens on, for input as well as for clipboard and files
        port: u16,
    },
    /// the peer is not announced any more
    Lost { fingerprint: String },
}

/// Announces this computer and looks for others. If it is disabled, because multicast is not
/// available, clients can still be added by hand.
#[derive(Default)]
pub(crate) struct Discovery {
    /// stops when it is dropped, `None` if discovery is disabled
    daemon: Option<ServiceDaemon>,
    events: Option<Receiver<ServiceEvent>>,
    our_fingerprint: String,
    services: Services,
    /// found out, but not returned yet
    pending: VecDeque<DiscoveryEvent>,
    /// the name to show to the user
    name: String,
    /// the name of the service, which is different for every certificate
    instance_name: String,
    port: u16,
    host_name: String,
    version: String,
}

/// The fingerprint of each announced service, by the name of the service. Only the name is known
/// when a service is removed.
#[derive(Default)]
struct Services(HashMap<String, String>);

impl Services {
    /// Returns the fingerprint of a computer that is gone, because another one has its name now.
    fn found(&mut self, service: String, fingerprint: String) -> Option<String> {
        let previous = self.0.insert(service, fingerprint)?;
        self.unless_announced(previous)
    }

    /// Returns the fingerprint of the computer that is gone.
    fn removed(&mut self, service: &str) -> Option<String> {
        let fingerprint = self.0.remove(service)?;
        self.unless_announced(fingerprint)
    }

    /// A computer can have two services for a while, for example after an update that names the
    /// service differently.
    fn unless_announced(&self, fingerprint: String) -> Option<String> {
        (!self.0.values().any(|f| *f == fingerprint)).then_some(fingerprint)
    }
}

/// Without the fingerprint, two computers with the same hostname, or a computer before and after
/// it got a new certificate, would be one service to others.
fn instance_name(name: &str, fp_compact: &str) -> String {
    let suffix = format!(" ({fp_compact})");
    let mut end = name.len().min(MAX_LABEL - suffix.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &name[..end])
}

impl Discovery {
    /// `name` is the name other computers show to their user.
    pub(crate) fn new(port: u16, fingerprint: String, name: &str) -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new()?;
        let events = daemon.browse(SERVICE_TYPE)?;
        let version = String::from_utf8_lossy(&crate::config::local_commit())
            .trim_end_matches('?')
            .to_string();
        // two computers can have the same hostname, but not the same fingerprint
        let fp_compact: String = fingerprint.chars().filter(|c| *c != ':').take(12).collect();
        let discovery = Self {
            daemon: Some(daemon),
            events: Some(events),
            our_fingerprint: fingerprint,
            services: Services::default(),
            pending: VecDeque::new(),
            name: name.to_string(),
            instance_name: instance_name(name, &fp_compact),
            port,
            host_name: format!("mousehole-{fp_compact}.local."),
            version,
        };
        discovery.announce()?;
        Ok(discovery)
    }

    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    /// Announce this computer, replacing an earlier announcement with another port.
    fn announce(&self) -> Result<(), DiscoveryError> {
        let Some(daemon) = &self.daemon else {
            return Ok(());
        };
        let properties = [
            (TXT_FINGERPRINT, self.our_fingerprint.as_str()),
            (TXT_NAME, self.name.as_str()),
            (TXT_VERSION, self.version.as_str()),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &self.instance_name,
            &self.host_name,
            "",
            self.port,
            &properties[..],
        )?
        // fills in the addresses of this computer and keeps them up to date
        .enable_addr_auto();
        daemon.register(info)?;
        Ok(())
    }

    pub(crate) fn change_port(&mut self, port: u16) {
        self.port = port;
        self.announce_again();
    }

    /// Call it every [`ANNOUNCE_INTERVAL`].
    pub(crate) fn announce_again(&self) {
        if let Err(e) = self.announce() {
            log::warn!("failed to announce this computer on the network: {e}");
        }
    }

    /// Wait for the next event, forever if discovery is disabled.
    pub(crate) async fn event(&mut self) -> DiscoveryEvent {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return event;
            }
            let Some(events) = self.events.as_ref() else {
                std::future::pending::<()>().await;
                unreachable!("pending future never resolves");
            };
            let service_event = match events.recv_async().await {
                Ok(event) => event,
                Err(_) => {
                    // the mDNS thread has stopped; asking again would return at once, forever
                    self.events = None;
                    continue;
                }
            };
            match service_event {
                ServiceEvent::ServiceResolved(info) => {
                    let Some(fingerprint) = info.get_property_val_str(TXT_FINGERPRINT) else {
                        continue;
                    };
                    let fingerprint = fingerprint.to_string();
                    if fingerprint == self.our_fingerprint {
                        continue; // this is us
                    }
                    let name = info
                        .get_property_val_str(TXT_NAME)
                        .unwrap_or_else(|| info.get_hostname())
                        .to_string();
                    let mut addrs: Vec<IpAddr> = info
                        .get_addresses()
                        .iter()
                        .map(|ip| ip.to_ip_addr())
                        .collect();
                    addrs.sort(); // IPv4 first, which is easier to recognize
                    let port = info.get_port();
                    let gone = self
                        .services
                        .found(info.get_fullname().to_string(), fingerprint.clone());
                    if let Some(fingerprint) = gone {
                        self.pending.push_back(DiscoveryEvent::Lost { fingerprint });
                    }
                    return DiscoveryEvent::Found {
                        name,
                        fingerprint,
                        addrs,
                        port,
                    };
                }
                ServiceEvent::ServiceRemoved(_ty, fullname) => {
                    if let Some(fingerprint) = self.services.removed(&fullname) {
                        return DiscoveryEvent::Lost { fingerprint };
                    }
                }
                _ => continue,
            }
        }
    }

    /// Stop advertising and browsing.
    pub(crate) fn terminate(&mut self) {
        self.events = None;
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computer_is_lost_when_another_one_takes_its_name() {
        let mut services = Services::default();
        let (a, b) = ("aa".to_string(), "bb".to_string());
        assert_eq!(services.found("host".into(), a.clone()), None);
        assert_eq!(services.found("host".into(), a.clone()), None);
        assert_eq!(services.found("host".into(), b.clone()), Some(a));
        assert_eq!(services.removed("host"), Some(b));
        assert_eq!(services.removed("host"), None);
    }

    #[test]
    fn a_computer_with_two_names_is_lost_with_the_last_one() {
        let mut services = Services::default();
        services.found("old name".into(), "aa".into());
        services.found("new name".into(), "aa".into());
        assert_eq!(services.removed("old name"), None);
        assert_eq!(services.removed("new name"), Some("aa".into()));
    }

    #[test]
    fn the_service_name_is_unique_and_fits() {
        assert_eq!(instance_name("host", "0123456789ab"), "host (0123456789ab)");
        let long = instance_name(&"ü".repeat(60), "0123456789ab");
        assert!(long.len() <= MAX_LABEL && long.ends_with("ü (0123456789ab)"));
    }

    #[tokio::test]
    #[ignore = "requires a multicast-capable interface; run with --ignored"]
    async fn two_instances_discover_each_other() {
        let fp_a = "aa:aa:aa:aa".to_string();
        let fp_b = "bb:bb:bb:bb".to_string();

        let mut a = Discovery::new(4242, fp_a.clone(), "host-a").expect("start a");
        let mut b = Discovery::new(4242, fp_b.clone(), "host-b").expect("start b");

        let name_a = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let DiscoveryEvent::Found {
                    name, fingerprint, ..
                } = b.event().await
                {
                    assert_ne!(fingerprint, fp_b, "must not discover itself");
                    if fingerprint == fp_a {
                        return name;
                    }
                }
            }
        })
        .await
        .expect("b did not discover a within 15s");
        assert_eq!(name_a, "host-a");

        let name_b = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let DiscoveryEvent::Found {
                    name, fingerprint, ..
                } = a.event().await
                {
                    if fingerprint == fp_b {
                        return name;
                    }
                }
            }
        })
        .await
        .expect("a did not discover b within 15s");
        assert_eq!(name_b, "host-b");

        a.terminate();
        b.terminate();
    }
}
