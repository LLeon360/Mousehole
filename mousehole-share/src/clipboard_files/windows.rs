//! File lists on the Windows clipboard, in the `CF_HDROP` format.

use std::path::PathBuf;

use super::FileClipboardError;

pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    let list: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    // The `set_clipboard` helper cannot be used, because `FileList` implements its setter for the
    // unsized `[T]`.
    let _clip = clipboard_win::Clipboard::new_attempts(10)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    clipboard_win::raw::empty().map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    clipboard_win::raw::set_file_list(&list)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    log::debug!("placed {} file(s) on clipboard via CF_HDROP", paths.len());
    Ok(())
}

pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    let _clip = clipboard_win::Clipboard::new_attempts(10)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    clipboard_win::raw::get_file_list_path(&mut paths)
        .map_err(|e| FileClipboardError::Backend(e.to_string()))?;
    Ok(paths)
}
