//! Reliable data-plane side-channel for Mousehole / Mousehole.
//!
//! The input plane (mouse/keyboard) is latency-sensitive and uses UDP + DTLS.
//! Clipboard contents — and, in a later phase, file transfers — instead need
//! reliable, ordered delivery, so they travel over a separate TCP + TLS channel
//! ([`channel`]) that reuses the same self-signed certificate and SHA-256
//! fingerprint authorization as the input plane.
//!
//! [`ShareManager`] is the entry point: the service constructs one, feeds it
//! peer addresses via [`ShareManager::ensure_peer`], and drains
//! [`ShareEvent`]s from its event loop.

pub mod channel;
pub mod clipboard;
pub mod clipboard_files;
pub mod manager;
pub mod protocol;
pub mod shelf;
pub mod transfer;

pub use clipboard::Image;
pub use manager::{ClipboardSyncMode, FileOfferExpiredReason, HeldOffer, ShareEvent, ShareManager};
pub use protocol::{DataMsg, EdgePosition, ShelfContent};
pub use shelf::{Shelf, ShelfEntry};
