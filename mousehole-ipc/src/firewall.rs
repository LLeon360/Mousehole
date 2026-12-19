//! Letting other computers reach this one through its firewall.
//!
//! A blocked port is the most common reason two computers never connect: Windows drops incoming
//! connections by default, and macOS and Linux do so when their firewall is on. [`suggestions`]
//! lists the commands that open Mousehole's port and those that check the result. The window and
//! `mousehole cli doctor` show the same list. [`elevated_apply_command`] runs the ones that
//! change something behind a single administrator prompt.
//!
//! The commands for every system can be built on any system, so all of them are tested everywhere.

use std::fmt;

mod linux;
mod macos;
mod quote;
mod status;
mod windows;

pub use status::{
    FirewallStatus, InboundProbes, classify_inbound_status, detect_inbound_status, inbound_probes,
};
pub use windows::{parse_windows_allow_rule, parse_windows_block_rule};

/// The operating systems there are setup commands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
}

impl fmt::Display for TargetOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TargetOs::Windows => "Windows",
            TargetOs::MacOs => "macOS",
            TargetOs::Linux => "Linux",
        })
    }
}

/// The system this program was built for, or `None` if there are no setup commands for it.
pub fn host_os() -> Option<TargetOs> {
    if cfg!(target_os = "windows") {
        Some(TargetOs::Windows)
    } else if cfg!(target_os = "macos") {
        Some(TargetOs::MacOs)
    } else if cfg!(target_os = "linux") {
        Some(TargetOs::Linux)
    } else {
        None
    }
}

/// A command the user can run, with an explanation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub description: String,
    /// the program followed by its arguments, unquoted
    pub command: Vec<String>,
    /// The command changes the firewall and needs administrator rights. The others only check
    /// something.
    pub needs_admin: bool,
    os: TargetOs,
}

impl Suggestion {
    fn change(os: TargetOs, description: &str, command: &[&str]) -> Self {
        Self {
            description: description.into(),
            command: command.iter().map(|arg| arg.to_string()).collect(),
            needs_admin: true,
            os,
        }
    }

    fn check(os: TargetOs, description: &str, command: Vec<String>) -> Self {
        Self {
            description: description.into(),
            command,
            needs_admin: false,
            os,
        }
    }

    /// The command as a line that can be pasted into a terminal of the system it is for.
    pub fn shell(&self) -> String {
        match self.os {
            TargetOs::Windows => quote::windows_command_line(&self.command),
            TargetOs::MacOs | TargetOs::Linux => quote::sh_command_line(&self.command),
        }
    }
}

/// The commands that let Mousehole, installed at `exe` and listening on `port`, through the
/// firewall of `os`, in the order to run them, followed by commands that check the result.
pub fn suggestions(os: TargetOs, exe: &str, port: u16) -> Vec<Suggestion> {
    match os {
        TargetOs::Windows => windows::suggestions(exe, port),
        TargetOs::MacOs => macos::suggestions(exe),
        TargetOs::Linux => linux::suggestions(port),
    }
}

/// The [`suggestions`] that change the firewall, without the checks.
pub fn apply_commands(os: TargetOs, exe: &str, port: u16) -> Vec<Suggestion> {
    let mut commands = suggestions(os, exe, port);
    commands.retain(|s| s.needs_admin);
    commands
}

/// A single command that runs `commands` with administrator rights after one prompt by the
/// operating system. It needs no terminal, so the window can run it. Returns `None` if there is
/// nothing to run.
pub fn elevated_apply_command(os: TargetOs, commands: &[Suggestion]) -> Option<Vec<String>> {
    if commands.is_empty() {
        return None;
    }
    Some(match os {
        TargetOs::Linux => linux::elevated(commands),
        TargetOs::Windows => windows::elevated(commands),
        TargetOs::MacOs => macos::elevated(commands),
    })
}

/// The command without a leading `sudo`, which would ask for a password on a terminal that the
/// window does not have.
fn without_sudo(command: &[String]) -> &[String] {
    match command {
        [first, rest @ ..] if first == "sudo" => rest,
        _ => command,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [TargetOs; 3] = [TargetOs::Windows, TargetOs::MacOs, TargetOs::Linux];

    #[test]
    fn applies_only_commands_that_change_something() {
        for os in ALL {
            let apply = apply_commands(os, "/usr/bin/mousehole", 4242);
            assert!(!apply.is_empty());
            assert!(apply.iter().all(|s| s.needs_admin));
        }
    }

    #[test]
    fn nothing_to_apply_yields_no_command() {
        for os in ALL {
            assert_eq!(elevated_apply_command(os, &[]), None);
        }
    }
}
