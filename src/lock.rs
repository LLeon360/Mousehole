//! Best-effort session locking for the "lock all machines" feature.
//!
//! Each platform shells out to its native lock command. This is intentionally
//! a fixed, per-OS list of well-known commands — never a value derived from the
//! network — so a peer's [`LockAll`](mousehole_share::DataMsg::LockAll) request
//! can only lock the screen, not run arbitrary programs. If no candidate
//! succeeds (or the platform is unsupported) we log and no-op, matching the
//! issue's acceptance criteria.

/// Candidate lock commands for the current platform, tried in order until one
/// spawns successfully. `(program, args)`.
#[cfg(target_os = "linux")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[
    // systemd-logind: locks the current session (handled by the DE / screensaver)
    ("loginctl", &["lock-session"]),
    // generic XDG fallback for non-systemd / X11 setups
    ("xdg-screensaver", &["lock"]),
];

#[cfg(target_os = "windows")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[("rundll32.exe", &["user32.dll,LockWorkStation"])];

#[cfg(target_os = "macos")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[
    // canonical session lock: switch to the login window (fast-user-switching
    // lock). Locks regardless of the "require password" grace-period setting,
    // unlike `pmset displaysleepnow` which only sleeps the display.
    (
        "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession",
        &["-suspend"],
    ),
    // fallback for setups where CGSession is unavailable: sleep the display.
    // Only locks when a zero "require password" grace period is configured.
    ("pmset", &["displaysleepnow"]),
];

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[];

/// Lock the local session, trying each platform command until one launches.
/// Best-effort: logs and returns without error if nothing is available.
///
/// Always invoked from a blocking context (`tokio::task::spawn_blocking` in
/// `Service`), so it waits on the child with `Command::status` — this reaps
/// the process (no zombies) and lets us log the exit status.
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
            // present but failed (e.g. `loginctl` with no active logind
            // session): fall through to the next candidate
            Ok(status) => log::debug!("lock-all: `{program}` exited with {status}; trying next"),
            Err(e) => log::debug!("lock-all: `{program}` unavailable: {e}"),
        }
    }
    log::warn!("lock-all: no working lock command found; session not locked");
}
