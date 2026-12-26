//! How a frontend (the window or the command line) talks to the Mousehole daemon.
//!
//! The daemon owns an [`AsyncFrontendListener`]. Frontends connect with [`connect`] or
//! [`connect_async`], send [`FrontendRequest`]s and receive [`FrontendEvent`]s, each encoded as
//! one line of JSON. The channel is a Unix socket, or loopback TCP on Windows.
//!
//! The crate also holds what both frontends need to behave alike: the [`firewall`] setup
//! commands and the [pairing code](sas).

pub mod arrangement;
mod client;
mod connect;
mod connect_async;
mod error;
mod fingerprint;
pub mod firewall;
pub mod keyboard;
mod listen;
mod messages;
mod paths;
pub mod sas;
mod shortcuts;

pub use arrangement::Slot;
pub use arrangement::SlotParseError;
pub use client::{
    ClientConfig, ClientHandle, ClientState, DEFAULT_POINTER_SPEED, POINTER_SPEED_RANGE, Position,
    PositionParseError,
};
pub use connect::{FrontendEventReader, FrontendRequestWriter, connect, is_service_running};
pub use connect_async::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async};
pub use error::{ConnectionError, IpcError, IpcListenerCreationError};
pub use fingerprint::parse_fingerprint;
pub use input_event::shortcut::{Shortcut, ShortcutError};
pub use listen::AsyncFrontendListener;
pub use messages::{
    DeviceLostReason, FileOffer, FileOfferExpiredReason, FrontendEvent, FrontendRequest, ShelfItem,
    Status,
};
#[cfg(unix)]
pub use paths::default_socket_path;
pub use paths::{SocketPathError, config_base_dir, config_dir};
pub use shortcuts::{ShortcutScheme, ShortcutSettings, SystemLock};

/// The port Mousehole uses unless configured otherwise: UDP for keyboard and mouse, TCP for the
/// clipboard and files.
pub const DEFAULT_PORT: u16 = 4242;
