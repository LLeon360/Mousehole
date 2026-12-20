//! Lists of files on the OS clipboard, as used by file managers for copy and paste.
//!
//! The clipboard holds the paths of the files. The calls can block.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", test))]
mod uri_list;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

#[derive(Debug, thiserror::Error)]
pub enum FileClipboardError {
    #[error("there are no files on the clipboard. Copy some in the file manager first")]
    Empty,
    #[error("clipboard error: {0}")]
    Backend(String),
    /// no program is installed that reads and writes the clipboard
    #[cfg(target_os = "linux")]
    #[error("copied files need the program wl-clipboard (on Wayland) or xclip (on X11)")]
    NoHelper,
}

/// Put `paths` on the clipboard.
pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    if paths.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    platform::set_files(paths)
}

/// The paths on the clipboard. They may be folders, or not exist any more.
pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    let paths = platform::get_files()?;
    if paths.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    Ok(paths)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod platform {
    use super::*;

    pub fn set_files(_paths: &[PathBuf]) -> Result<(), FileClipboardError> {
        Err(FileClipboardError::Backend("unsupported platform".into()))
    }

    pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
        Err(FileClipboardError::Backend("unsupported platform".into()))
    }
}
