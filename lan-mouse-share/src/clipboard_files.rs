//! Bridge between the OS clipboard's file-list and the file-transfer pipeline,
//! in both directions:
//! - [`set_files`] puts a list of *received* files onto the clipboard so they
//!   can be pasted as files in the native file manager ("paste as files").
//! - [`get_files`] reads the files the user has *copied* in their file manager
//!   so they can be streamed to a peer ("copy files to send" — the mirror).
//!
//! Each platform exposes a different clipboard file-list format:
//! - **Windows:** `CF_HDROP` (a `DROPFILES` structure + NUL-separated paths),
//!   via the `clipboard-win` crate.
//! - **macOS:** `NSPasteboard` populated with `NSURL` file URLs.
//! - **Linux:** the `text/uri-list` MIME target, read/written through the
//!   desktop's standard clipboard helpers (`wl-copy`/`wl-paste` on Wayland,
//!   `xclip` on X11). On write the helper keeps ownership of the selection
//!   after we exit, which is how X11/Wayland clipboards are required to work.
//!
//! Only ever *paths* cross the clipboard, never the bytes.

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

/// Read the file list currently on the OS clipboard, returning the paths that
/// exist on disk as regular files.
///
/// This is the read mirror of [`set_files`]: it lets "copy files to send"
/// source its paths from whatever the user copied in their file manager.
/// Returns [`FileClipboardError::Empty`] when the clipboard holds no file list
/// (or only paths that no longer exist), and [`FileClipboardError::Unsupported`]
/// on platforms without an implementation. Directories are skipped (the
/// transfer pipeline streams regular files only).
pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    let paths = get_files_impl()?;
    let existing: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
    if existing.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    Ok(existing)
}

/// Parse an RFC 2483 `text/uri-list` body into paths, keeping only `file://`
/// URIs. Blank lines and `#` comment lines are ignored. Shared by the Linux
/// backend and unit-tested on every platform.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_uri_list(body: &str) -> Vec<PathBuf> {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(file_uri_to_path)
        .collect()
}

/// Convert a `file://` URI back to a path, reversing [`path_to_file_uri`]:
/// strip the scheme and any authority, then percent-decode. Returns `None` for
/// non-`file` URIs or a URI with no path component.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // `rest` is `authority/path` or `/path`; the path begins at the first '/'
    // (an empty authority — the usual `file:///path` — leaves `rest` starting
    // with '/', so the slice begins at 0).
    let path_part = &rest[rest.find('/')?..];
    Some(bytes_to_path(percent_decode(path_part)))
}

/// Percent-decode a URI path component to raw bytes (the inverse of the
/// `%XX` encoding in [`path_to_file_uri`]). Invalid escapes are passed through
/// literally.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn bytes_to_path(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn bytes_to_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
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

#[cfg(target_os = "linux")]
fn get_files_impl() -> Result<Vec<PathBuf>, FileClipboardError> {
    use std::process::Command;

    // read the `text/uri-list` selection via the same helpers used for writing,
    // preferring the session's native one.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-paste", &["--no-newline", "--type", "text/uri-list"]),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "text/uri-list", "-o"],
            ),
        ]
    } else {
        &[
            (
                "xclip",
                &["-selection", "clipboard", "-t", "text/uri-list", "-o"],
            ),
            ("wl-paste", &["--no-newline", "--type", "text/uri-list"]),
        ]
    };

    let mut last_err = FileClipboardError::Unsupported;
    for (bin, args) in candidates {
        match Command::new(bin).args(*args).output() {
            // a clean exit means the helper found a uri-list on the clipboard;
            // a non-zero exit usually just means "no such target" (clipboard
            // holds something else), so fall through and try the next helper.
            Ok(out) if out.status.success() => {
                let body = String::from_utf8_lossy(&out.stdout);
                let paths = parse_uri_list(&body);
                if paths.is_empty() {
                    last_err = FileClipboardError::Empty;
                    continue;
                }
                return Ok(paths);
            }
            Ok(out) => {
                last_err = FileClipboardError::Backend(format!("{bin} exited with {}", out.status));
            }
            Err(e) => {
                last_err = FileClipboardError::Backend(format!("{bin}: {e}"));
            }
        }
    }
    Err(last_err)
}

#[cfg(target_os = "windows")]
fn get_files_impl() -> Result<Vec<PathBuf>, FileClipboardError> {
    // read CF_HDROP straight into native paths.
    let _clip = clipboard_win::Clipboard::new_attempts(10)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    clipboard_win::raw::get_file_list_path(&mut paths)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    Ok(paths)
}

#[cfg(target_os = "macos")]
fn get_files_impl() -> Result<Vec<PathBuf>, FileClipboardError> {
    use objc2::ClassType;
    use objc2::rc::Retained;
    use objc2::runtime::AnyClass;
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::{NSArray, NSURL};

    // ask the pasteboard for every `NSURL` it holds, then keep the file URLs.
    let classes: Retained<NSArray<AnyClass>> = NSArray::from_slice(&[NSURL::class()]);
    let pasteboard = NSPasteboard::generalPasteboard();
    // SAFETY: `classes` is a valid `NSArray` of `Class` objects and we pass no
    // options dictionary, matching the documented `readObjectsForClasses:` use.
    let objects = match unsafe { pasteboard.readObjectsForClasses_options(&classes, None) } {
        Some(objs) => objs,
        None => return Ok(Vec::new()),
    };

    // index-based access avoids needing the `NSEnumerator` feature on the
    // pared-down objc2-foundation feature set.
    let mut paths = Vec::new();
    for i in 0..objects.count() {
        if let Ok(url) = objects.objectAtIndex(i).downcast::<NSURL>() {
            if !url.isFileURL() {
                continue;
            }
            if let Some(path) = url.path() {
                paths.push(PathBuf::from(path.to_string()));
            }
        }
    }
    Ok(paths)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn get_files_impl() -> Result<Vec<PathBuf>, FileClipboardError> {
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

    #[test]
    fn parse_uri_list_round_trips_set_files_output() {
        // the body `set_files` would write must parse back to the same paths
        let paths = vec![
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/my file (1).txt"),
        ];
        let body = uri_list(&paths);
        assert_eq!(parse_uri_list(&body), paths);
    }

    #[test]
    fn parse_uri_list_handles_authority_blank_and_comment_lines() {
        // file://host/path (empty or named authority), blank + comment lines
        let body = "# this is a comment\r\n\
                    file:///tmp/a.txt\r\n\
                    \r\n\
                    file://localhost/tmp/b.bin\r\n";
        assert_eq!(
            parse_uri_list(body),
            vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.bin")]
        );
    }

    #[test]
    fn parse_uri_list_skips_non_file_schemes() {
        let body = "https://example.com/x\r\nfile:///tmp/a.txt\r\n";
        assert_eq!(parse_uri_list(body), vec![PathBuf::from("/tmp/a.txt")]);
    }

    #[test]
    fn percent_decode_passes_through_invalid_escapes() {
        assert_eq!(percent_decode("%2"), b"%2");
        assert_eq!(percent_decode("%zz"), b"%zz");
        assert_eq!(percent_decode("a%20b"), b"a b");
    }
}
