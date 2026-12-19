//! Local, per-OS helpers for the received-files tray's Reveal / Open actions
//! and for sanitizing peer-controlled file names before they reach the UI.
//!
//! These run in the GTK (display-owning) process — revealing/opening a file is
//! a purely local action on the user's desktop. The tray's Copy action, by
//! contrast, is routed through the daemon over IPC
//! (`FrontendRequest::CopyFilesToClipboard`) so it reuses the same verified
//! `clipboard_files::set_files` path as the on-completion clipboard write.

use std::path::Path;
use std::process::Command;

/// Launch `cmd` and reap it on a detached thread. Dropping a `Child` without
/// `wait()`ing leaves a zombie on Unix until the (long-lived) GTK process
/// exits; the reaper thread blocks on the short-lived helper and lets it go.
/// Best-effort: propagates the spawn error if the helper can't be launched.
fn spawn_and_reap(mut cmd: Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Reduce a (potentially peer-controlled) path to its final component for
/// display. Received names are already sanitized to a safe basename on write
/// (`transfer::sanitize_name`), but the sender controls the bytes, so we
/// defensively take the last path component again here: a value like
/// `../../etc/passwd` collapses to `passwd`, and anything without a usable
/// component falls back to a placeholder rather than rendering a path.
pub fn safe_display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "(unnamed file)".to_string())
}

/// Reveal `path` in the platform file manager, selecting the file itself where
/// the OS supports it (macOS/Windows) and otherwise opening its parent folder
/// (Linux has no portable "select this file" verb). Best-effort: returns the
/// spawn error if the helper is missing or fails to launch.
pub fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg("-R").arg(path);
        spawn_and_reap(cmd)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // `explorer /select,<path>` opens the containing folder with the file
        // highlighted. The verb and path are a single comma-joined argument; the
        // path is quoted because Explorer otherwise splits `/select,` on commas,
        // and a received file name may legitimately contain a comma. It's passed
        // via `raw_arg` because Explorer uses a non-standard command-line parser:
        // Rust's `arg` would re-quote the (already-quoted) string with MSVC rules
        // and Explorer would fail to parse the result.
        let mut cmd = Command::new("explorer");
        cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        spawn_and_reap(cmd)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let dir = path.parent().unwrap_or(path);
        let mut cmd = Command::new("xdg-open");
        cmd.arg(dir);
        spawn_and_reap(cmd)
    }
}

/// Open `path` with the platform's default application for its type.
/// Best-effort: returns the spawn error if the helper is missing or fails.
pub fn open(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(path);
        spawn_and_reap(cmd)
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // `cmd /C start "" "<path>"` invokes ShellExecute via `start`. The empty
        // quoted argument is the window title `start` would otherwise take from a
        // quoted path. The path is wrapped in double quotes and passed as a raw
        // argument so `cmd` does not interpret `& | < > ^` in a peer-controlled
        // file name as shell metacharacters — Windows file names cannot contain
        // a literal `"`, so the quoting cannot be broken out of.
        //
        // Known limitation: `cmd` still expands `%VAR%` even inside quotes, so a
        // received file whose name contains `%` fails to open (the expansion
        // yields an invalid path — it can never open a *different* file, since the
        // fixed `~/Downloads/Mousehole/...` prefix keeps any expansion off-target).
        // Eliminating this needs `ShellExecuteW` (the `windows` crate) to bypass
        // `cmd` entirely; deferred as it can't be verified without Windows hardware.
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", ""])
            .raw_arg(format!("\"{}\"", path.display()));
        spawn_and_reap(cmd)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(path);
        spawn_and_reap(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn safe_display_name_takes_basename() {
        assert_eq!(
            safe_display_name(&PathBuf::from("/tmp/Mousehole/a.txt")),
            "a.txt"
        );
        assert_eq!(
            safe_display_name(&PathBuf::from("report.pdf")),
            "report.pdf"
        );
    }

    #[test]
    fn safe_display_name_strips_traversal_components() {
        // a hostile name is reduced to its final component, never a path
        assert_eq!(
            safe_display_name(&PathBuf::from("../../etc/passwd")),
            "passwd"
        );
        assert_eq!(
            safe_display_name(&PathBuf::from("/a/b/../c/evil.sh")),
            "evil.sh"
        );
    }

    #[test]
    fn safe_display_name_falls_back_when_no_component() {
        assert_eq!(safe_display_name(&PathBuf::from("/")), "(unnamed file)");
        assert_eq!(safe_display_name(&PathBuf::from("..")), "(unnamed file)");
    }
}
