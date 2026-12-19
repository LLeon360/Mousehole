//! `mousehole cli doctor`: finds out why other computers cannot connect.

use std::{
    net::{SocketAddr, TcpStream},
    process::Command,
    time::Duration,
};

use mousehole_ipc::{
    DEFAULT_PORT,
    firewall::{self, FirewallStatus, Suggestion, TargetOs},
    is_service_running,
};

pub(crate) fn run(apply: bool, port: u16) {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "mousehole".to_string());

    println!(
        "{}",
        service_status(is_service_running(), answers(port), port)
    );

    let Some(os) = firewall::host_os() else {
        println!("Make sure that the firewall allows incoming TCP and UDP on port {port}.");
        return;
    };
    print_firewall_status(os, &exe);

    if apply && (os != TargetOs::Windows || windows_is_elevated()) {
        println!("\nOpening the firewall:\n");
        for suggestion in firewall::apply_commands(os, &exe, port) {
            print_suggestion(&suggestion);
            println!("  {}\n", run_command(&suggestion.command));
        }
        print_firewall_status(os, &exe);
        return;
    }
    if apply {
        println!(
            "\n--apply needs administrator rights. Right-click your terminal in the Start menu, \
             choose \"Run as administrator\" and repeat the command there. These are the \
             commands it runs, and some checks:\n"
        );
    } else {
        let port = match port {
            DEFAULT_PORT => String::new(),
            port => format!(" --port {port}"),
        };
        println!(
            "\nRun these commands to let other computers connect. `mousehole cli doctor \
             --apply{port}` runs those marked [needs admin] for you.\n"
        );
    }
    for suggestion in firewall::suggestions(os, &exe, port) {
        print_suggestion(&suggestion);
        println!();
    }
}

fn service_status(running: bool, port_answers: bool, port: u16) -> String {
    match (running, port_answers) {
        (true, true) => format!("Mousehole is running and answers on port {port}."),
        (true, false) => format!(
            "Mousehole is running, but does not answer on port {port}. If the configuration file \
             sets another port, pass it with --port."
        ),
        (false, true) => {
            format!("Mousehole is not running for this user, but port {port} is in use.")
        }
        (false, false) => "Mousehole is not running.".to_string(),
    }
}

/// Whether something on this computer accepts TCP connections on the port.
fn answers(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn print_firewall_status(os: TargetOs, exe: &str) {
    match firewall::detect_inbound_status(os, exe) {
        FirewallStatus::Allowed => println!("The firewall has a rule that allows Mousehole."),
        FirewallStatus::Missing => println!("The firewall does not allow Mousehole yet."),
        FirewallStatus::Blocked => println!("The firewall has a rule that blocks Mousehole."),
        FirewallStatus::Unknown => {}
    }
}

fn print_suggestion(suggestion: &Suggestion) {
    let admin = if suggestion.needs_admin {
        " [needs admin]"
    } else {
        ""
    };
    println!("  # {}{admin}", suggestion.description);
    println!("  {}", suggestion.shell());
}

/// Runs a command and describes the result.
fn run_command(command: &[String]) -> String {
    if let [sudo, tool, ..] = command {
        if sudo == "sudo" && !is_installed(tool) {
            return format!("-> skipped, {tool} is not installed");
        }
    }
    let Some((program, args)) = command.split_first() else {
        return String::new();
    };
    match Command::new(program).args(args).status() {
        Ok(status) if status.success() => "-> done".to_string(),
        Ok(status) => format!("-> failed ({status})"),
        Err(e) => format!("-> could not be run ({e})"),
    }
}

/// Whether `sudo` would find the program. Firewall tools are often in a folder that only root
/// has in its `PATH`.
fn is_installed(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin".into(), "/sbin".into()])
        .any(|dir| dir.join(program).is_file())
}

/// Whether this process has administrator rights on Windows. `fltmc` only succeeds with them.
fn windows_is_elevated() -> bool {
    match Command::new("fltmc").output() {
        Ok(output) => output.status.success(),
        // without an answer, let the actual commands fail if they have to
        Err(_) => true,
    }
}
