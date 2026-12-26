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

// Only used if `lock_at_once` fails. Turning the display off locks the screen only if the system
// settings require the password immediately after that.
#[cfg(target_os = "macos")]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[("pmset", &["displaysleepnow"])];

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
const LOCK_COMMANDS: &[(&str, &[&str])] = &[];

/// Lock the screen of this computer. Blocks until the command has finished.
pub fn lock_session() {
    #[cfg(target_os = "macos")]
    if macos::lock_at_once() {
        return;
    }
    if LOCK_COMMANDS.is_empty() {
        log::warn!("lock-all: locking is not supported on this platform; ignoring");
        return;
    }
    for (program, args) in LOCK_COMMANDS {
        match std::process::Command::new(program).args(*args).status() {
            Ok(status) if status.success() => {
                log::info!("lock-all: `{program}` succeeded");
                return;
            }
            // `loginctl` fails if there is no logind session
            Ok(status) => log::debug!("lock-all: `{program}` exited with {status}; trying next"),
            Err(e) => log::debug!("lock-all: `{program}` unavailable: {e}"),
        }
    }
    log::warn!("lock-all: no working lock command found; session not locked");
}

/// macOS has no public function or current command that locks the screen. This is the private one
/// that lock screen utilities use. It is looked up while running, so that Mousehole still starts if
/// a later macOS drops it.
#[cfg(target_os = "macos")]
mod macos {
    type LockScreen = unsafe extern "C" fn() -> libc::c_int;

    pub(super) fn find() -> Option<LockScreen> {
        const LIBRARY: &std::ffi::CStr =
            c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";
        // SAFETY: both names end in a NUL byte, the library stays loaded as long as the
        // function can be called, and the function takes no arguments and returns an `int`.
        unsafe {
            let library = libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_LAZY);
            if library.is_null() {
                return None;
            }
            let symbol = libc::dlsym(library, c"SACLockScreenImmediate".as_ptr());
            (!symbol.is_null())
                .then(|| std::mem::transmute::<*mut libc::c_void, LockScreen>(symbol))
        }
    }

    pub(super) fn lock_at_once() -> bool {
        let Some(lock) = find() else {
            log::warn!("lock-all: this macOS has no function to lock the screen");
            return false;
        };
        // SAFETY: see `find`
        let status = unsafe { lock() };
        if status == 0 {
            log::info!("lock-all: screen locked");
        } else {
            log::warn!("lock-all: locking the screen failed with {status}");
        }
        status == 0
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_lock_function_exists() {
            // only looked up, calling it would lock the screen of the person running the tests
            assert!(super::find().is_some());
        }
    }
}
