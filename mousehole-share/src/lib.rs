//! Clipboard sync and file transfer between computers.
//!
//! Mouse and keyboard events need low latency and travel over UDP with DTLS. Clipboard contents
//! and files need reliable, ordered delivery, so this crate carries them over TCP with TLS, on
//! the same port number and with the same certificates. This connection is called the data plane.
//!
//! [`ShareManager`] is the entry point. The service creates one, tells it which addresses to stay
//! connected to with [`ShareManager::ensure_peer`], and reads [`ShareEvent`]s in its event loop.
//!
//! Inside the crate:
//! - `manager`: the handle and its events; `data_plane`: the task behind it, which owns all state
//! - `channel`: TLS connections; `connect`: listening and dialing; `peers`: the live connections
//! - `protocol`: the messages and how they are framed
//! - `clipboard_sync`: which clipboard changes to send, on top of `clipboard`
//! - `shelf`: the list of clipboard items the user pushed
//! - `transfer`: sending files, writing received ones, and offers waiting for an answer
//! - `clipboard_files`: lists of files on the OS clipboard, for copy and paste in a file manager

pub mod channel;
mod clipboard;
mod clipboard_files;
mod clipboard_sync;
mod connect;
mod data_plane;
mod manager;
mod peers;
pub mod protocol;
mod shelf;
#[cfg(test)]
mod testing;
mod transfer;

pub use clipboard_sync::ClipboardSyncMode;
pub use manager::{FileOfferExpiredReason, HeldOffer, ShareEvent, ShareManager, ShelfItemInfo};
pub use protocol::{DataMsg, EdgePosition, PointerScale};
