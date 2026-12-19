//! Locks the screen with the command of the operating system.
//!
//! Peers can ask for this. The commands are fixed, so a peer can lock the screen but cannot
//! make this computer run anything else.

/// Programs and their arguments, tried in order until one succeeds.
#[cfg(target_os = "linux")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[
    ("loginctl", &["lock-session"]),
    // for systems without systemd-logind
    ("xdg-screensaver", &["lock"]),
];

#[cfg(target_os = "windows")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[("rundll32.exe", &["user32.dll,LockWorkStation"])];

#[cfg(target_os = "macos")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[
    // shows the login window
    (
        "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession",
        &["-suspend"],
    ),
    // Turns the display off. This locks the screen only if the system settings require the
    // password immediately after that.
    ("pmset", &["displaysleepnow"]),
];

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[];

/// Lock the screen of this computer. Blocks until the command has finished.
pub fn lock_session() {
    if LOCK_COMMANDS.is_empty() {
        log::warn!("lock-all: locking is not supported on this platform; ignoring");
        return;
    }
    for (program, args) in LOCK_COMMANDS {
        match std::process::Command::new(program).args(*args).status() {
            Ok(status) if status.success() => {
                log::info!("lock-all: locked session via `{program}`");
                return;
            }
            // `loginctl` fails if there is no logind session
            Ok(status) => log::debug!("lock-all: `{program}` exited with {status}; trying next"),
            Err(e) => log::debug!("lock-all: `{program}` unavailable: {e}"),
        }
    }
    log::warn!("lock-all: no working lock command found; session not locked");
}
