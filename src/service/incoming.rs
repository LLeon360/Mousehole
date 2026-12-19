//! Other computers controlling this one, and the port they connect to.

use super::Service;
use crate::{capture::CaptureType, emulation::EmulationEvent};
use mousehole_ipc::{ClientHandle, FrontendEvent, Position, Status};
use std::net::SocketAddr;

/// Capture handles from here on belong to incoming connections, lower ones to clients.
const ENTER_HANDLE_BEGIN: ClientHandle = ClientHandle::MAX / 2 + 1;

/// A computer whose pointer has entered this one. The edge it came from is captured under a
/// handle of its own, which is how we notice that the pointer goes back.
#[derive(Debug)]
pub(super) struct Incoming {
    fingerprint: String,
    pub(super) addr: SocketAddr,
    pos: Position,
}

impl Service {
    pub(super) fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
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
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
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
            EmulationEvent::ReleaseNotify => self.capture.release(),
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
        if self.port != port {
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
        self.share.change_port(port);
        self.discovery.change_port(port);
        self.notify_frontend(FrontendEvent::PortChanged(port, None));
        if changed {
            self.config.set_port(port);
            self.save_config();
        }
    }

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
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

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }
}
