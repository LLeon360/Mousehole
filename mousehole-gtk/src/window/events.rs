//! What the window does with each event from the daemon.

use mousehole_ipc::{DeviceLostReason, FrontendEvent};

use adw::subclass::prelude::*;

use super::Window;
use crate::file_actions::file_count;

impl Window {
    pub(crate) fn handle_event(&self, event: FrontendEvent) {
        match event {
            FrontendEvent::Created(handle, client, state) => self.new_client(handle, client, state),
            FrontendEvent::Deleted(handle) => self.delete_client(handle),
            FrontendEvent::State(handle, config, state) => {
                self.update_client_config(handle, config);
                self.update_client_state(handle, state);
            }
            FrontendEvent::Enumerate(clients) => self.update_client_list(clients),
            FrontendEvent::DeskMap {
                shared,
                this_computer,
            } => {
                self.imp().desk_map.set((shared, this_computer));
                self.refresh_layout();
            }

            FrontendEvent::PortChanged(port, error) => self.update_port(port, error),
            FrontendEvent::PairingUnanswered { fingerprint } => {
                self.show_pairing_unanswered(&fingerprint);
            }
            FrontendEvent::ListenProblem(problem) => self.set_listen_problem(problem),
            FrontendEvent::ConfigProblem(problem) => self.set_config_problem(problem),
            FrontendEvent::CaptureStatus(s) => self.set_capture(s.into()),
            FrontendEvent::EmulationStatus(s) => self.set_emulation(s.into()),
            FrontendEvent::SwitchingEnabled(enabled) => self.set_switching_enabled(enabled),
            FrontendEvent::Shortcuts(settings) => self.set_shortcuts(settings),
            FrontendEvent::Keyboard(settings) => self.show_keyboard(settings),
            FrontendEvent::PointerSpeed(percent) => {
                self.imp().own_pointer_speed.show_speed(percent)
            }

            FrontendEvent::AuthorizedUpdated(keys) => self.set_authorized_keys(keys),
            FrontendEvent::PublicKeyFingerprint(fp) => self.set_own_fingerprint(&fp),
            FrontendEvent::ConnectionAttempt { fingerprint } => {
                self.request_authorization(&fingerprint)
            }
            FrontendEvent::PeerNotAuthorized {
                name,
                fingerprint,
                addr,
            } => self.show_peer_not_authorized(name, fingerprint, addr),
            FrontendEvent::DiscoveredPeer {
                name,
                fingerprint,
                addrs,
                port,
            } => self.add_discovered_peer(name, fingerprint, addrs, port),
            FrontendEvent::DiscoveredPeerLost { fingerprint } => {
                self.remove_discovered_peer(&fingerprint)
            }

            FrontendEvent::DeviceConnected { fingerprint, addr } => {
                let name = self.computer_name(&fingerprint);
                self.show_toast(&format!("{name} ({}) connected", addr.ip()));
            }
            FrontendEvent::DeviceEntered {
                fingerprint, pos, ..
            } => {
                let name = self.computer_name(&fingerprint);
                self.show_toast(&format!(
                    "{name} is controlling this computer (entered from the {pos})"
                ));
            }
            FrontendEvent::IncomingDisconnected(addr) => {
                self.show_toast(&format!("{} disconnected", addr.ip()));
            }
            FrontendEvent::ControlStatus {
                active_client,
                release_bind,
            } => self.set_control_status(active_client, release_bind),
            FrontendEvent::ActiveDeviceLost { client, reason } => {
                let msg = device_lost_message(&client, reason);
                self.show_toast(&msg);
                self.notify_desktop("active-device-lost", &msg);
            }

            FrontendEvent::IncomingFiles(paths) => {
                self.show_toast(&format!("Received {}", file_count(paths.len())));
                self.add_received_files(paths);
            }
            FrontendEvent::IncomingFilesPending {
                fingerprint,
                batch,
                files,
                total_bytes,
            } => self.prompt_incoming_files(fingerprint, batch, files, total_bytes),
            FrontendEvent::FileOfferExpired {
                fingerprint,
                batch,
                reason,
            } => self.dismiss_file_offer(fingerprint, batch, reason),
            FrontendEvent::FilesReceiveFailed {
                fingerprint,
                reason,
            } => {
                let name = self.computer_name(&fingerprint);
                self.show_toast(&format!("Could not receive files from {name}: {reason}"));
            }
            FrontendEvent::FilesSent { count, skipped } => {
                let they = if count == 1 { "it" } else { "they" };
                let mut msg = format!(
                    "Sent {}. The other computer shows whether {they} arrived.",
                    file_count(count)
                );
                if let Some(skipped) = skipped {
                    msg.push_str(&format!(" Not sent: {skipped}."));
                }
                self.show_toast(&msg);
            }
            FrontendEvent::FilesSendFailed(reason) => {
                self.show_toast(&format!("Could not send files: {reason}"));
            }
            FrontendEvent::ShelfUpdated(items) => self.update_shelf(items),
            FrontendEvent::ClipboardFailed(message) => self.show_toast(&message),

            // Answers to requests that only the command line makes.
            FrontendEvent::Pong(_) | FrontendEvent::FileOffers(_) => {}
            FrontendEvent::NoSuchClient(_) => {}
        }
    }
}

fn device_lost_message(name: &str, reason: DeviceLostReason) -> String {
    match reason {
        DeviceLostReason::EmulationUnavailable => format!(
            "{name} is not accepting input, so control is back on this computer. If it is \
             a Mac, check its Accessibility permission."
        ),
        DeviceLostReason::GameMode => {
            format!("{name} is in game mode, so the mouse and keyboard stay on this computer")
        }
        DeviceLostReason::Disconnected => {
            format!("Lost the connection to {name}, so control is back on this computer")
        }
        DeviceLostReason::Unreachable => {
            format!("Could not reach {name}, so control is back on this computer")
        }
        DeviceLostReason::DifferentComputer => format!(
            "A different computer answered at the address of {name}, so nothing was sent to \
             it. If {name} was reinstalled, remove it and pair it again."
        ),
        DeviceLostReason::ThisComputer => format!(
            "The address of {name} belongs to this computer. Enter the name or address of the \
             other computer instead."
        ),
    }
}
