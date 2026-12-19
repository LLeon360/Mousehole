//! firewalld (Fedora, openSUSE) and ufw (Debian, Ubuntu).

use super::{Suggestion, TargetOs, quote, without_sudo};

pub(super) fn suggestions(port: u16) -> Vec<Suggestion> {
    let tcp = format!("{port}/tcp");
    let udp = format!("{port}/udp");
    let change =
        |description, command: &[&str]| Suggestion::change(TargetOs::Linux, description, command);
    vec![
        change(
            "With firewalld: allow the port permanently",
            &[
                "sudo",
                "firewall-cmd",
                "--permanent",
                &format!("--add-port={tcp}"),
                &format!("--add-port={udp}"),
            ],
        ),
        change(
            "With firewalld: put the change into effect",
            &["sudo", "firewall-cmd", "--reload"],
        ),
        change(
            "With ufw instead: allow the port for clipboard and files",
            &["sudo", "ufw", "allow", &tcp],
        ),
        change(
            "With ufw instead: allow the port for keyboard and mouse",
            &["sudo", "ufw", "allow", &udp],
        ),
    ]
}

/// A `pkexec` command that runs the commands for whichever firewall tool is installed.
pub(super) fn elevated(commands: &[Suggestion]) -> Vec<String> {
    // one group of command lines for each firewall tool
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for suggestion in commands {
        let command = without_sudo(&suggestion.command);
        let Some(program) = command.first() else {
            continue;
        };
        let line = quote::sh_command_line(command);
        match groups.last_mut() {
            Some((previous, lines)) if *previous == program.as_str() => lines.push(line),
            _ => groups.push((program, vec![line])),
        }
    }

    let mut script = String::new();
    for (program, lines) in groups {
        script.push_str(&format!(
            "if command -v {program} >/dev/null 2>&1; then {}; exit; fi; ",
            lines.join(" && ")
        ));
    }
    script.push_str("echo 'No supported firewall (firewalld or ufw) found' >&2; exit 1");

    ["pkexec", "sh", "-c", &script].map(String::from).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_the_configured_port_for_both_protocols() {
        let lines: Vec<_> = suggestions(5555).iter().map(Suggestion::shell).collect();
        assert_eq!(
            lines,
            [
                "sudo firewall-cmd --permanent --add-port=5555/tcp --add-port=5555/udp",
                "sudo firewall-cmd --reload",
                "sudo ufw allow 5555/tcp",
                "sudo ufw allow 5555/udp",
            ]
        );
    }

    #[test]
    fn elevated_script_uses_the_first_installed_tool() {
        let command = elevated(&suggestions(4242));
        assert_eq!(command[..3], ["pkexec", "sh", "-c"]);
        assert_eq!(
            command[3],
            "if command -v firewall-cmd >/dev/null 2>&1; then \
             firewall-cmd --permanent --add-port=4242/tcp --add-port=4242/udp && \
             firewall-cmd --reload; exit; fi; \
             if command -v ufw >/dev/null 2>&1; then \
             ufw allow 4242/tcp && ufw allow 4242/udp; exit; fi; \
             echo 'No supported firewall (firewalld or ufw) found' >&2; exit 1"
        );
    }
}
