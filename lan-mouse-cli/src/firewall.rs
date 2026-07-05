//! First-run connectivity setup helpers.
//!
//! A blocked host firewall is the single most common reason the data plane
//! never connects on Windows (it turns the transient dual-dial flap into
//! a *permanent* failure, since the inbound TCP is dropped outright), and on
//! macOS a `.local` peer is often unreachable until mDNS/host resolution is
//! confirmed. This module produces the platform-appropriate commands to open
//! the LanMouse port (TCP+UDP, program-scoped where the OS supports it) and the
//! checks a user can run, without depending on a running daemon.
//!
//! The command *generation* is pure and unit-tested for every target so the
//! Windows/macOS strings are verified on Linux CI; actually *running* them is
//! gated behind an explicit `--apply` and only attempted for the host OS.

use std::fmt;

/// LanMouse's default port (input plane UDP + data plane TCP share it).
/// Re-exported from the canonical definition so it can't drift from the value
/// the rest of the workspace actually binds to.
pub use lan_mouse_ipc::DEFAULT_PORT;

/// The operating systems we generate setup guidance for. Kept explicit (rather
/// than only `cfg!`) so the guidance for every platform can be unit-tested from
/// any host.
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

/// The OS this binary was built for. `None` if it's a platform we don't have
/// tailored guidance for.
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

/// A single suggested shell command with a one-line explanation of what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub description: String,
    /// argv form (program first) so a caller can both print it and, for the
    /// host OS, execute it without re-parsing/quoting.
    pub command: Vec<String>,
    /// whether the command typically needs elevation (admin/sudo).
    pub needs_admin: bool,
}

impl Suggestion {
    fn new(description: impl Into<String>, command: &[&str], needs_admin: bool) -> Self {
        Self {
            description: description.into(),
            command: command.iter().map(|s| s.to_string()).collect(),
            needs_admin,
        }
    }

