//! Quoting for the shells the setup commands pass through. The window runs them with
//! administrator rights, so a path that breaks out of its quotes would run as a command.

/// Quotes an argument for a POSIX shell.
pub(super) fn sh(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// A command for a POSIX shell, quoted only where necessary so it stays readable.
pub(super) fn sh_command_line(command: &[String]) -> String {
    join(command, |arg| {
        if arg.chars().all(is_plain) {
            arg.to_owned()
        } else {
            sh(arg)
        }
    })
}

/// A command for `cmd.exe`, which also works in PowerShell.
///
/// Outside of double quotes, `cmd.exe` ends the command at characters such as `&`, and
/// PowerShell splits arguments at commas. The arguments contain no double quotes, because
/// Windows does not allow them in file names. `%` keeps its meaning inside quotes and cannot be
/// escaped here, so a path that contains the name of a variable between two `%` does not work.
pub(super) fn windows_command_line(command: &[String]) -> String {
    join(command, |arg| {
        if arg.chars().all(|c| is_plain(c) || c == '\\') {
            arg.to_owned()
        } else {
            format!("\"{arg}\"")
        }
    })
}

/// Quotes a string for PowerShell, which accepts typographic apostrophes as single quotes, so
/// those have to be doubled as well.
pub(super) fn powershell(s: &str) -> String {
    let mut quoted = String::from("'");
    for c in s.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// Quotes a string for AppleScript.
pub(super) fn applescript(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

fn join(command: &[String], quote: impl Fn(&str) -> String) -> String {
    command
        .iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a character means nothing special to any of the shells.
fn is_plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || "-_./:=".contains(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn sh_quotes_only_where_necessary() {
        let line = sh_command_line(&command(&["ufw", "allow", "/o'b $x/a"]));
        assert_eq!(line, r"ufw allow '/o'\''b $x/a'");
    }

    #[test]
    fn windows_quotes_only_where_necessary() {
        let line = windows_command_line(&command(&["netsh", "dir=in", r"program=C:\a&b\m.exe"]));
        assert_eq!(line, r#"netsh dir=in "program=C:\a&b\m.exe""#);
    }

    #[test]
    fn powershell_doubles_every_kind_of_single_quote() {
        assert_eq!(powershell("it's ‘ ’ ‚ ‛"), "'it''s ‘‘ ’’ ‚‚ ‛‛'");
    }

    #[test]
    fn applescript_escapes_quotes_and_backslashes() {
        assert_eq!(applescript(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
