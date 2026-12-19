//! File transfer.
//!
//! Files sent together form a batch. The sender announces names and sizes in a
//! [`FileOffer`](crate::protocol::DataMsg::FileOffer), streams the contents in order, and finishes
//! with the SHA-256 of each file. The receiver writes to temporary names and only renames them
//! once every size and hash matches, so an incomplete file never appears under its real name.
//!
//! - [`send`] reads and streams files
//! - [`batch`] writes one received batch to disk
//! - [`receive`] tracks the batches being received and those waiting for the user to accept them

mod batch;
pub mod receive;
pub mod send;

use std::path::PathBuf;

/// Directory for received files: `Mousehole` in the user's download directory.
pub fn received_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("Mousehole")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}
