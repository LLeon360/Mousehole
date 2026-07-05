//! LAN peer discovery over mDNS / DNS-SD.
//!
//! Each daemon advertises a `_lan-mouse._udp.local.` service on its input/data
//! plane port, carrying its public-key fingerprint, a human-readable name and
//! the build's short commit in TXT records. It simultaneously browses for the
//! same service type so peers on the same link show up automatically — removing
//! the need to type a hostname/IP or copy a 64-hex fingerprint by hand.
//!
//! Discovery is a *convenience* layer only: it never makes a trust decision.
//! The advertised fingerprint is public (a hash of a public key), and an
//! actual connection is still gated by explicit authorization + TLS/DTLS
//! fingerprint pinning (see [`crate::crypto`]).

use std::{collections::HashMap, net::IpAddr};

use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};

/// mDNS service type for Lan Mouse. The service-name label (`_lan-mouse`) is 10
/// bytes, within the 15-byte limit mandated by RFC 6763 / enforced by `mdns-sd`.
const SERVICE_TYPE: &str = "_lan-mouse._udp.local.";

/// TXT record keys.
const TXT_FINGERPRINT: &str = "fp";
const TXT_NAME: &str = "name";
const TXT_VERSION: &str = "ver";

#[derive(Debug, thiserror::Error)]
pub(crate) enum DiscoveryError {
    #[error("mdns error: {0}")]
    Mdns(#[from] mdns_sd::Error),
}

/// A peer that appeared on / disappeared from the local network.
#[derive(Debug, Clone)]
pub(crate) enum DiscoveryEvent {
    /// A peer was resolved on the LAN.
    Found {
        /// Human-readable label (the peer's `name` TXT, else its hostname).
        name: String,
        /// The peer's SHA-256 certificate fingerprint (its stable identity).
        fingerprint: String,
        /// Addresses the peer advertised.
        addrs: Vec<IpAddr>,
        /// The port the peer listens on (input + data plane share it).
        port: u16,
    },
    /// A previously-found peer's advertisement expired.
    Lost { fingerprint: String },
}

/// Advertises this device and browses for peers. When mDNS is unavailable
/// (e.g. a sandbox without multicast) discovery is *disabled* rather than
/// fatal: [`Discovery::event`] simply never resolves and the daemon keeps
/// running with manual client setup.
pub(crate) struct Discovery {
    /// Kept alive so the advertisement/browse stay registered; dropping it
    /// (or calling [`Discovery::terminate`]) tears the daemon down.
    daemon: Option<ServiceDaemon>,
    /// Stream of browse events; `None` when discovery is disabled.
    events: Option<Receiver<ServiceEvent>>,
    /// Our own fingerprint, used to filter our own advertisement out.
    our_fingerprint: String,
    /// Maps a service fullname back to its fingerprint so a `ServiceRemoved`
    /// (which only carries the fullname) can be reported as a `Lost`.
    fullname_to_fp: HashMap<String, String>,
    /// Our advertised instance label / host label / build, kept so the service
    /// can be re-registered (e.g. on a port change) without re-deriving them.
    instance_name: String,
    host_name: String,
    version: String,
}

impl Discovery {
    /// Start advertising + browsing. `instance_name` is the human-facing label
    /// (typically the machine hostname).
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
        let properties = [
            (TXT_FINGERPRINT, fingerprint.as_str()),
            (TXT_NAME, instance_name),
            (TXT_VERSION, version.as_str()),
        ];

        // A unique, DNS-legal host label keeps address records from colliding
        // when two machines happen to share a hostname; the fingerprint is the
        // stable identity, so derive the suffix from it.
        let fp_compact: String = fingerprint.chars().filter(|c| *c != ':').take(12).collect();
        let host_name = format!("lan-mouse-{fp_compact}.local.");

        let info = Self::service_info(instance_name, &host_name, &properties, port)?;
        daemon.register(info)?;

        Ok(Self {
            daemon: Some(daemon),
            events: Some(events),
            our_fingerprint: fingerprint,
            fullname_to_fp: HashMap::new(),
            instance_name: instance_name.to_string(),
            host_name,
            version,
        })
    }

