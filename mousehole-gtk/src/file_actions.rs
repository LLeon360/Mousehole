//! Showing and opening received files, and describing files to the user.

use std::path::Path;
use std::process::Command;

use gtk::gio;

/// Start `cmd` and wait for it on another thread. Without the wait, every helper would stay
/// behind as a zombie process on Unix until Mousehole exits.
fn spawn_and_reap(mut cmd: Command) -> std::io::Result<()> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The name of a file without its folder. The name was chosen by the sender, so a title
/// made from it needs its markup escaped.
pub fn safe_display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "(unnamed file)".to_string())
}

/// Show a file in the file manager. On Linux this only opens its folder, since there is no
/// command for selecting a file that works on every desktop. Fails only if the file manager
/// cannot be started.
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
        // Explorer parses its command line in its own way. The path needs quotes because
        // it may contain a comma, which Explorer treats as a separator, and `raw_arg`
        // because `arg` would quote the whole argument again.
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

/// Open a file with the default application for its type. Windows itself tells the user if there
/// is no such application. On the other systems the command only ends with an error, which is
/// returned here.
pub async fn open(path: &Path) -> Result<(), String> {
    let mut child = open_command(path).spawn().map_err(|e| e.to_string())?;
    let status = gio::spawn_blocking(move || child.wait())
        .await
        .map_err(|_| "waiting for the command failed".to_string())?
        .map_err(|e| e.to_string())?;
    if open_failed(status.code()) {
        return Err("no application could open it".to_string());
    }
    Ok(())
}

/// Whether the exit code of the command from [`open_command`] means that nothing was opened.
fn open_failed(code: Option<i32>) -> bool {
    if cfg!(target_os = "windows") {
        false
    } else if cfg!(target_os = "macos") {
        code != Some(0)
    } else {
        // Some desktops keep `xdg-open` running until the application ends, and then return the
        // code of the application. These are the codes that `xdg-open` documents for itself.
        matches!(code, Some(3 | 4))
    }
}

fn open_command(path: &Path) -> Command {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        cmd.arg(path);
        cmd
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // The sender chose the file name, so `cmd` must not act on `& | < > ^` in it. The
        // quotes prevent that, and a Windows file name cannot contain a quote to end them.
        // `start` takes its first quoted argument as a window title, hence the empty one.
        //
        // TODO: use `ShellExecuteW`. `cmd` expands `%VAR%` even inside quotes, so a file with
        // such a name does not open.
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", ""])
            .raw_arg(format!("\"{}\"", path.display()));
        cmd
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(path);
        cmd
    }
}

/// A byte count for display, such as `1.5 MiB`.
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = n as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

pub fn file_count(n: usize) -> String {
    match n {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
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

    #[test]
    fn human_bytes_uses_the_largest_fitting_unit() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TiB");
    }
}
