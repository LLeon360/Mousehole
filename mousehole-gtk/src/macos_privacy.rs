//! The macOS permissions Mousehole needs, and relaunching the app after they change.
//!
//! Since macOS 13, the Accessibility permission also covers what Input Monitoring and Post
//! Event allow, so Accessibility is the only one the user is asked to turn on.

use std::ffi::{c_uchar, c_void};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, Once};

use gtk::glib;

// Waits until stdin is closed, then runs `open -n <bundle>`. Without `-n`, macOS may still
// consider the app running shortly after it exited, and not start it.
const RELAUNCH_AFTER_EXIT_SCRIPT: &str = "while IFS= read -r _; do :; done; exec \"$1\" -n \"$2\"";
static RELAUNCH_SIGNAL: Mutex<Option<UnixStream>> = Mutex::new(None);

// These return `Boolean`, which is an `unsigned char` and not a C `bool`. Declaring them as
// `-> bool` would be undefined behavior for any value other than 0 and 1.
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> c_uchar;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> c_uchar;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: *const c_void;
    static kCFTypeDictionaryValueCallBacks: *const c_void;
    static kCFBooleanTrue: *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

// kAXTrustedCheckOptionPrompt is a CFStringRef exported from ApplicationServices.
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGRequestListenEventAccess() -> c_uchar;
    fn CGRequestPostEventAccess() -> c_uchar;

    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: *const c_void,
        user_info: *const c_void,
    ) -> *const c_void;
}

pub fn accessibility_granted() -> bool {
    let raw = unsafe { AXIsProcessTrusted() };
    log::debug!("AXIsProcessTrusted() = {raw}");
    raw != 0
}

pub enum AccessibilityChange {
    /// The daemon could not start capture and emulation without the permission, and only a
    /// relaunch makes it try again.
    Granted,
    /// The app has to quit at once. An event tap that is still active after the permission
    /// is gone can swallow all clicks and keys until its process ends.
    Revoked,
}

/// Call `on_change` on the GTK main thread whenever the Accessibility permission changes.
/// This polls, because macOS only sends accessibility notifications to apps that already have
/// the permission.
pub fn watch_accessibility<F>(mut on_change: F)
where
    F: FnMut(AccessibilityChange) + 'static,
{
    let mut last = accessibility_granted();
    log::info!("watching Accessibility state (initial = {last})");
    glib::timeout_add_seconds_local(1, move || {
        let current = accessibility_granted();
        if current != last {
            log::info!("Accessibility state flip: {last} -> {current}");
            on_change(if current {
                AccessibilityChange::Granted
            } else {
                AccessibilityChange::Revoked
            });
            last = current;
        }
        glib::ControlFlow::Continue
    });
}

pub fn open_accessibility_settings() {
    open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility");
}

/// Start the app again once this process has exited. After this returns `Ok`, the caller has
/// to quit.
///
/// Waiting for the exit matters because `main` stops the daemon on the way out. A new instance
/// started earlier would connect to that daemon and lose it.
pub fn relaunch_bundle() -> io::Result<()> {
    let bundle = bundle_path(&std::env::current_exe()?)?;
    let mut signal = RELAUNCH_SIGNAL
        .lock()
        .map_err(|_| io::Error::other("relaunch state lock poisoned"))?;
    if signal.is_some() {
        return Ok(());
    }

    // The operating system closes `write_end` when this process exits, however that happens.
    // The daemon is already running and did not inherit it, so it cannot keep it open.
    let (read_end, write_end) = UnixStream::pair()?;
    relaunch_command(&bundle, read_end).spawn().map(drop)?;
    *signal = Some(write_end);
    Ok(())
}

fn bundle_path(executable: &Path) -> io::Result<PathBuf> {
    let macos = executable
        .parent()
        .filter(|directory| directory.file_name().is_some_and(|name| name == "MacOS"))
        .ok_or_else(invalid_bundle_path)?;
    let contents = macos
        .parent()
        .filter(|directory| directory.file_name().is_some_and(|name| name == "Contents"))
        .ok_or_else(invalid_bundle_path)?;
    let bundle = contents
        .parent()
        .filter(|directory| {
            directory
                .extension()
                .is_some_and(|extension| extension == "app")
        })
        .ok_or_else(invalid_bundle_path)?;
    Ok(bundle.to_owned())
}

fn invalid_bundle_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "executable is not inside <bundle>.app/Contents/MacOS",
    )
}

fn relaunch_command(bundle: &Path, read_end: UnixStream) -> Command {
    relaunch_command_with_opener(Path::new("/usr/bin/open"), bundle, read_end)
}

