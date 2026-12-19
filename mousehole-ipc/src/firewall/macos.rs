//! The macOS application firewall, which allows programs rather than ports.

use super::{Suggestion, TargetOs, quote, without_sudo};

const SOCKETFILTERFW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";

pub(super) fn suggestions(exe: &str) -> Vec<Suggestion> {
    vec![
        Suggestion::change(
            TargetOs::MacOs,
            "Add Mousehole to the programs the firewall knows",
            &["sudo", SOCKETFILTERFW, "--add", exe],
        ),
        Suggestion::change(
            TargetOs::MacOs,
            "Allow incoming connections to Mousehole",
            &["sudo", SOCKETFILTERFW, "--unblockapp", exe],
        ),
        Suggestion::check(
            TargetOs::MacOs,
            "Check that this Mac finds the other computer by name (put its name in place of \
             other-computer). If it does not, set up the client with its IP address instead",
            ["ping", "-c", "1", "other-computer.local"]
                .map(String::from)
                .to_vec(),
        ),
    ]
}

/// An `osascript` command that shows the macOS administrator prompt.
pub(super) fn elevated(commands: &[Suggestion]) -> Vec<String> {
    // `--add` fails if the program was added before. Joining with `;` instead of `&&` still runs
    // `--unblockapp` in that case.
    let script = commands
        .iter()
        .map(|s| quote::sh_command_line(without_sudo(&s.command)))
        .collect::<Vec<_>>()
        .join("; ");
    vec![
        "osascript".to_string(),
        "-e".to_string(),
        format!(
            "do shell script {} with administrator privileges",
            quote::applescript(&script)
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::apply_commands;

    #[test]
    fn elevated_script_survives_both_levels_of_quoting() {
        let commands = apply_commands(TargetOs::MacOs, "/Apps/Leo's \"x\"/mousehole", 4242);
        let command = elevated(&commands);
        assert_eq!(command[..2], ["osascript", "-e"]);
        let exe = r#"'/Apps/Leo'\\''s \"x\"/mousehole'"#;
        assert_eq!(
            command[2],
            format!(
                "do shell script \"{SOCKETFILTERFW} --add {exe}; \
                 {SOCKETFILTERFW} --unblockapp {exe}\" with administrator privileges"
            )
        );
    }
}
