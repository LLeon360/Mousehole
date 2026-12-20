//! What the daemon knows about each remote computer ("client").

use std::{
    collections::HashSet,
    fmt::Display,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::DEFAULT_PORT;

/// Identifies a client for as long as the daemon runs.
pub type ClientHandle = u64;

/// The edge of this computer's screen behind which a client sits.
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
#[error("not a valid position: {pos} (expected left, right, top or bottom)")]
pub struct PositionParseError {
    pos: String,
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

/// The settings of a client, as saved in the configuration file.
#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    pub hostname: Option<String>,
    /// addresses entered by the user, used in addition to those found through DNS
    pub fix_ips: Vec<IpAddr>,
    /// port that Mousehole uses on the client
    pub port: u16,
    /// position of the client relative to this computer's screen
    pub pos: Position,
    /// When the user last chose `pos`, in milliseconds since the Unix epoch, or 0 if never.
    /// Two computers that disagree on their layout keep the newer choice.
    pub pos_changed_at: u64,
    /// shell command to run when the pointer enters the client
    pub cmd: Option<String>,
    /// shell command to run when the pointer leaves the client
    pub leave_cmd: Option<String>,
    /// SHA-256 fingerprint of the certificate this client must have. Known if the client was
    /// added by pairing. Without it, any authorized computer at its addresses is accepted.
    pub fingerprint: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            pos_changed_at: 0,
            cmd: None,
            leave_cmd: None,
            fingerprint: None,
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
}