fn relaunch_command_with_opener(opener: &Path, bundle: &Path, read_end: UnixStream) -> Command {
    let read_end: OwnedFd = read_end.into();
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(RELAUNCH_AFTER_EXIT_SCRIPT)
        .arg("mousehole-relaunch")
        .arg(opener)
        .arg(bundle)
        .stdin(Stdio::from(read_end))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Make the app appear under Privacy > Input Monitoring in the system settings.
///
/// `CGRequestListenEventAccess` should do that but often does nothing, in particular after
/// `tccutil reset ListenEvent`. Trying to create an event tap does it reliably, even when the
/// attempt fails.
unsafe fn ensure_listed_in_input_monitoring() {
    let req = CGRequestListenEventAccess();
    log::debug!("CGRequestListenEventAccess() = {req}");
    let cb = input_monitoring_noop_tap_callback as *const c_void;
    // A session tap (1) needs only Input Monitoring. A HID tap (0) needs Accessibility as
    // well, and asking for one would show a second Accessibility prompt.
    // The other arguments: kCGHeadInsertEventTap = 0, kCGEventTapOptionListenOnly = 1, and a
    // mask of kCGEventKeyDown = 1 << 10.
    let tap = CGEventTapCreate(1, 0, 1, 1 << 10, cb, std::ptr::null());
    log::debug!("CGEventTapCreate(kCGSessionEventTap) -> {tap:?}");
    if !tap.is_null() {
        CFRelease(tap);
    }
}

extern "C" fn input_monitoring_noop_tap_callback(
    _proxy: *const c_void,
    _ty: u32,
    event: *const c_void,
    _refcon: *const c_void,
) -> *const c_void {
    // Never called, because the tap is not added to a run loop.
    event
}

fn open_url(url: &str) {
    if let Err(e) = Command::new("open").arg(url).spawn() {
        log::warn!("failed to open {url}: {e}");
    }
}

/// Show the system prompt for the Accessibility permission if it is missing. Does nothing when
/// called again, so that activating the app does not repeat the prompt.
pub fn request_permissions() {
    static REQUESTED: Once = Once::new();
    REQUESTED.call_once(request_permissions_once);
}

fn request_permissions_once() {
    if !accessibility_granted() {
        // Only this prompt. Registering for the other two permissions without Accessibility
        // can show a second Accessibility prompt on top, so that waits for the next launch.
        log::info!("asking for the Accessibility permission");
        unsafe {
            let key = kAXTrustedCheckOptionPrompt;
            let value = kCFBooleanTrue;
            let options = CFDictionaryCreate(
                kCFAllocatorDefault,
                &key as *const _,
                &value as *const _,
                1,
                kCFTypeDictionaryKeyCallBacks,
                kCFTypeDictionaryValueCallBacks,
            );
            AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
        }
        return;
    }
    // Do this even if the permission seems to be granted: an app started from a terminal
    // inherits the permission of the terminal and is not listed itself.
    log::info!("ensuring Mousehole is listed under Input Monitoring");
    unsafe {
        ensure_listed_in_input_monitoring();
    }
    log::info!("ensuring Mousehole is listed under Accessibility > Post Event");
    unsafe {
        CGRequestPostEventAccess();
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn resolves_only_expected_bundle_layout() {
        let executable = Path::new("/Applications/My Mousehole.app/Contents/MacOS/mousehole");
        assert_eq!(
            bundle_path(executable).unwrap(),
            Path::new("/Applications/My Mousehole.app")
        );
        assert!(bundle_path(Path::new("/usr/local/bin/mousehole")).is_err());
        assert!(
            bundle_path(Path::new(
                "/Applications/My Mousehole.app/Resources/MacOS/mousehole"
            ))
            .is_err()
        );
        assert!(
            bundle_path(Path::new(
                "/Applications/My Mousehole/Contents/MacOS/mousehole"
            ))
            .is_err()
        );
    }

    #[test]
    fn relaunch_arguments_preserve_bundle_path() {
        let bundle = Path::new("/Applications/Mouse $hole `테스트`.app");
        let (read_end, _write_end) = UnixStream::pair().unwrap();
        let command = relaunch_command(bundle, read_end);
        assert_eq!(command.get_program(), OsStr::new("/bin/sh"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-c"),
                OsStr::new(RELAUNCH_AFTER_EXIT_SCRIPT),
                OsStr::new("mousehole-relaunch"),
                OsStr::new("/usr/bin/open"),
                bundle.as_os_str(),
            ]
        );
    }

    #[test]
    fn relaunch_waits_for_the_exit_signal() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "mousehole relaunch $`테스트`-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();

        let opener = directory.join("open");
        let marker = directory.join("opened");
        fs::write(&opener, "#!/bin/sh\n/usr/bin/touch \"$2\"\n").unwrap();
        fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).unwrap();

        let (read_end, write_end) = UnixStream::pair().unwrap();
        let mut helper = relaunch_command_with_opener(&opener, &marker, read_end)
            .spawn()
            .unwrap();

        // As long as `write_end` is open, the app must not be started.
        thread::sleep(Duration::from_millis(1250));
        assert!(!marker.exists());

        drop(write_end);
        // Wait up to 10 seconds, for slow CI runners.
        let status = (0..400).find_map(|_| {
            let status = helper.try_wait().unwrap();
            if status.is_none() {
                thread::sleep(Duration::from_millis(25));
            }
            status
        });
        if status.is_none() {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        assert!(status.is_some_and(|status| status.success()));
        assert!(marker.exists());

        fs::remove_dir_all(directory).unwrap();
    }
}
