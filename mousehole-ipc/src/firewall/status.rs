//! Finding out whether the firewall lets Mousehole through, without administrator rights. This
//! is only implemented for Windows.

use std::{fmt, process::Command};

use super::{TargetOs, parse_windows_allow_rule, parse_windows_block_rule, windows};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirewallStatus {
    /// a rule allows incoming connections
    Allowed,
    /// No rule allows incoming connections, so Windows drops them.
    Missing,
    /// A rule blocks incoming connections, whatever other rules allow.
    Blocked,
    /// It could not be found out. This is no reason to warn the user.
    Unknown,
}

impl fmt::Display for FirewallStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FirewallStatus::Allowed => "Allowed",
            FirewallStatus::Missing => "Missing",
            FirewallStatus::Blocked => "Blocked",
            FirewallStatus::Unknown => "Unknown",
        })
    }
}

/// Commands whose output tells the [`FirewallStatus`]. Each takes a second or two, so the window
/// runs them in the background instead of calling [`detect_inbound_status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundProbes {
    /// lists the rules that allow Mousehole, see [`parse_windows_allow_rule`]
    pub allow_rule: Vec<String>,
    /// lists the rules that block Mousehole, see [`parse_windows_block_rule`]
    pub block_rule: Vec<String>,
}

/// The commands that detect the status for the program at `exe`, or `None` if that is not
/// implemented for `os`.
pub fn inbound_probes(os: TargetOs, exe: &str) -> Option<InboundProbes> {
    match os {
        TargetOs::Windows => Some(InboundProbes {
            allow_rule: windows::rules_query(exe, "Allow"),
            block_rule: windows::rules_query(exe, "Block"),
        }),
        TargetOs::MacOs | TargetOs::Linux => None,
    }
}

/// The status that follows from the two probes.
pub fn classify_inbound_status(allow_present: bool, block_present: bool) -> FirewallStatus {
    if block_present {
        FirewallStatus::Blocked
    } else if allow_present {
        FirewallStatus::Allowed
    } else {
        FirewallStatus::Missing
    }
}

/// Runs the [`inbound_probes`] and waits for the result.
pub fn detect_inbound_status(os: TargetOs, exe: &str) -> FirewallStatus {
    let Some(probes) = inbound_probes(os, exe) else {
        return FirewallStatus::Unknown;
    };
    let (Some(allow), Some(block)) = (output(&probes.allow_rule), output(&probes.block_rule))
    else {
        return FirewallStatus::Unknown;
    };
    classify_inbound_status(
        parse_windows_allow_rule(&allow),
        parse_windows_block_rule(&block),
    )
}

/// What a command prints, or `None` if it cannot be started. The exit status is ignored because
/// PowerShell also reports failure if there are no matching rules.
fn output(command: &[String]) -> Option<String> {
    let (program, args) = command.split_first()?;
    let output = Command::new(program).args(args).output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocking_rule_wins_over_an_allowing_one() {
        assert_eq!(classify_inbound_status(true, true), FirewallStatus::Blocked);
        assert_eq!(
            classify_inbound_status(true, false),
            FirewallStatus::Allowed
        );
        assert_eq!(
            classify_inbound_status(false, false),
            FirewallStatus::Missing
        );
    }

    #[test]
    fn status_is_unknown_where_it_cannot_be_detected() {
        for os in [TargetOs::Linux, TargetOs::MacOs] {
            assert_eq!(
                detect_inbound_status(os, "/usr/bin/mousehole"),
                FirewallStatus::Unknown
            );
        }
    }
}
