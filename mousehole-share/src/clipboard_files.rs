//! Lists of files on the OS clipboard, as used by file managers for copy and paste.
//!
//! Only paths are exchanged with the clipboard, never file contents. The calls can block.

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
    #[error("no usable file paths")]
    Empty,
    #[error("clipboard error: {0}")]
    Backend(String),
}

/// Put `paths` on the clipboard.
pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    if paths.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    platform::set_files(paths)
}

/// The files on the clipboard. Directories and files that no longer exist are left out.
pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    let mut paths = platform::get_files()?;
    paths.retain(|path| path.is_file());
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
