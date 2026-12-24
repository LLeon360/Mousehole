//! Other computers controlling this one, and the port they connect to.

use super::Service;
use crate::{capture::CaptureType, emulation::EmulationEvent};
use mousehole_ipc::{ClientHandle, FrontendEvent, Position, Slot, Status};
use std::net::SocketAddr;

/// Capture handles from here on belong to incoming connections, lower ones to clients.
const ENTER_HANDLE_BEGIN: ClientHandle = ClientHandle::MAX / 2 + 1;

/// A computer whose pointer has entered this one. The edge it came from is captured under a
/// handle of its own, which is how we notice that the pointer goes back.
#[derive(Debug)]
pub(super) struct Incoming {
    fingerprint: String,
    pub(super) addr: SocketAddr,
    pub(super) pos: Position,
    /// whether its pointer is on this computer now, from its `Enter` until its `Leave`
    here: bool,
}

impl Service {
    pub(super) fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            // a client with an address of this computer, see `DeviceLostReason::ThisComputer`
            EmulationEvent::ConnectionAttempt { fingerprint }
                if fingerprint == self.public_key_fingerprint => {}
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
                self.set_here(addr, true);
            }
            EmulationEvent::Disconnected { addr, reason } => {
                let name = self.incoming_name(addr);
                if let Some(addr) = self.remove_incoming(addr) {
                    log::info!("{name} cannot control this computer any more: {reason}");
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::Onward { addr, edges } => self.update_watches(addr, edges),
            EmulationEvent::Left { addr } => {
                self.set_here(addr, false);
                log::info!(
                    "{} stopped controlling this computer",
                    self.incoming_name(addr)
                );
            }
            EmulationEvent::PortChanged(Ok(port)) => self.port_changed(port),
            EmulationEvent::PortChanged(Err(e)) => {
                self.notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}"))))
            }
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => self
                .capture
                .release("another computer is controlling this one"),
            EmulationEvent::Connected { addr, fingerprint } => {
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // a computer that is not also a client has no place where its version is shown
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
        }
    }

    pub(super) fn change_port(&mut self, port: u16) {
        if self.port != port || self.listen_problem.is_some() {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    /// The listener for input has moved to `port`. The data plane uses the same number, and
    /// peers on the network have to learn about it.
    fn port_changed(&mut self, port: u16) {
        let changed = self.port != port;
        self.port = port;
        self.listen_problem = None;
        self.share.change_port(port);
        self.discovery.change_port(port);
        self.notify_frontend(FrontendEvent::PortChanged(port, None));
        self.notify_frontend(FrontendEvent::ListenProblem(None));
        if changed {
            self.config.set_port(port);
            self.save_config();
        }
    }

    /// The name under which the computer at this address was authorized, for the log.
    pub(super) fn incoming_name(&self, addr: SocketAddr) -> String {
        let fingerprint = self
            .incoming_conn_info
            .values()
            .find(|i| i.addr == addr)
            .map(|i| &i.fingerprint);
        let authorized = self.authorized_keys.read().expect("lock");
        match fingerprint.and_then(|fp| authorized.get(fp)) {
            Some(name) => format!("{name} ({addr})"),
            None => addr.to_string(),
        }
    }

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture
            .create(handle, Slot::adjacent(pos), CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
                here: false,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = self
            .incoming_conn_info
            .values()
            .find(|i| i.addr == addr)
            .expect("no such client");
        if incoming.fingerprint != fingerprint || incoming.pos != pos {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    /// Watch the edges behind which the arrangement of a controlling computer has something,
    /// and stop doing so for `None`. The edge it entered at is watched in any case.
    fn update_watches(&mut self, addr: SocketAddr, edges: Option<u8>) {
        let Some(incoming) = self
            .incoming_conn_info
            .values_mut()
            .find(|i| i.addr == addr)
        else {
            return;
        };
        // `None` means that it left, or has not repeated its list for a while
        incoming.here = edges.is_some();
        let entry = incoming.pos;
        // the bits are numbered like the positions of the messages
        let wanted: Vec<Position> = [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ]
        .into_iter()
        .enumerate()
        .filter(|&(bit, pos)| pos != entry && edges.is_some_and(|e| e & (1 << bit) != 0))
        .map(|(_, pos)| pos)
        .collect();

        let stale: Vec<_> = self
            .watches
            .iter()
            .filter(|(_, (a, pos))| *a == addr && !wanted.contains(pos))
            .map(|(&handle, _)| handle)
            .collect();
        for handle in stale {
            self.watches.remove(&handle);
            self.capture.destroy(handle);
        }
        for pos in wanted {
            if self.watches.values().any(|&w| w == (addr, pos)) {
                continue;
            }
            let handle = ENTER_HANDLE_BEGIN + self.next_trigger_handle;
            self.next_trigger_handle += 1;
            self.watches.insert(handle, (addr, pos));
            self.capture
                .create(handle, Slot::adjacent(pos), CaptureType::EnterOnly);
        }
        self.update_driven();
    }

    /// Note that the pointer of the computer at `addr` is here, or that it is gone. While it is
    /// here, crossing an edge with it only gives control back: without that, this computer would
    /// take control of the other one with the other one's pointer, and both bounce to and fro.
    fn set_here(&mut self, addr: SocketAddr, here: bool) {
        for incoming in self.incoming_conn_info.values_mut() {
            if incoming.addr == addr {
                incoming.here = here;
            }
        }
        self.update_driven();
    }

    fn update_driven(&mut self) {
        self.capture
            .set_driven(self.incoming_conn_info.values().any(|i| i.here));
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.update_watches(addr, None);
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }
}
