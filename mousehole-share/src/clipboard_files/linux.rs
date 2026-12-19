//! File lists on the Linux clipboard, as a `text/uri-list`.
//!
//! An application has to keep running to serve what it put on the clipboard. `wl-copy` and `xclip`
//! do that in the background.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use super::{FileClipboardError, uri_list};

type Helper = (&'static str, &'static [&'static str]);

const WL_COPY: Helper = ("wl-copy", &["--type", "text/uri-list"]);
const WL_PASTE: Helper = ("wl-paste", &["--no-newline", "--type", "text/uri-list"]);
const XCLIP_COPY: Helper = ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]);
const XCLIP_PASTE: Helper = (
    "xclip",
    &["-selection", "clipboard", "-t", "text/uri-list", "-o"],
);

/// The helper for the current session first. The other one may work through XWayland.
fn in_order_of_preference(wayland: Helper, x11: Helper) -> [Helper; 2] {
    match std::env::var_os("WAYLAND_DISPLAY") {
        Some(_) => [wayland, x11],
        None => [x11, wayland],
    }
}

/// Run `action` with each helper until one succeeds, and return the last error otherwise.
fn try_helpers<T>(
    helpers: [Helper; 2],
    action: impl Fn(Helper) -> Result<T, FileClipboardError>,
) -> Result<T, FileClipboardError> {
    let [first, second] = helpers;
    action(first).or_else(|_| action(second))
}

pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    let list = uri_list::encode(paths);
    try_helpers(
        in_order_of_preference(WL_COPY, XCLIP_COPY),
        |(program, args)| {
            let error = |e| FileClipboardError::Backend(format!("{program}: {e}"));
            let mut child = Command::new(program)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(error)?;
            if let Some(mut stdin) = child.stdin.take() {
                // if this fails, so does the exit status
                let _ = stdin.write_all(list.as_bytes());
            }
            // the helper moves to the background once it owns the clipboard
            let status = child.wait().map_err(error)?;
            if !status.success() {
                let message = format!("{program} exited with {status}");
                return Err(FileClipboardError::Backend(message));
            }
            log::debug!("placed {} file(s) on clipboard via {program}", paths.len());
            Ok(())
        },
    )
}

pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    try_helpers(
        in_order_of_preference(WL_PASTE, XCLIP_PASTE),
        |(program, args)| {
            let output = Command::new(program)
                .args(args)
                .output()
                .map_err(|e| FileClipboardError::Backend(format!("{program}: {e}")))?;
            // this is also the result when the clipboard has something other than files
            if !output.status.success() {
                let message = format!("{program} exited with {}", output.status);
                return Err(FileClipboardError::Backend(message));
            }
            let paths = uri_list::parse(&String::from_utf8_lossy(&output.stdout));
            if paths.is_empty() {
                return Err(FileClipboardError::Empty);
            }
            Ok(paths)
        },
    )
}