    /// Build the advertised `ServiceInfo`. `enable_addr_auto` lets the daemon
    /// fill in (and keep current) this host's interface addresses, so no
    /// explicit IPs are passed.
    fn service_info(
        instance_name: &str,
        host_name: &str,
        properties: &[(&str, &str)],
        port: u16,
    ) -> Result<ServiceInfo, DiscoveryError> {
        Ok(
            ServiceInfo::new(SERVICE_TYPE, instance_name, host_name, "", port, properties)?
                .enable_addr_auto(),
        )
    }

    /// A discovery handle that advertises/browses nothing — used when mDNS
    /// could not be started so the daemon degrades to manual client setup.
    pub(crate) fn disabled() -> Self {
        Self {
            daemon: None,
            events: None,
            our_fingerprint: String::new(),
            fullname_to_fp: HashMap::new(),
            instance_name: String::new(),
            host_name: String::new(),
            version: String::new(),
        }
    }

    /// Re-register the advertisement on the new port so peers discover the
    /// current listen port. No-op when discovery is disabled. `register`
    /// replaces an existing service with the same fullname, so the SRV record's
    /// port is updated in place.
    pub(crate) fn change_port(&mut self, port: u16) {
        let Some(daemon) = self.daemon.as_ref() else {
            return;
        };
        let properties = [
            (TXT_FINGERPRINT, self.our_fingerprint.as_str()),
            (TXT_NAME, self.instance_name.as_str()),
            (TXT_VERSION, self.version.as_str()),
        ];
        match Self::service_info(&self.instance_name, &self.host_name, &properties, port)
            .and_then(|info| daemon.register(info).map_err(Into::into))
        {
            Ok(()) => log::debug!("re-advertised mDNS service on port {port}"),
            Err(e) => log::warn!("failed to re-advertise mDNS service on port {port}: {e}"),
        }
    }

    /// Resolve the next discovery event. Never resolves when discovery is
    /// disabled, so it can sit in a `tokio::select!` without busy-looping.
    pub(crate) async fn event(&mut self) -> DiscoveryEvent {
        loop {
            let Some(events) = self.events.as_ref() else {
                std::future::pending::<()>().await;
                unreachable!("pending future never resolves");
            };
            let service_event = match events.recv_async().await {
                Ok(event) => event,
                Err(_) => {
                    // daemon gone; disable and park so select! stays quiet
                    self.events = None;
                    continue;
                }
            };
            match service_event {
                ServiceEvent::ServiceResolved(info) => {
                    let Some(fingerprint) = info.get_property_val_str(TXT_FINGERPRINT) else {
                        continue; // not one of ours (no fingerprint TXT)
                    };
                    let fingerprint = fingerprint.to_string();
                    if fingerprint == self.our_fingerprint {
                        continue; // our own advertisement
                    }
                    let name = info
                        .get_property_val_str(TXT_NAME)
                        .unwrap_or_else(|| info.get_hostname())
                        .to_string();
                    let addrs: Vec<IpAddr> = info
                        .get_addresses()
                        .iter()
                        .map(|ip| ip.to_ip_addr())
                        .collect();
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
            // best-effort; the daemon thread exits when the handle drops
            let _ = daemon.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Two daemons on the same host should discover each other over real mDNS,
    /// each filtering out its own advertisement. Ignored by default because it
    /// needs a multicast-capable network interface (not guaranteed in CI
    /// sandboxes); run with `cargo test -p lan-mouse -- --ignored`.
    #[tokio::test]
    #[ignore = "requires a multicast-capable interface; run with --ignored"]
    async fn two_instances_discover_each_other() {
        let fp_a = "aa:aa:aa:aa".to_string();
        let fp_b = "bb:bb:bb:bb".to_string();

        let mut a = Discovery::new(4242, fp_a.clone(), "host-a").expect("start a");
        let mut b = Discovery::new(4242, fp_b.clone(), "host-b").expect("start b");

        // b must see a's advertisement (and not its own).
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

        // and symmetrically, a must see b.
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
