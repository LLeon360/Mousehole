//! What the daemon knows about each remote computer ("client").

use std::{
    collections::HashSet,
    fmt::Display,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use input_event::shortcut::Shortcut;

use crate::{DEFAULT_PORT, Slot};

/// Identifies a client for as long as the daemon runs.
pub type ClientHandle = u64;

/// An edge of a screen.
#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Position::Right,
            Position::Right => Position::Left,
            Position::Top => Position::Bottom,
            Position::Bottom => Position::Top,
        }
    }
}

#[derive(Debug, Error)]
#[error("not a valid position: {pos} (expected left, right, top, bottom or x,y)")]
pub struct PositionParseError {
    pos: String,
}

impl PositionParseError {
    pub(crate) fn new(pos: &str) -> Self {
        Self { pos: pos.into() }
    }
}

impl FromStr for Position {
    type Err = PositionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            _ => Err(PositionParseError { pos: s.into() }),
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        })
    }
}

/// Each computer has one pointer speed, in percent, and every computer that knows it has the same
/// number for it. Movement sent from A to B is multiplied by the speed of B and divided by that of
/// A, so the way back undoes the way there, and any pair out of several computers fits together.
pub const DEFAULT_POINTER_SPEED: u16 = 100;
/// The slowest and the fastest pointer speed that can be chosen.
pub const POINTER_SPEED_RANGE: std::ops::RangeInclusive<u16> = 10..=1000;

/// The settings of a client, as saved in the configuration file.
#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    pub hostname: Option<String>,
    /// addresses entered by the user, used in addition to those found through DNS
    pub fix_ips: Vec<IpAddr>,
    /// port that Mousehole uses on the client
    pub port: u16,
    /// where the client is relative to this computer
    pub slot: Slot,
    /// When the user last chose `slot`, in milliseconds since the Unix epoch, or 0 if never.
    /// Two computers that disagree on their layout keep the newer choice.
    pub pos_changed_at: u64,
    /// The pointer speed of the client in percent, see [`DEFAULT_POINTER_SPEED`].
    pub pointer_speed: u16,
    /// When the user last chose `pointer_speed`, like `pos_changed_at`. The newer choice wins.
    pub pointer_speed_changed_at: u64,
    /// shell command to run when the pointer enters the client
    pub cmd: Option<String>,
    /// shell command to run when the pointer leaves the client
    pub leave_cmd: Option<String>,
    /// SHA-256 fingerprint of the certificate this client must have. Known if the client was
    /// added by pairing. Without it, any authorized computer at its addresses is accepted.
    pub fingerprint: Option<String>,
    /// Moves control to the client, wherever it is in the layout. `None` if there is none.
    pub shortcut: Option<Shortcut>,
    /// When it was chosen, on this or another computer, like
    /// [`ClientConfig::pointer_speed_changed_at`].
    pub shortcut_changed_at: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            slot: Slot::adjacent(Position::default()),
            pos_changed_at: 0,
            pointer_speed: DEFAULT_POINTER_SPEED,
            pointer_speed_changed_at: 0,
            cmd: None,
            leave_cmd: None,
            fingerprint: None,
            shortcut: None,
            shortcut_changed_at: 0,
        }
    }
}

/// What the daemon currently observes about a client.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// whether the client can replay input; `None` until it has answered on the open connection
    pub alive: Option<bool>,
    /// Whether the client is in game mode, which is then why `alive` is false.
    pub game_mode: bool,
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// dns resolving in progress
    pub resolving: bool,
    /// Whether the TCP connection for the clipboard and files is up. This is what tells a user
    /// that the client can be reached; `active` and `ips` only describe its configuration.
    pub data_connected: bool,
    /// Short commit hash of the build the client runs, used to warn when the two computers run
    /// different versions. `None` until the client has reported it.
    pub peer_commit: Option<[u8; 8]>,
    /// The `pointer_speed` with which the pointer should move as far on the screen of the client
    /// as on this one. Only offered to the user, never applied without being asked. `None` if
    /// it cannot be estimated.
    pub suggested_pointer_speed: Option<u16>,
}