    /// The command rendered as a copy-pasteable shell line (best-effort
    /// quoting of arguments that contain spaces).
    pub fn shell(&self) -> String {
        self.command
            .iter()
            .map(|a| {
                if a.contains(' ') && !a.starts_with('"') {
                    format!("\"{a}\"")
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The firewall/reachability guidance for `os`, opening `port` (TCP+UDP) and,
/// where the platform supports program-scoped rules, scoping to `exe`.
///
/// Windows gets a **program-scoped** inbound allow rule (preferred — it follows
/// the executable and covers both protocols) plus a port-scoped fallback and a
/// verification query (the "name-following check": confirm the rule still points
/// at the current program path). macOS gets Application-Firewall unblock
/// commands plus an mDNS/`.local` reachability probe. Linux gets firewalld and
/// ufw variants using the shipped `lan-mouse` service where possible.
pub fn suggestions(os: TargetOs, exe: &str, port: u16) -> Vec<Suggestion> {
    let tcp = port.to_string();
    let udp = port.to_string();
    match os {
        TargetOs::Windows => vec![
            // Windows creates a fresh rule per `add` even when the name already
            // exists, so a re-run (or an install that moved the exe, e.g. the
            // lan-mouse→mousehole rename) leaves a *stale* `name=Mousehole` allow
            // pointing at the old path while the new binary stays blocked. Worse,
            // dismissing a Windows firewall prompt auto-creates an inbound
            // **Block** rule for the program — and a block always shadows an
            // allow. So before adding, delete every inbound rule tied to our name
            // and to the current program path (allow *and* block); a "No rules
            // match" result is expected and harmless when nothing is stale.
            Suggestion::new(
                "Remove any stale/duplicate LanMouse rule by name (a moved exe \
                 leaves the old allow pointing at a dead path)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "delete",
                    "rule",
                    "name=Mousehole",
                ],
                true,
            ),
            Suggestion::new(
                "Remove any inbound Block rule shadowing this program (dismissed \
                 firewall prompts auto-create a Block that overrides every allow)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "delete",
                    "rule",
                    "name=all",
                    "dir=in",
                    &format!("program={exe}"),
                ],
                true,
            ),
            Suggestion::new(
                "Allow LanMouse through the firewall, scoped to this program \
                 (preferred — the rule follows the executable and covers TCP+UDP)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    "name=Mousehole",
                    "dir=in",
                    "action=allow",
                    &format!("program={exe}"),
                    "enable=yes",
                    "profile=private,domain",
                ],
                true,
            ),
            // netsh accepts only one protocol per rule, so the port-scoped
            // fallback needs two rules — one for the TCP data plane and one for
            // the UDP input plane (mouse/keyboard). Omitting the UDP rule would
            // leave input silently blocked.
            Suggestion::new(
                "Port-scoped fallback if the program rule can't be used: open \
                 the LanMouse port for TCP (clipboard / file transfer)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    "name=Mousehole Port TCP",
                    "dir=in",
                    "action=allow",
                    "protocol=TCP",
                    &format!("localport={tcp}"),
                    "enable=yes",
                    "profile=private,domain",
                ],
                true,
            ),
            Suggestion::new(
                "Port-scoped fallback: also open the LanMouse port for UDP \
                 (the input plane — mouse and keyboard)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    "name=Mousehole Port UDP",
                    "dir=in",
                    "action=allow",
                    "protocol=UDP",
                    &format!("localport={udp}"),
                    "enable=yes",
                    "profile=private,domain",
                ],
                true,
            ),
            Suggestion::new(
                "Name-following check: confirm the rule exists and still points \
                 at this program path (re-run the add rule above if the path has \
                 moved, e.g. after an update)",
                &[
                    "netsh",
                    "advfirewall",
                    "firewall",
                    "show",
                    "rule",
                    "name=Mousehole",
                    "verbose",
                ],
                false,
            ),
            // A precise, read-only probe for the failure the `delete` steps
            // above guard against: any *enabled inbound Block* rule scoped to
            // this program path. netsh's `show` can't filter by action, so use
            // PowerShell's typed firewall cmdlets (present on every supported
            // Windows). No admin needed to read rules; empty output means clear.
            Suggestion::new(
                "Detect inbound Block rules shadowing this program (should print \
                 nothing; if it lists a rule, that Block is why connections fail)",
                &[
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "Get-NetFirewallApplicationFilter -Program '{exe}' | \
                         Get-NetFirewallRule | Where-Object {{ $_.Direction -eq \
                         'Inbound' -and $_.Action -eq 'Block' -and $_.Enabled -eq \
                         'True' }} | Format-Table DisplayName,Action,Enabled"
                    ),
                ],
                false,
            ),
        ],
        TargetOs::MacOs => vec![
            Suggestion::new(
                "Register LanMouse with the application firewall (program-scoped)",
                &[
                    "sudo",
                    "/usr/libexec/ApplicationFirewall/socketfilterfw",
                    "--add",
                    exe,
                ],
                true,
            ),
            Suggestion::new(
                "Unblock incoming connections to LanMouse",
                &[
                    "sudo",
                    "/usr/libexec/ApplicationFirewall/socketfilterfw",
                    "--unblockapp",
                    exe,
                ],
                true,
            ),
            Suggestion::new(
                "Verify a peer's .local name resolves (mDNS). If this fails but \
                 the peer is up, use its IP address in the client config until \
                 mDNS is reachable",
                &["ping", "-c", "1", "<peer-hostname>.local"],
                false,
            ),
        ],
        TargetOs::Linux => vec![
            Suggestion::new(
                "firewalld: allow the LanMouse port (TCP+UDP) permanently, then reload",
                &[
                    "sudo",
                    "firewall-cmd",
                    "--permanent",
                    &format!("--add-port={tcp}/tcp"),
                    &format!("--add-port={udp}/udp"),
                ],
                true,
            ),
            Suggestion::new(
                "firewalld: apply the change",
                &["sudo", "firewall-cmd", "--reload"],
                true,
            ),
            Suggestion::new(
                "ufw alternative (Debian/Ubuntu): allow the LanMouse port",
                &["sudo", "ufw", "allow", &format!("{port}/tcp")],
                true,
            ),
            Suggestion::new(
                "ufw alternative: allow UDP too",
                &["sudo", "ufw", "allow", &format!("{port}/udp")],
                true,
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_uses_program_scope_and_both_protocols() {
        let s = suggestions(
            TargetOs::Windows,
            r"C:\Program Files\Mousehole\mousehole.exe",
            4242,
        );
        // a program-scoped allow rule is present and references the exe path
        let program = s
            .iter()
            .find(|x| {
                x.command.contains(&"add".to_string())
                    && x.command.iter().any(|a| a.starts_with("program="))
            })
            .expect("program-scoped add rule");
        assert!(program.command.iter().any(|a| a.contains("mousehole.exe")));
        assert!(program.command.contains(&"action=allow".to_string()));
        // a name-following verification (show rule) is included
        assert!(s.iter().any(|x| x.command.contains(&"show".to_string())));
        // the port-scoped fallback opens BOTH protocols — netsh takes one
        // protocol per rule, so a TCP rule and a UDP rule must both be present
        // (a UDP-less fallback would silently block mouse/keyboard input).
        assert!(
            s.iter()
                .any(|x| x.command.contains(&"protocol=TCP".to_string()))
        );
        assert!(
            s.iter()
                .any(|x| x.command.contains(&"protocol=UDP".to_string()))
        );
    }

    #[test]
    fn windows_deletes_stale_and_block_rules_before_adding() {
        let s = suggestions(TargetOs::Windows, r"C:\apps\mousehole.exe", 4242);
        let idx =
            |pred: &dyn Fn(&Suggestion) -> bool| s.iter().position(pred).unwrap_or(usize::MAX);
        // delete-by-name (kills stale-path duplicate allows) exists...
        let del_name = idx(&|x| {
            x.command.contains(&"delete".to_string())
                && x.command.contains(&"name=Mousehole".to_string())
        });
        // ...as does a delete of every inbound rule for the current program
        // path (clears a dismissed-prompt Block that shadows the allow)...
        let del_prog = idx(&|x| {
            x.command.contains(&"delete".to_string())
                && x.command.contains(&"name=all".to_string())
                && x.command.iter().any(|a| a.starts_with("program="))
                && x.command.contains(&"dir=in".to_string())
        });
        // ...and the program-scoped allow that re-establishes access.
        let add_allow = idx(&|x| {
            x.command.contains(&"add".to_string())
                && x.command.contains(&"action=allow".to_string())
                && x.command.iter().any(|a| a.starts_with("program="))
        });
        assert!(del_name != usize::MAX, "delete-by-name rule missing");
        assert!(del_prog != usize::MAX, "delete-by-program rule missing");
        assert!(add_allow != usize::MAX, "program allow rule missing");
        // both deletes must precede the add, or the add gets clobbered / the
        // block keeps shadowing it.
        assert!(del_name < add_allow, "delete-by-name must precede the add");
        assert!(del_prog < add_allow, "block delete must precede the add");
    }

    #[test]
    fn windows_probes_for_shadowing_block_rules() {
        let s = suggestions(TargetOs::Windows, r"C:\apps\mousehole.exe", 4242);
        // a read-only (non-admin) probe for enabled inbound Block rules on the
        // program is present.
        let probe = s
            .iter()
            .find(|x| x.command.first().map(String::as_str) == Some("powershell"))
            .expect("block-detection probe");
        assert!(!probe.needs_admin, "reading rules must not require admin");
        let joined = probe.command.join(" ");
        assert!(joined.contains("Get-NetFirewallApplicationFilter"));
        assert!(joined.contains("'Block'"));
        assert!(joined.contains("mousehole.exe"));
    }

    #[test]
    fn linux_opens_both_tcp_and_udp() {
        let s = suggestions(TargetOs::Linux, "/usr/bin/mousehole", 4242);
        let joined: String = s.iter().map(|x| x.shell()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("4242/tcp"));
        assert!(joined.contains("4242/udp"));
    }

    #[test]
    fn macos_registers_program_and_probes_mdns() {
        let s = suggestions(TargetOs::MacOs, "/Applications/Mousehole.app", 4242);
        assert!(s.iter().any(|x| x.command.iter().any(|a| a == "--add")));
        assert!(s.iter().any(|x| x.shell().contains(".local")));
    }

    #[test]
    fn non_default_port_is_reflected() {
        let s = suggestions(TargetOs::Linux, "/usr/bin/mousehole", 5555);
        let joined: String = s.iter().map(|x| x.shell()).collect::<Vec<_>>().join(" ");
        assert!(joined.contains("5555/tcp"));
        assert!(!joined.contains("4242"));
    }

    #[test]
    fn shell_quotes_arguments_with_spaces() {
        let s = Suggestion::new("x", &["netsh", "name=Mousehole Port"], false);
        assert_eq!(s.shell(), "netsh \"name=Mousehole Port\"");
    }
}
