//! First-run connectivity setup helpers.
//!
//! A blocked host firewall is the single most common reason the data plane
//! never connects on Windows (it turns the transient dual-dial flap into
//! a *permanent* failure, since the inbound TCP is dropped outright), and on
//! macOS a `.local` peer is often unreachable until mDNS/host resolution is
//! confirmed. This module produces the platform-appropriate commands to open
//! the Mousehole port (TCP+UDP, program-scoped where the OS supports it) and the
//! checks a user can run, without depending on a running daemon.
//!
//! The command *generation* is pure and unit-tested for every target so the
//! Windows/macOS strings are verified on Linux CI; actually *running* them is
//! gated behind an explicit `--apply` and only attempted for the host OS.

use std::fmt;

/// Mousehole's default port (input plane UDP + data plane TCP share it).
/// Re-exported from the canonical definition so it can't drift from the value
/// the rest of the workspace actually binds to.
pub use crate::DEFAULT_PORT;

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

    /// Like [`Suggestion::new`] but from an already-owned argv, so a command
    /// whose argv is built by a shared helper (see [`windows_show_allow_argv`] /
    /// [`windows_block_probe_argv`]) can be reused verbatim by both
    /// [`suggestions`] and [`inbound_probes`] without drifting.
    fn from_argv(description: impl Into<String>, command: Vec<String>, needs_admin: bool) -> Self {
        Self {
            description: description.into(),
            command,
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
/// ufw variants using the shipped `mousehole` service where possible.
pub fn suggestions(os: TargetOs, exe: &str, port: u16) -> Vec<Suggestion> {
    let tcp = port.to_string();
    let udp = port.to_string();
    match os {
        TargetOs::Windows => vec![
            // Windows creates a fresh rule per `add` even when the name already
            // exists, so a re-run (or an install that moved the exe, e.g. the
            // mousehole→mousehole rename) leaves a *stale* `name=Mousehole` allow
            // pointing at the old path while the new binary stays blocked. Worse,
            // dismissing a Windows firewall prompt auto-creates an inbound
            // **Block** rule for the program — and a block always shadows an
            // allow. So before adding, delete every inbound rule tied to our name
            // and to the current program path (allow *and* block); a "No rules
            // match" result is expected and harmless when nothing is stale.
            Suggestion::new(
                "Remove any stale/duplicate Mousehole rule by name (a moved exe \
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
                "Allow Mousehole through the firewall, scoped to this program \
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
                 the Mousehole port for TCP (clipboard / file transfer)",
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
                "Port-scoped fallback: also open the Mousehole port for UDP \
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
            Suggestion::from_argv(
                "Name-following check: confirm the rule exists and still points \
                 at this program path (re-run the add rule above if the path has \
                 moved, e.g. after an update)",
                windows_show_allow_argv(),
                false,
            ),
            // A precise, read-only probe for the failure the `delete` steps
            // above guard against: any *enabled inbound Block* rule scoped to
            // this program path. netsh's `show` can't filter by action, so use
            // PowerShell's typed firewall cmdlets (present on every supported
            // Windows). No admin needed to read rules; empty output means clear.
            Suggestion::from_argv(
                "Detect inbound Block rules shadowing this program (should print \
                 nothing; if it lists a rule, that Block is why connections fail)",
                windows_block_probe_argv(exe),
                false,
            ),
        ],
        TargetOs::MacOs => vec![
            Suggestion::new(
                "Register Mousehole with the application firewall (program-scoped)",
                &[
                    "sudo",
                    "/usr/libexec/ApplicationFirewall/socketfilterfw",
                    "--add",
                    exe,
                ],
                true,
            ),
            Suggestion::new(
                "Unblock incoming connections to Mousehole",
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
                "firewalld: allow the Mousehole port (TCP+UDP) permanently, then reload",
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
                "ufw alternative (Debian/Ubuntu): allow the Mousehole port",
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

/// The result of the read-only, non-elevated startup detection of whether this
/// machine's inbound firewall lets Mousehole through. Used by the GUI to decide
/// whether to surface the one-click "allow through the firewall" affordance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirewallStatus {
    /// A program-scoped inbound allow rule is present and enabled, and no
    /// enabled inbound Block rule shadows it — connections should get through.
    Allowed,
    /// No inbound allow rule for Mousehole exists — the default-deny on Windows
    /// means other machines can't reach this one until one is added.
    Missing,
    /// An enabled inbound Block rule (typically from a dismissed firewall
    /// prompt) is present; a Block always shadows an Allow, so this is a hard
    /// failure until the block is removed.
    Blocked,
    /// A probe couldn't be run or its output couldn't be parsed (or the host OS
    /// has no runtime detection yet). The caller should stay quiet rather than
    /// nag with a possibly-wrong warning.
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

/// The two read-only argv probes ([`inbound_probes`]) whose combined output the
/// detection classifies. The GUI spawns these asynchronously (so the UI thread
/// never blocks) and feeds the captured stdout to [`parse_windows_allow_rule`]
/// / [`parse_windows_block_rule`] and then [`classify_inbound_status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundProbes {
    /// `netsh … show rule name=Mousehole verbose` — is the allow rule present?
    pub allow_rule: Vec<String>,
    /// PowerShell probe — is an enabled inbound Block rule shadowing this exe?
    pub block_rule: Vec<String>,
}

/// argv of the read-only "name-following check": does an inbound allow rule
/// named `Mousehole` exist (and where does it point)? Shared by [`suggestions`]
/// and [`inbound_probes`] so the shown command and the detected command can't
/// drift. No admin needed to read rules.
fn windows_show_allow_argv() -> Vec<String> {
    [
        "netsh",
        "advfirewall",
        "firewall",
        "show",
        "rule",
        "name=Mousehole",
        "verbose",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// argv of the read-only Block-rule probe: any *enabled inbound Block* rule
/// scoped to this program path. netsh's `show` can't filter by action, so this
/// uses PowerShell's typed firewall cmdlets (present on every supported
/// Windows). Empty output means no shadowing block. Shared with [`suggestions`].
fn windows_block_probe_argv(exe: &str) -> Vec<String> {
    vec![
        "powershell".to_string(),
        "-NoProfile".to_string(),
        "-Command".to_string(),
        format!(
            "Get-NetFirewallApplicationFilter -Program '{exe}' | Get-NetFirewallRule | \
             Where-Object {{ $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' -and \
             $_.Enabled -eq 'True' }} | Format-Table DisplayName,Action,Enabled"
        ),
    ]
}

/// The read-only, non-elevated probes to detect inbound firewall status for
/// `os`, scoped to `exe`. `Some` only where runtime detection is implemented
/// (Windows today); `None` on Linux/macOS, where the caller should treat the
/// status as [`FirewallStatus::Unknown`] (detection there is a follow-up).
pub fn inbound_probes(os: TargetOs, exe: &str) -> Option<InboundProbes> {
    match os {
        TargetOs::Windows => Some(InboundProbes {
            allow_rule: windows_show_allow_argv(),
            block_rule: windows_block_probe_argv(exe),
        }),
        TargetOs::MacOs | TargetOs::Linux => None,
    }
}

/// Parse the output of the [`windows_show_allow_argv`] probe: `true` iff it
/// lists at least one **enabled inbound allow** rule. netsh prints one block per
/// matching rule (each starting with a `Rule Name:` header); an absent rule
/// yields `No rules match the specified criteria.` (no headers). Assumes the
/// English field labels netsh emits under the invariant/`en-US` locale — a
/// localized Windows would parse as absent; broadening this is a follow-up.
pub fn parse_windows_allow_rule(output: &str) -> bool {
    // Text before the first `Rule Name:` header is preamble/none — skip it.
    output.split("Rule Name:").skip(1).any(|block| {
        field_eq(block, "Enabled:", "Yes")
            && field_eq(block, "Direction:", "In")
            && field_eq(block, "Action:", "Allow")
    })
}

/// Parse the output of the [`windows_block_probe_argv`] probe: `true` iff it
/// reported at least one enabled inbound Block rule. The `Where-Object` filter
/// prints nothing when clear, so any row mentioning `Block` signals a shadowing
/// block.
pub fn parse_windows_block_rule(output: &str) -> bool {
    let trimmed = output.trim();
    !trimmed.is_empty() && trimmed.contains("Block")
}

/// Case-insensitively compare the value of a `Field:` line within a netsh rule
/// block to `expected` (netsh pads values with spaces, so both sides trim).
fn field_eq(block: &str, field: &str, expected: &str) -> bool {
    block.lines().any(|line| {
        line.trim()
            .strip_prefix(field)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
    })
}

/// Combine the two parsed probe results into a [`FirewallStatus`]. A Block
/// always shadows an Allow, so it wins; otherwise an enabled allow rule means
/// Allowed and its absence means Missing. [`FirewallStatus::Unknown`] is
/// reserved for probe/parse failures and is decided by the caller.
pub fn classify_inbound_status(allow_present: bool, block_present: bool) -> FirewallStatus {
    if block_present {
        FirewallStatus::Blocked
    } else if allow_present {
        FirewallStatus::Allowed
    } else {
        FirewallStatus::Missing
    }
}

/// Synchronously detect inbound firewall status for the host OS by running the
/// [`inbound_probes`] and classifying their output. Read-only and non-elevated.
/// Returns [`FirewallStatus::Unknown`] on any platform without detection
/// (Linux/macOS) or if a probe can't be spawned. GUI callers should instead
/// spawn [`inbound_probes`] asynchronously and feed the output to the parse +
/// [`classify_inbound_status`] helpers, to avoid blocking the UI thread; this
/// blocking convenience is for non-UI callers (e.g. the CLI doctor).
pub fn detect_inbound_status(os: TargetOs, exe: &str, _port: u16) -> FirewallStatus {
    let Some(probes) = inbound_probes(os, exe) else {
        return FirewallStatus::Unknown;
    };
    let (Some(allow_out), Some(block_out)) =
        (run_probe(&probes.allow_rule), run_probe(&probes.block_rule))
    else {
        return FirewallStatus::Unknown;
    };
    classify_inbound_status(
        parse_windows_allow_rule(&allow_out),
        parse_windows_block_rule(&block_out),
    )
}

/// Run a read-only probe argv and return its captured stdout, ignoring the exit
/// status (netsh's `show` exits non-zero on "No rules match", which is a valid
/// *absent* answer, not a probe failure). `None` only if the process can't be
/// spawned at all.
fn run_probe(argv: &[String]) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The subset of [`suggestions`] that actually *change* firewall state — the
/// `needs_admin` mutating commands (the delete/add/allow rules). The read-only
/// checks and probes (the `show`/`ping`/PowerShell detection lines) are dropped
/// so an "Apply" trigger runs only the commands worth elevating for. Preserves
/// order, so the Windows deletes still precede the add.
pub fn apply_commands(os: TargetOs, exe: &str, port: u16) -> Vec<Suggestion> {
    suggestions(os, exe, port)
        .into_iter()
        .filter(|s| s.needs_admin)
        .collect()
}

/// Drop a leading `sudo` from an argv. The copy-paste / CLI path wraps the
/// macOS and Linux commands in `sudo` (which prompts on a tty); a GUI supplies
/// elevation once via the wrapper below, so a nested `sudo` — which needs a
/// controlling terminal and would double-prompt — is removed here.
fn strip_sudo(command: &[String]) -> &[String] {
    match command.split_first() {
        Some((first, rest)) if first == "sudo" => rest,
        _ => command,
    }
}

/// POSIX-`sh` single-quote an argument so it survives being embedded in a shell
/// script string (for `pkexec sh -c …` / `osascript "do shell script …"`).
fn sh_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r#"'\''"#))
}

/// Escape a string for embedding inside an AppleScript double-quoted literal
/// (`do shell script "…"`). Backslashes and double quotes are the only
/// metacharacters inside such a literal.
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Escape a string for embedding inside a PowerShell single-quoted literal
/// (single quotes are doubled).
fn powershell_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

/// Quote an argument for a `cmd.exe /c` batch. cmd treats `& | < > ^ %` as
/// metacharacters *regardless of surrounding spaces*, so an unquoted exe path
/// like `C:\a&b\mousehole.exe` would be split at the `&` and the tail run as a
/// separate command — under elevation. Wrap in double quotes whenever the
/// argument contains a space or any such metacharacter (embedded double quotes,
/// which our arguments never contain, are doubled defensively).
fn cmd_quote(arg: &str) -> String {
    if arg.chars().any(|c| " &|<>^%\"".contains(c)) {
        format!("\"{}\"", arg.replace('"', "\"\""))
    } else {
        arg.to_string()
    }
}

/// Build a single command (argv, program first) that applies every mutating
/// firewall command in `commands` under **one** OS elevation prompt, suitable
/// for a GUI "Apply" button that has no controlling terminal:
///
/// * **Linux** — `pkexec sh -c …` (one polkit prompt). The script picks the
///   first available backend (`firewall-cmd`, then `ufw`) and runs only that
///   backend's commands with `&&`, so the exit status reflects success
///   rather than a missing alternative failing.
/// * **Windows** — a UAC prompt via `powershell … Start-Process -Verb RunAs`,
///   running the `netsh` rules in one elevated `cmd` batch and propagating its
///   exit code. The benign "No rules match" from the pre-delete steps is
///   tolerated (`&`) so it can't abort the add.
/// * **macOS** — an administrator `osascript "do shell script … with
///   administrator privileges"` prompt.
///
/// Returns `None` when there is nothing to apply. `profile=private,domain`
/// scoping from [`suggestions`] is preserved verbatim (never Public).
///
/// Generation is pure and unit-tested for every target; callers should only
/// *execute* the result for [`host_os`].
pub fn elevated_apply_command(os: TargetOs, commands: &[Suggestion]) -> Option<Vec<String>> {
    if commands.is_empty() {
        return None;
    }
    match os {
        TargetOs::Linux => Some(linux_pkexec(commands)),
        TargetOs::Windows => Some(windows_uac(commands)),
        TargetOs::MacOs => Some(macos_osascript(commands)),
    }
}

fn linux_pkexec(commands: &[Suggestion]) -> Vec<String> {
    // Group consecutive commands by their program (post-`sudo`). The Linux
    // suggestions come in backend groups — the firewalld pair, then the ufw
    // pair — which are *alternatives*, not a set to run together (a box rarely
    // has both, and running the absent one would fail). Emit an if/elif chain
    // guarded by `command -v` so exactly the first present backend runs.
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for s in commands {
        let argv = strip_sudo(&s.command);
        let Some((program, _)) = argv.split_first() else {
            continue;
        };
        let line = argv
            .iter()
            .map(|a| sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        match groups.last_mut() {
            Some((prog, lines)) if prog == program => lines.push(line),
            _ => groups.push((program.clone(), vec![line])),
        }
    }

    let mut script = String::new();
    for (i, (program, lines)) in groups.iter().enumerate() {
        let keyword = if i == 0 { "if" } else { "elif" };
        script.push_str(&format!(
            "{keyword} command -v {} >/dev/null 2>&1; then {}; ",
            sh_quote(program),
            lines.join(" && ")
        ));
    }
    script.push_str("else echo 'No supported firewall (firewall-cmd/ufw) found' >&2; exit 1; fi");

    vec![
        "pkexec".to_string(),
        "sh".to_string(),
        "-c".to_string(),
        script,
    ]
}

fn windows_uac(commands: &[Suggestion]) -> Vec<String> {
    // netsh's pre-delete steps exit non-zero on "No rules match" — expected and
    // harmless — so chain with `&`, which continues regardless, rather than `&&`
    // (which would abort before the add). The batch's exit code is the last
    // command's (the port add), a reasonable success signal.
    let batch = commands
        .iter()
        .map(|s| {
            s.command
                .iter()
                .map(|a| cmd_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" & ");
    // Launch the batch elevated (UAC), wait for it, and surface its exit code so
    // the caller can tell success from a failing command. A cancelled UAC prompt
    // leaves `$p` unassigned (`$null`); without the guard `exit $p.ExitCode`
    // would run `exit $null` → exit 0 and the UI would falsely report success,
    // so treat a missing process as failure (`exit 1`).
    let inner = powershell_single_quote(&format!("/c {batch}"));
    let ps = format!(
        "$p = Start-Process -FilePath cmd.exe -Verb RunAs -Wait -PassThru \
         -ArgumentList '{inner}'; if (-not $p) {{ exit 1 }}; exit $p.ExitCode"
    );
    vec![
        "powershell".to_string(),
        "-NoProfile".to_string(),
        "-Command".to_string(),
        ps,
    ]
}

fn macos_osascript(commands: &[Suggestion]) -> Vec<String> {
    // Chain with `;` (not `&&`) so every setup step runs regardless of the
    // previous one's exit code — `socketfilterfw --add` returns non-zero when
    // the app is already registered, and `&&` would then skip the crucial
    // `--unblockapp`, leaving it registered-but-blocked. This mirrors how the
    // CLI's `doctor --apply` runs each command independently.
    //
    // Two quoting layers stack correctly here: `sh_quote` produces POSIX
    // `'\''` sequences, then `applescript_escape` doubles their backslash.
    // AppleScript collapses `\\` back to a single `\` when it hands the string
    // to `/bin/sh`, so the shell still receives valid `'\''` quoting.
    let script = commands
        .iter()
        .map(|s| {
            strip_sudo(&s.command)
                .iter()
                .map(|a| sh_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("; ");
    vec![
        "osascript".to_string(),
        "-e".to_string(),
        format!(
            "do shell script \"{}\" with administrator privileges",
            applescript_escape(&script)
        ),
    ]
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

    #[test]
    fn apply_commands_keep_only_mutating_steps() {
        for os in [TargetOs::Windows, TargetOs::MacOs, TargetOs::Linux] {
            let all = suggestions(os, "/usr/bin/mousehole", 4242);
            let apply = apply_commands(os, "/usr/bin/mousehole", 4242);
            // every returned command mutates state (needs admin)...
            assert!(apply.iter().all(|s| s.needs_admin));
            // ...and the read-only checks/probes are dropped.
            assert_eq!(apply.len(), all.iter().filter(|s| s.needs_admin).count());
        }
        // Windows/macOS carry read-only probes that must be dropped; Linux has
        // none, so it's excluded from the strict-subset check.
        for os in [TargetOs::Windows, TargetOs::MacOs] {
            let all = suggestions(os, "/usr/bin/mousehole", 4242);
            let apply = apply_commands(os, "/usr/bin/mousehole", 4242);
            assert!(apply.len() < all.len(), "{os}: probes should be dropped");
        }
    }

    #[test]
    fn empty_apply_set_yields_no_command() {
        assert_eq!(elevated_apply_command(TargetOs::Linux, &[]), None);
    }

    #[test]
    fn linux_elevation_uses_pkexec_and_backend_fallback() {
        let cmds = apply_commands(TargetOs::Linux, "/usr/bin/mousehole", 4242);
        let argv = elevated_apply_command(TargetOs::Linux, &cmds).expect("linux command");
        assert_eq!(argv[0], "pkexec");
        assert_eq!(argv[1], "sh");
        assert_eq!(argv[2], "-c");
        let script = &argv[3];
        // one polkit prompt runs a backend-detecting if/elif, not both backends.
        assert!(script.contains("if command -v 'firewall-cmd'"));
        assert!(script.contains("elif command -v 'ufw'"));
        // firewalld's two steps are chained so a failure is visible in the exit
        // code (not swallowed), and the port is carried through.
        assert!(script.contains("'--reload'"));
        assert!(script.contains("'--add-port=4242/tcp'"));
        assert!(script.contains("'4242/udp'"));
        // no nested sudo (the wrapper elevates once).
        assert!(!script.contains("sudo"));
        // a clear error when neither backend exists, rather than a silent no-op.
        assert!(script.contains("exit 1"));
    }

    #[test]
    fn windows_elevation_uses_uac_and_preserves_scope() {
        let cmds = apply_commands(TargetOs::Windows, r"C:\apps\mousehole.exe", 4242);
        let argv = elevated_apply_command(TargetOs::Windows, &cmds).expect("windows command");
        assert_eq!(argv[0], "powershell");
        let ps = argv.last().unwrap();
        // UAC elevation, waiting and surfacing the child's exit code.
        assert!(ps.contains("Start-Process"));
        assert!(ps.contains("-Verb RunAs"));
        assert!(ps.contains("$p.ExitCode"));
        // a cancelled prompt (unassigned $p) must fail, not silently exit 0.
        assert!(ps.contains("if (-not $p) { exit 1 }"));
        // the netsh rules are batched, the add present and the private/domain
        // scoping is preserved verbatim (never Public).
        assert!(ps.contains("netsh advfirewall firewall add rule"));
        assert!(ps.contains("profile=private,domain"));
        assert!(!ps.to_lowercase().contains("profile=public"));
        // deletes run before the add and don't abort it (`&`, not `&&`).
        let del = ps.find("delete rule").expect("delete present");
        let add = ps.find("add rule").expect("add present");
        assert!(del < add, "delete must precede add");
    }

    #[test]
    fn macos_elevation_uses_osascript_admin_prompt() {
        let cmds = apply_commands(TargetOs::MacOs, "/Applications/Mousehole.app", 4242);
        let argv = elevated_apply_command(TargetOs::MacOs, &cmds).expect("macos command");
        assert_eq!(argv[0], "osascript");
        let script = &argv[2];
        assert!(script.contains("with administrator privileges"));
        assert!(script.contains("socketfilterfw"));
        // elevation supplied once by osascript — no nested sudo.
        assert!(!script.contains("sudo"));
    }

    #[test]
    fn sh_quote_neutralizes_embedded_single_quote() {
        assert_eq!(sh_quote("a'b"), r#"'a'\''b'"#);
    }

    #[test]
    fn windows_quotes_exe_path_with_cmd_metacharacters() {
        // an exe path containing `&` must be quoted so cmd can't split the
        // netsh command at it and run the tail under elevation.
        let cmds = apply_commands(TargetOs::Windows, r"C:\a&b\mousehole.exe", 4242);
        let ps = elevated_apply_command(TargetOs::Windows, &cmds)
            .unwrap()
            .pop()
            .unwrap();
        assert!(ps.contains(r#""program=C:\a&b\mousehole.exe""#));
    }

    #[test]
    fn cmd_quote_only_wraps_when_needed() {
        assert_eq!(cmd_quote("action=allow"), "action=allow");
        assert_eq!(
            cmd_quote("name=Mousehole Port TCP"),
            "\"name=Mousehole Port TCP\""
        );
        assert_eq!(
            cmd_quote(r"program=C:\a&b\x.exe"),
            "\"program=C:\\a&b\\x.exe\""
        );
    }

    // ---- inbound status detection ----

    /// Representative `netsh advfirewall firewall show rule name=Mousehole
    /// verbose` output when the program-scoped allow rule is present + enabled.
    const NETSH_ALLOW_PRESENT: &str = "\
Rule Name:                            Mousehole
----------------------------------------------------------------------
Enabled:                              Yes
Direction:                            In
Profiles:                             Domain,Private
Grouping:
LocalIP:                              Any
RemoteIP:                             Any
Protocol:                             Any
Program:                              C:\\Program Files\\Mousehole\\mousehole.exe
Action:                               Allow
";

    /// netsh output when no matching rule exists.
    const NETSH_NO_RULE: &str = "\nNo rules match the specified criteria.\n";

    #[test]
    fn detection_probes_only_exist_for_windows() {
        assert!(inbound_probes(TargetOs::Windows, r"C:\apps\mousehole.exe").is_some());
        assert!(inbound_probes(TargetOs::Linux, "/usr/bin/mousehole").is_none());
        assert!(inbound_probes(TargetOs::MacOs, "/Applications/Mousehole.app").is_none());
    }

    #[test]
    fn detection_probes_match_the_shown_readonly_commands() {
        // the probes the GUI spawns must be byte-identical to the read-only
        // suggestions shown in the dialog (shared argv helpers, no drift).
        let exe = r"C:\apps\mousehole.exe";
        let probes = inbound_probes(TargetOs::Windows, exe).unwrap();
        let shown = suggestions(TargetOs::Windows, exe, 4242);
        assert!(shown.iter().any(|s| s.command == probes.allow_rule));
        assert!(shown.iter().any(|s| s.command == probes.block_rule));
        // and neither probe requires elevation.
        for probe in [&probes.allow_rule, &probes.block_rule] {
            assert!(
                shown
                    .iter()
                    .find(|s| &s.command == probe)
                    .is_some_and(|s| !s.needs_admin)
            );
        }
    }

    #[test]
    fn parses_present_enabled_allow_rule() {
        assert!(parse_windows_allow_rule(NETSH_ALLOW_PRESENT));
    }

    #[test]
    fn parses_absent_allow_rule() {
        assert!(!parse_windows_allow_rule(NETSH_NO_RULE));
        assert!(!parse_windows_allow_rule(""));
    }

    #[test]
    fn disabled_allow_rule_does_not_count_as_present() {
        let disabled = NETSH_ALLOW_PRESENT.replace(
            "Enabled:                              Yes",
            "Enabled:                              No",
        );
        assert!(!parse_windows_allow_rule(&disabled));
    }

    #[test]
    fn outbound_allow_rule_does_not_count_as_inbound() {
        let outbound = NETSH_ALLOW_PRESENT.replace(
            "Direction:                            In",
            "Direction:                            Out",
        );
        assert!(!parse_windows_allow_rule(&outbound));
    }

    #[test]
    fn parses_block_probe_output() {
        // The Where-Object filter only prints rows when a Block matched.
        let with_block = "\nDisplayName        Action Enabled\n-----------        ------ -------\nMousehole (dropped) Block   True\n";
        assert!(parse_windows_block_rule(with_block));
        // no match => empty (or whitespace-only) output => clear.
        assert!(!parse_windows_block_rule(""));
        assert!(!parse_windows_block_rule("   \n  \n"));
    }

    #[test]
    fn classifies_status_from_probe_results() {
        // block always wins (a Block shadows an Allow), even with an allow rule.
        assert_eq!(classify_inbound_status(true, true), FirewallStatus::Blocked);
        assert_eq!(
            classify_inbound_status(false, true),
            FirewallStatus::Blocked
        );
        // no block + allow present => allowed.
        assert_eq!(
            classify_inbound_status(true, false),
            FirewallStatus::Allowed
        );
        // no block + no allow => missing.
        assert_eq!(
            classify_inbound_status(false, false),
            FirewallStatus::Missing
        );
    }

    #[test]
    fn end_to_end_parse_then_classify() {
        // allow present, no block => Allowed
        assert_eq!(
            classify_inbound_status(
                parse_windows_allow_rule(NETSH_ALLOW_PRESENT),
                parse_windows_block_rule("")
            ),
            FirewallStatus::Allowed
        );
        // no allow rule => Missing
        assert_eq!(
            classify_inbound_status(
                parse_windows_allow_rule(NETSH_NO_RULE),
                parse_windows_block_rule("")
            ),
            FirewallStatus::Missing
        );
    }

    #[test]
    fn detect_is_unknown_on_platforms_without_detection() {
        assert_eq!(
            detect_inbound_status(TargetOs::Linux, "/usr/bin/mousehole", 4242),
            FirewallStatus::Unknown
        );
        assert_eq!(
            detect_inbound_status(TargetOs::MacOs, "/Applications/Mousehole.app", 4242),
            FirewallStatus::Unknown
        );
    }

    #[test]
    fn macos_chains_steps_tolerantly() {
        // `;` (not `&&`) so an already-registered `--add` can't skip the
        // crucial `--unblockapp`.
        let cmds = apply_commands(TargetOs::MacOs, "/Applications/Mousehole.app", 4242);
        let script = &elevated_apply_command(TargetOs::MacOs, &cmds).unwrap()[2];
        assert!(script.contains("--add"));
        assert!(script.contains("--unblockapp"));
        assert!(script.contains("; "));
        assert!(!script.contains("&&"));
    }
}
