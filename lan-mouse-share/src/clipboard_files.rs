//! Put a list of received files onto the OS clipboard so they can be pasted as
//! files in the native file manager ("paste as files").
//!
//! Each platform exposes a different clipboard file-list format:
//! - **Windows:** `CF_HDROP` (a `DROPFILES` structure + NUL-separated paths),
//!   set via the `clipboard-win` crate.
//! - **macOS:** `NSPasteboard` populated with `NSURL` file URLs.
//! - **Linux:** the `text/uri-list` MIME target, written through the desktop's
//!   standard clipboard helper (`wl-copy` on Wayland, `xclip` on X11).
//!   The helper keeps ownership of the selection after we exit, which is how
//!   X11/Wayland clipboards are required to work.
//!
//! Received files are always staged on disk first (see [`crate::transfer`]); we
//! only ever put *paths* on the clipboard, never the bytes.

use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum FileClipboardError {
    #[error("no usable file paths")]
    Empty,
    #[error("clipboard file lists are not supported on this platform")]
    Unsupported,
    #[error("clipboard error: {0}")]
    Backend(String),
}

/// Place `paths` on the OS clipboard as a paste-able file list.
///
/// Paths should already exist on disk (they are the verified, committed files
/// from a completed transfer). Returns [`FileClipboardError::Unsupported`] on
/// platforms without an implementation.
pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    if paths.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    set_files_impl(paths)
}

/// Build an RFC 2483 `text/uri-list` body from absolute paths: one `file://`
/// URI per line. Per the `URI-List = 1*( URI CRLF )` grammar every line —
/// including the last — is CRLF-terminated. Shared by the Linux backend (and
/// unit-tested on every platform).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn uri_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| format!("{}\r\n", path_to_file_uri(p)))
        .collect()
}

/// Convert an absolute path to a `file://` URI, percent-encoding bytes outside
/// the RFC 3986 unreserved set (keeping `/` as the path separator).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn path_to_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::from("file://");
    for &b in s.as_bytes() {
        match b {
            b'/' => out.push('/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn set_files_impl(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let body = uri_list(paths);

    // (command, args) for the available clipboard helper, preferring Wayland.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-copy", &["--type", "text/uri-list"]),
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
            ("wl-copy", &["--type", "text/uri-list"]),
        ]
    };

    let mut last_err = FileClipboardError::Unsupported;
    for (bin, args) in candidates {
        let mut child = match Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            // helper not installed; try the next one
            Err(e) => {
                last_err = FileClipboardError::Backend(format!("{bin}: {e}"));
                continue;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(body.as_bytes());
            // drop closes stdin so the helper reads EOF, takes the selection,
            // and forks into the background
        }
        // the foreground process exits promptly once it owns the selection;
        // reap it and only treat a clean exit as success, otherwise try the
        // next helper (e.g. the helper exists but has no display to talk to)
        match child.wait() {
            Ok(status) if status.success() => {
                log::debug!("placed {} file(s) on clipboard via {bin}", paths.len());
                return Ok(());
            }
            Ok(status) => {
                last_err = FileClipboardError::Backend(format!("{bin} exited with {status}"));
            }
            Err(e) => {
                last_err = FileClipboardError::Backend(format!("{bin}: {e}"));
            }
        }
    }
    Err(last_err)
}

#[cfg(target_os = "windows")]
fn set_files_impl(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    // CF_HDROP wants the native path strings.
    let list: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    // `FileList`'s setter is implemented for the unsized `[T]`, which the
    // `set_clipboard` helper can't take by value, so open the clipboard
    // ourselves and write via the raw API (clear first, then set CF_HDROP).
    let _clip = clipboard_win::Clipboard::new_attempts(10)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    clipboard_win::raw::empty().map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    clipboard_win::raw::set_file_list(&list)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    log::debug!("placed {} file(s) on clipboard via CF_HDROP", paths.len());
    Ok(())
}

#[cfg(target_os = "macos")]
fn set_files_impl(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSString, NSURL};

    // Publish the files as `public.file-url` via the modern `writeObjects` API,
    // which Finder and modern apps read for "paste as files". We deliberately do
    // NOT also poke the classic `NSFilenamesPboardType` (addTypes/setPropertyList)
    // here: Apple warns against mixing the modern and classic pasteboard APIs on a
    // single change count, and the battle-tested reference for this
    // (super_native_extensions, the engine behind Flutter's super_clipboard) uses
    // modern `writeObjects` exclusively.
    // `NSURL` needs a UTF-8 path. macOS paths are UTF-8 in practice (APFS/HFS+),
    // but rather than silently drop a non-UTF-8 path we log it and skip it.
    let mut urls: Vec<Retained<NSURL>> = Vec::with_capacity(paths.len());
    for p in paths {
        match p.to_str() {
            Some(s) => urls.push(NSURL::fileURLWithPath(&NSString::from_str(s))),
            None => log::warn!(
                "clipboard: skipping file with non-UTF-8 path: {}",
                p.display()
            ),
        }
    }
    if urls.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    let placed = urls.len();

    // `writeObjects` takes the `NSPasteboardWriting` protocol; `NSURL` conforms.
    let writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = urls
        .into_iter()
        .map(ProtocolObject::from_retained)
        .collect();
    let write_objects = NSArray::from_retained_slice(&writers);

    // `generalPasteboard`, `clearContents` and `writeObjects` are all safe fns
    // in objc2-app-kit 0.3 — no `unsafe` block needed (and an unused one would
    // fail the project's `-D warnings` clippy on the macOS runners).
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    if !pasteboard.writeObjects(&write_objects) {
        return Err(FileClipboardError::Backend(
            "NSPasteboard writeObjects returned false".into(),
        ));
    }
    log::debug!("placed {placed} file(s) on clipboard via NSPasteboard (public.file-url)");
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn set_files_impl(_paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    Err(FileClipboardError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_is_crlf_terminated_file_uris() {
        // RFC 2483: every URI, including the last, is followed by CRLF
        let paths = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.bin")];
        assert_eq!(
            uri_list(&paths),
            "file:///tmp/a.txt\r\nfile:///tmp/b.bin\r\n"
        );
    }

    #[test]
    fn special_characters_are_percent_encoded() {
        let uri = path_to_file_uri(Path::new("/tmp/my file (1).txt"));
        assert_eq!(uri, "file:///tmp/my%20file%20%281%29.txt");
        // separators stay literal so the path structure survives
        assert!(uri.starts_with("file:///tmp/"));
    }
}
