//! Finds other computers that run Mousehole on the local network, over mDNS / DNS-SD.
//!
//! Every daemon announces its name, port and certificate fingerprint, so that the user can pick a
//! computer from a list and does not have to type its address. Anyone on the network can announce
//! anything, so this decides nothing about trust: a connection still requires that the user has
//! authorized the certificate (see [`crate::crypto`]).

use std::{collections::HashMap, net::IpAddr};

use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};

/// The name may be at most 15 bytes long (RFC 6763).
const SERVICE_TYPE: &str = "_mousehole._udp.local.";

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
    /// fingerprints by service name, as only the name is known when a service is removed
    fullname_to_fp: HashMap<String, String>,
    instance_name: String,
    host_name: String,
    version: String,
}

impl Discovery {
    /// `instance_name` is the name other computers show to their user.
    pub(crate) fn new(
        port: u16,
        fingerprint: String,
        instance_name: &str,
    ) -> Result<Self, DiscoveryError> {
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
            fullname_to_fp: HashMap::new(),
            instance_name: instance_name.to_string(),
            host_name: format!("mousehole-{fp_compact}.local."),
            version,
        };
        discovery.announce(port)?;
        Ok(discovery)
    }

    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    /// Announce this computer, replacing an earlier announcement with another port.
    fn announce(&self, port: u16) -> Result<(), DiscoveryError> {
        let Some(daemon) = &self.daemon else {
            return Ok(());
        };
        let properties = [
            (TXT_FINGERPRINT, self.our_fingerprint.as_str()),
            (TXT_NAME, self.instance_name.as_str()),
            (TXT_VERSION, self.version.as_str()),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &self.instance_name,
            &self.host_name,
            "",
            port,
            &properties[..],
        )?
        // fills in the addresses of this computer and keeps them up to date
        .enable_addr_auto();
        daemon.register(info)?;
        Ok(())
    }

    pub(crate) fn change_port(&mut self, port: u16) {
        if let Err(e) = self.announce(port) {
            log::warn!("failed to announce the new port {port}: {e}");
        }
    }

    /// Wait for the next event, forever if discovery is disabled.
    pub(crate) async fn event(&mut self) -> DiscoveryEvent {
        loop {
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
                    self.fullname_to_fp
                        .insert(info.get_fullname().to_string(), fingerprint.clone());
                    return DiscoveryEvent::Found {
                        name,
                        fingerprint,
                        addrs,
                        port,
                    };
                }
                ServiceEvent::ServiceRemoved(_ty, fullname) => {
                    if let Some(fingerprint) = self.fullname_to_fp.remove(&fullname) {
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
    use std::time::Duration;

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
