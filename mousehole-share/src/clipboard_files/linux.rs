//! File lists on the Linux clipboard, as a `text/uri-list`.
//!
//! An application has to keep running to serve what it put on the clipboard. `wl-copy` and `xclip`
//! do that in the background.

use std::io::{self, Write};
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

/// Run `action` with each helper until one succeeds. Otherwise return the last error of a helper
/// that is installed, because it says more than that the other one is missing.
fn helper_error(program: &str, error: io::Error) -> FileClipboardError {
    match error.kind() {
        io::ErrorKind::NotFound => FileClipboardError::NoHelper,
        _ => FileClipboardError::Backend(format!("{program}: {error}")),
    }
}

fn try_helpers<T>(
    helpers: [Helper; 2],
    action: impl Fn(Helper) -> Result<T, FileClipboardError>,
) -> Result<T, FileClipboardError> {
    let [first, second] = helpers;
    action(first).or_else(|first_error| {
        action(second).map_err(|e| match e {
            FileClipboardError::NoHelper => first_error,
            e => e,
        })
    })
}

pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    let list = uri_list::encode(paths);
    try_helpers(
        in_order_of_preference(WL_COPY, XCLIP_COPY),
        |(program, args)| {
            let error = |e| helper_error(program, e);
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
                .map_err(|e| helper_error(program, e))?;
            // the helper fails when the clipboard has something other than files
            if !output.status.success() {
                log::debug!("{program} exited with {}", output.status);
                return Err(FileClipboardError::Empty);
            }
            let paths = uri_list::parse(&String::from_utf8_lossy(&output.stdout));
            if paths.is_empty() {
                return Err(FileClipboardError::Empty);
            }
            Ok(paths)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_helper_is_only_reported_if_the_other_one_is_missing_too() {
        let missing = || Err::<(), _>(FileClipboardError::NoHelper);
        let error = |first_is_missing: bool| {
            let action = |(program, _): Helper| match (program, first_is_missing) {
                ("wl-paste", false) | ("xclip", true) => Err(FileClipboardError::Empty),
                _ => missing(),
            };
            try_helpers([WL_PASTE, XCLIP_PASTE], action).unwrap_err()
        };
        assert!(matches!(error(true), FileClipboardError::Empty));
        assert!(matches!(error(false), FileClipboardError::Empty));
        let error = try_helpers([WL_PASTE, XCLIP_PASTE], |_| missing()).unwrap_err();
        assert!(matches!(error, FileClipboardError::NoHelper));
    }
}
