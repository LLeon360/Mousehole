//! The pointer moving to a client and back: what the user is told, and the commands run then.

use super::Service;
use crate::{
    capture::ICaptureEvent,
    connect::{ConnectFailure, ConnectionError},
};
use input_event::scancode;
use mousehole_ipc::{ClientHandle, DeviceLostReason, FrontendEvent, Status};
use std::fmt::{self, Display, Formatter};
use tokio::{process::Command, task::spawn_local};

impl Service {
    pub(super) fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Enter);
                self.active_control = Some(handle);
                self.notify_control_status();
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Leave);
                self.active_control = None;
                self.notify_control_status();
            }
            ICaptureEvent::ActiveClientLost(handle, reason) => {
                self.report_device_lost(handle, reason)
            }
        }
    }

    pub(super) fn set_switching_enabled(&mut self, enabled: bool) {
        if self.switching_enabled == enabled {
            return;
        }
        self.switching_enabled = enabled;
        log::info!(
            "edge switching {}",
            if enabled { "resumed" } else { "suspended" }
        );
        self.capture.set_switching_enabled(enabled);
        self.notify_frontend(FrontendEvent::SwitchingEnabled(enabled));
    }

    pub(super) fn handle_connect_failure(&mut self, failure: ConnectFailure) {
        let ConnectFailure { handle, error } = failure;
        if self.client_manager.get_state(handle).is_none() {
            return; // the client was removed while connecting
        }
        match error {
            ConnectionError::Unauthorized { addr, fingerprint } => {
                if self
                    .reported_unauthorized
                    .insert((handle, fingerprint.clone()))
                {
                    let name = self
                        .client_manager
                        .get_hostname(handle)
                        .unwrap_or_else(|| addr.ip().to_string());
                    self.notify_frontend(FrontendEvent::PeerNotAuthorized {
                        name,
                        fingerprint,
                        addr,
                    });
                }
            }
            _ => self.report_device_lost(handle, DeviceLostReason::Unreachable),
        }
    }

    fn report_device_lost(&mut self, handle: ClientHandle, reason: DeviceLostReason) {
        let client = self
            .client_manager
            .get_hostname(handle)
            .unwrap_or_else(|| format!("device {handle}"));
        log::warn!("no control over {client}: {reason:?}");
        self.notify_frontend(FrontendEvent::ActiveDeviceLost { client, reason });
    }

    /// Tell the frontends which client is being controlled, and how to get back.
    ///
    /// With the setting `show_control_indicator` off this reports that no client is, which also
    /// removes an indicator that is visible when the setting is changed.
    pub(super) fn notify_control_status(&mut self) {
        let active_client = self
            .active_control
            .filter(|_| self.config.show_control_indicator());
        let release_bind = active_client.map(|_| {
            // `return_bind` is the easier one to press, but optional
            let return_bind = self.config.return_bind();
            if return_bind.is_empty() {
                format_bind(&self.config.release_bind())
            } else {
                format_bind(&return_bind)
            }
        });
        self.notify_frontend(FrontendEvent::ControlStatus {
            active_client,
            release_bind,
        });
    }

    fn spawn_hook_command(&self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        spawn_local(async move {
            log::info!("spawning {kind} hook for client {handle}");
            let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{kind} hook for client {handle} ({cmd}) exited successfully");
                    } else {
                        log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}");
                    }
                }
                Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl Display for HookKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

/// The name of a key combination as shown to the user, for example `LeftCtrl+LeftAlt`.
fn format_bind(keys: &[scancode::Linux]) -> String {
    if keys.is_empty() {
        return "the release shortcut".to_string();
    }
    keys.iter()
        .map(|k| format!("{k:?}").trim_start_matches("Key").to_string())
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::format_bind;
    use input_event::scancode::Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift};

    #[test]
    fn key_combination_is_readable() {
        assert_eq!(
            format_bind(&[KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt]),
            "LeftCtrl+LeftShift+LeftMeta+LeftAlt"
        );
        assert_eq!(format_bind(&[]), "the release shortcut");
    }
}
