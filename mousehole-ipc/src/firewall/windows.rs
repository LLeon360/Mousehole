//! The Windows Defender firewall.

use super::{Suggestion, TargetOs, quote};

pub(super) fn suggestions(exe: &str, port: u16) -> Vec<Suggestion> {
    let program = format!("program={exe}");
    let localport = format!("localport={port}");
    let change = |description, args: &[&str]| {
        let command = [&["netsh", "advfirewall", "firewall"], args].concat();
        Suggestion::change(TargetOs::Windows, description, &command)
    };
    // All rules have the same name, so that the first command removes them together. Windows
    // allows several rules with one name and would otherwise collect a copy on every run.
    let allow = |description, scope: &[&str]| {
        let rule = [
            "add",
            "rule",
            "name=Mousehole",
            "dir=in",
            "action=allow",
            "enable=yes",
            "profile=private,domain",
        ];
        change(description, &[&rule, scope].concat())
    };
    vec![
        change(
            "Remove the rules from an earlier run. \"No rules match\" is fine",
            &["delete", "rule", "name=Mousehole"],
        ),
        // Windows creates a rule that blocks the program when its firewall prompt is dismissed,
        // and a blocking rule wins over every rule that allows.
        change(
            "Remove any rule that blocks Mousehole. Windows creates one if its firewall prompt \
             is dismissed. \"No rules match\" is fine",
            &["delete", "rule", "name=all", "dir=in", &program],
        ),
        allow(
            "Allow connections to Mousehole on networks that are set to private in the Windows \
             settings. It stays blocked on public networks",
            &[&program],
        ),
        allow(
            "Also allow the port, so it still works if Mousehole is moved to another folder \
             (clipboard and files)",
            &["protocol=TCP", &localport],
        ),
        allow(
            "Also allow the port (keyboard and mouse)",
            &["protocol=UDP", &localport],
        ),
        Suggestion::check(
            TargetOs::Windows,
            "Check that Mousehole is allowed. This should list at least one rule",
            rules_query(exe, "Allow"),
        ),
        Suggestion::check(
            TargetOs::Windows,
            "Check that Mousehole is not blocked. This should list nothing",
            rules_query(exe, "Block"),
        ),
        Suggestion::check(
            TargetOs::Windows,
            "Check the network. If this says Public for your home network, open the Windows \
             settings, choose the network under \"Network & internet\" and set it to private",
            powershell("Get-NetConnectionProfile | Format-Table Name,NetworkCategory"),
        ),
    ]
}

/// A command that lists the enabled rules for incoming connections to `exe` with the given
/// action. It needs no administrator rights.
///
/// It uses PowerShell because the output of `netsh` is translated if Windows is not in English.
/// It avoids `$_`, which PowerShell would expand when the user pastes the command there.
pub(super) fn rules_query(exe: &str, action: &str) -> Vec<String> {
    powershell(&format!(
        "Get-NetFirewallApplicationFilter -Program {} -ErrorAction SilentlyContinue | \
         Get-NetFirewallRule | Where-Object Direction -eq Inbound | \
         Where-Object Enabled -eq True | Where-Object Action -eq {action} | \
         Format-Table DisplayName,Action,Enabled,Profile",
        quote::powershell(exe)
    ))
}

/// Whether the output of [`InboundProbes::allow_rule`](super::InboundProbes) lists a rule.
pub fn parse_windows_allow_rule(output: &str) -> bool {
    output.contains("Allow")
}

/// Whether the output of [`InboundProbes::block_rule`](super::InboundProbes) lists a rule.
pub fn parse_windows_block_rule(output: &str) -> bool {
    output.contains("Block")
}

/// A command that runs `commands` in one `cmd.exe` behind a UAC prompt.
pub(super) fn elevated(commands: &[Suggestion]) -> Vec<String> {
    // Deleting fails if there is no such rule. `&`, unlike `&&`, still runs the next command.
    let batch = commands
        .iter()
        .map(|s| quote::windows_command_line(&s.command))
        .collect::<Vec<_>>()
        .join(" & ");
    // If the user cancels the prompt there is no process, and `exit` with its missing exit code
    // would report success.
    powershell(&format!(
        "$p = Start-Process -FilePath cmd.exe -Verb RunAs -Wait -PassThru -ArgumentList {}; \
         if (-not $p) {{ exit 1 }}; exit $p.ExitCode",
        quote::powershell(&format!("/c {batch}"))
    ))
}

fn powershell(script: &str) -> Vec<String> {
    ["powershell", "-NoProfile", "-Command", script]
        .map(String::from)
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::apply_commands;

    const EXE: &str = r"C:\Program Files\Mousehole\mousehole.exe";

    #[test]
    fn removes_old_rules_before_adding_new_ones() {
        let lines: Vec<_> = apply_commands(TargetOs::Windows, EXE, 5555)
            .iter()
            .map(Suggestion::shell)
            .collect();
        let add = "netsh advfirewall firewall add rule name=Mousehole dir=in action=allow \
                   enable=yes \"profile=private,domain\"";
        assert_eq!(
            lines,
            [
                "netsh advfirewall firewall delete rule name=Mousehole".to_string(),
                format!("netsh advfirewall firewall delete rule name=all dir=in \"program={EXE}\""),
                format!("{add} \"program={EXE}\""),
                format!("{add} protocol=TCP localport=5555"),
                format!("{add} protocol=UDP localport=5555"),
            ]
        );
    }

    #[test]
    fn queries_can_be_pasted_into_cmd_and_powershell() {
        for s in suggestions(r"C:\Leo's\mousehole.exe", 4242) {
            if !s.needs_admin {
                assert!(!s.command[3].contains(['$', '"', '%']), "{}", s.shell());
            }
        }
    }

    #[test]
    fn queries_quote_the_path() {
        let query = rules_query(r"C:\Leo's\mousehole.exe", "Allow");
        assert!(query[3].contains(r"-Program 'C:\Leo''s\mousehole.exe' "));
    }

    #[test]
    fn elevated_command_quotes_the_path_and_reports_a_cancelled_prompt() {
        let commands = apply_commands(TargetOs::Windows, r"C:\a&b's\mousehole.exe", 4242);
        let command = elevated(&commands);
        assert_eq!(command[..3], ["powershell", "-NoProfile", "-Command"]);
        assert!(command[3].contains(r#"name=all dir=in "program=C:\a&b''s\mousehole.exe" & "#));
        assert!(command[3].contains("if (-not $p) { exit 1 }"));
    }

    #[test]
    fn reads_the_output_of_the_queries() {
        let rules = "\nDisplayName  Action Enabled Profile\n\
                     -----------  ------ ------- -------\n\
                     Mousehole     Block    True Private\n\n";
        assert!(parse_windows_block_rule(rules));
        assert!(!parse_windows_block_rule(""));
        assert!(parse_windows_allow_rule(&rules.replace("Block", "Allow")));
        assert!(!parse_windows_allow_rule("\r\n"));
    }
}
