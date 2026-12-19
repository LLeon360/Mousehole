use std::{
    collections::{HashMap, HashSet},
    env::VarError,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    str::FromStr,
};
use thiserror::Error;

#[cfg(unix)]
use std::{env, path::Path};

use serde::{Deserialize, Serialize};

mod connect;
mod connect_async;
pub mod firewall;
mod listen;
pub mod sas;

pub use connect::{FrontendEventReader, FrontendRequestWriter, connect, try_connect};
pub use connect_async::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async};
pub use listen::AsyncFrontendListener;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(transparent)]
    SocketPath(#[from] SocketPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("connection timed out")]
    Timeout,
}

#[derive(Debug, Error)]
pub enum IpcListenerCreationError {
    #[error("could not determine socket-path: `{0}`")]
    SocketPath(#[from] SocketPathError),
    #[error("service already running!")]
    AlreadyRunning,
    #[error("failed to bind lan-mouse socket: `{0}`")]
    Bind(io::Error),
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error occured: `{0}`")]
    Io(#[from] io::Error),
    #[error("invalid json: `{0}`")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Listen(#[from] IpcListenerCreationError),
}

pub const DEFAULT_PORT: u16 = 4242;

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
#[error("not a valid position: {pos}")]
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
        write!(
            f,
            "{}",
            match self {
                Position::Left => "left",
                Position::Right => "right",
                Position::Top => "top",
                Position::Bottom => "bottom",
            }
        )
    }
}

impl TryFrom<&str> for Position {
    type Error = ();

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "left" => Ok(Position::Left),
            "right" => Ok(Position::Right),
            "top" => Ok(Position::Top),
            "bottom" => Ok(Position::Bottom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// hostname of this client
    pub hostname: Option<String>,
    /// fix ips, determined by the user
    pub fix_ips: Vec<IpAddr>,
    /// both active_addr and addrs can be None / empty so port needs to be stored seperately
    pub port: u16,
    /// position of a client on screen
    pub pos: Position,
    /// enter hook
    pub cmd: Option<String>,
    /// leave hook
    pub leave_cmd: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            cmd: None,
            leave_cmd: None,
        }
    }
}

pub type ClientHandle = u64;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// tracks whether or not the client is available for emulation
    pub alive: bool,
    /// ips from dns
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// client has pressed keys
    pub has_pressed_keys: bool,
    /// dns resolving in progress
    pub resolving: bool,
    /// whether a live reliable data-plane connection (clipboard / files, TCP)
    /// currently exists to this client. Drives the connection indicator:
    /// unlike `active`/`ips` (mere configuration), this reflects actual
    /// reachability, so the status can no longer stay "green" after the peer
    /// dies. `serde(default)` so a frontend can still decode state from a
    /// daemon predating this field (defaults to "not connected").
    #[serde(default)]
    pub data_connected: bool,
    /// Peer's build short commit hash from the [`Hello`] proto
    /// event. `None` means we haven't received a Hello yet — either
    /// the connection is fresh, or the peer is on an older build
    /// that predates the Hello event. The frontend uses this to
    /// soft-warn on version mismatch.
    pub peer_commit: Option<[u8; 8]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    /// a client was created
    Created(ClientHandle, ClientConfig, ClientState),
    /// no such client
    NoSuchClient(ClientHandle),
    /// state changed
    State(ClientHandle, ClientConfig, ClientState),
    /// the client was deleted
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    /// an error occured
    Error(String),
    /// capture status
    CaptureStatus(Status),
    /// emulation status
    EmulationStatus(Status),
    /// authorized public key fingerprints have been updated
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// new device connected
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// incoming device entered the screen
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// incoming disconnected
    IncomingDisconnected(SocketAddr),
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt { fingerprint: String },
    /// a batch of files was received from a peer and written to these paths
    IncomingFiles(Vec<PathBuf>),
    /// in `accept_files = prompt` mode: a fully-received batch is held pending
    /// the user's decision. The frontend should prompt and answer with
    /// [`FrontendRequest::RespondToFileOffer`]. `fingerprint` identifies the
    /// sending peer; `files`/`total_bytes` summarize what is on offer.
    IncomingFilesPending {
        fingerprint: String,
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    },
    /// an outbound batch finished streaming to peers (`count` files)
    FilesSent { count: usize },
    /// an outbound batch failed to stream
    FilesSendFailed(String),
    /// whether edge switching is currently enabled (`false` = suspended)
    SwitchingEnabled(bool),
    /// a peer was discovered on the local network via mDNS
    DiscoveredPeer {
        /// human-readable label (the peer's advertised name / hostname)
        name: String,
        /// the peer's SHA-256 certificate fingerprint (its stable identity)
        fingerprint: String,
        /// addresses the peer advertised
        addrs: Vec<IpAddr>,
        /// the port the peer listens on (input + data plane share it)
        port: u16,
    },
    /// a previously-discovered peer's mDNS advertisement expired
    DiscoveredPeerLost { fingerprint: String },
    /// the active (controlled) device became unavailable and capture was
    /// released automatically (peer disconnected or can no longer emulate
    /// input) — surfaced as a desktop notification so the user learns why
    /// control snapped back to the local machine.
    ActiveDeviceLost {
        client: String,
        reason: DeviceLostReason,
    },
    /// echo of a [`FrontendRequest::Ping`] carrying the same nonce. Broadcast
    /// to every frontend (like all events), so a client must match on its own
    /// nonce; used by the CLI to prove a prior request was read by the daemon
    /// before exiting.
    Pong(u64),
    /// the clipboard shelf changed; carries the current entries, newest first
    ShelfUpdated(Vec<ShelfItem>),
    /// control (pointer/keyboard) crossed to a remote client, or returned home.
    /// `active_client` is `Some(handle)` while control is on that client and
    /// `None` once it has returned to this machine, so the frontend can show a
    /// "control is remote" indicator. `release_bind` is a human-readable
    /// description of the shortcut that returns control (populated only while
    /// control is remote) so the indicator can name it. Emitted only when the
    /// `show_control_indicator` setting is enabled.
    ControlStatus {
        active_client: Option<ClientHandle>,
        release_bind: Option<String>,
    },
    /// snapshot of the file offers currently held awaiting a decision
    /// (`accept_files = prompt`), in reply to [`FrontendRequest::ListFileOffers`].
    /// Unlike [`FrontendEvent::IncomingFilesPending`] (which asks a frontend to
    /// *prompt*), this is a passive listing a headless responder can enumerate;
    /// prompting frontends (GTK) ignore it, so listing never spawns a duplicate
    /// prompt.
    FileOffers(Vec<FileOffer>),
    /// a held file offer (`accept_files = prompt`) can no longer be answered —
    /// it was auto-declined at `HELD_BATCH_TTL` or dropped because the sending
    /// peer disconnected. Lets a prompting frontend (GTK) dismiss the stale
    /// accept toast it raised from [`FrontendEvent::IncomingFilesPending`] and
    /// tell the user why, instead of leaving a `timeout(0)` toast lingering
    /// forever. `fingerprint`/`batch` match the pending prompt; `reason`
    /// distinguishes the two cleanup paths for the user-facing wording. A
    /// frontend that already answered the offer has nothing to dismiss (no-op).
    FileOfferExpired {
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    },
}

/// Why a held file offer became unanswerable (see
/// [`FrontendEvent::FileOfferExpired`]), used to phrase the frontend's
/// dismissal message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOfferExpiredReason {
    /// the user never answered within `HELD_BATCH_TTL`, so the batch was
    /// auto-declined and removed from disk
    TimedOut,
    /// the sending peer disconnected (or was torn down), so the offer can no
    /// longer be usefully accepted
    PeerDisconnected,
}

/// One file offer held pending the user's accept/decline decision
/// (`accept_files = prompt`). Identifies the offer by the sending peer's
/// `fingerprint` and the `batch` id so a responder can answer it via
/// [`FrontendRequest::RespondToFileOffer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOffer {
    /// SHA-256 certificate fingerprint of the sending peer
    pub fingerprint: String,
    /// per-peer batch id identifying this offer
    pub batch: u64,
    /// the (sanitized) names of the files on offer
    pub files: Vec<String>,
    /// total declared size of the batch, in bytes
    pub total_bytes: u64,
}

/// Why an active (controlled) device was lost, triggering an automatic
/// capture release. Used to phrase the user-facing notification.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum DeviceLostReason {
    /// the peer reported (via the Ping/Pong heartbeat) that it can no longer
    /// inject input — e.g. missing/revoked Accessibility / Input Monitoring
    /// permission on macOS
    EmulationUnavailable,
    /// an established connection to the peer dropped or timed out
    Disconnected,
    /// the peer could not be reached at all (e.g. offline / wrong address)
    /// before a session was established
    Unreachable,
}

/// Frontend-facing description of one clipboard-shelf entry. The raw image
/// bytes are never sent to frontends — only a short preview and a kind tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelfItem {
    /// stable, daemon-local id used to address the entry (apply/remove/pin)
    pub id: u64,
    /// `"text"` or `"image"`
    pub kind: String,
    /// short, one-line preview for display
    pub preview: String,
    /// whether the entry is pinned (protected from capacity eviction)
    pub pinned: bool,
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// activate/deactivate client
    Activate(ClientHandle, bool),
    /// add a new client
    Create,
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// remove a client
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    /// resolve dns
    ResolveDns(ClientHandle),
    /// update hostname
    UpdateHostname(ClientHandle, Option<String>),
    /// update port
    UpdatePort(ClientHandle, u16),
    /// update position
    UpdatePosition(ClientHandle, Position),
    /// update fix-ips
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    /// request reenabling input capture
    EnableCapture,
    /// request reenabling input emulation
    EnableEmulation,
    /// synchronize all state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the hook command
    UpdateEnterHook(u64, Option<String>),
    /// change the leave hook command
    UpdateLeaveHook(u64, Option<String>),
    /// save config file
    SaveConfiguration,
    /// send the given files to every connected peer over the data plane
    SendFiles(Vec<PathBuf>),
    /// send the given files only to the given client over the data plane
    SendFilesTo(ClientHandle, Vec<PathBuf>),
    /// enable/disable edge switching (suspend = `false`). While suspended the
    /// local screen edges no longer capture input, so the machine behaves as a
    /// standalone box — useful for full-screen apps/games. Re-enabling restores the configured edge barriers.
    SetSwitchingEnabled(bool),
    /// answer a held incoming file offer (see
    /// [`FrontendEvent::IncomingFilesPending`]): `accept = true` publishes the
    /// batch, `false` discards it (nothing is left on disk).
    RespondToFileOffer {
        fingerprint: String,
        batch: u64,
        accept: bool,
    },
    /// lock every connected machine (and the local one) at once. Broadcasts a lock request over the data plane.
    LockAll,
    /// read the files currently on the OS clipboard and send them to every
    /// connected peer over the data plane ("copy files to send")
    SendClipboardFiles,
    /// read the files currently on the OS clipboard and send them only to the
    /// given client over the data plane
    SendClipboardFilesTo(ClientHandle),
    /// enable (`true`) or disable (`false`) automatic outbound clipboard sync;
    /// when disabled, the clipboard is only sent on an explicit `SyncClipboard`
    SetClipboardAutoSync(bool),
    /// broadcast the current clipboard contents to peers now (on-demand sync)
    SyncClipboard,
    /// liveness/round-trip probe: the daemon replies with a
    /// [`FrontendEvent::Pong`] echoing this nonce. Because the daemon reads a
    /// connection's request stream strictly in order, observing the matching
    /// `Pong` proves every earlier request on that connection was already read
    /// — a delivery guarantee robust to the broadcast event model.
    Ping(u64),
    /// push the current local clipboard contents onto the shared shelf
    ShelfPush,
    /// place the shelf entry with this id onto the local clipboard
    ShelfApply(u64),
    /// remove the shelf entry with this id
    ShelfRemove(u64),
    /// pin/unpin the shelf entry with this id (protect from eviction)
    ShelfPin(u64, bool),
    /// clear all non-pinned shelf entries
    ShelfClear,
    /// add a peer discovered via mDNS: authorize its fingerprint and create a
    /// client pre-filled with its name/addresses/port in one step
    AddDiscovered {
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    },
    /// request a snapshot of the file offers currently held awaiting a decision
    /// (`accept_files = prompt`); the daemon replies with
    /// [`FrontendEvent::FileOffers`]. Lets a headless responder (the CLI) list
    /// pending offers so it can answer them.
    ListFileOffers,
    /// Begin SAS pairing with a discovered peer: fire a one-shot dial at
    /// the peer's advertised address(es) so its input-plane listener surfaces
    /// *our* real certificate fingerprint via a `ConnectionAttempt`, letting it
    /// display the matching pairing code. This authorizes nothing on its own —
    /// the frontend shows the SAS code and only sends `AddDiscovered` once the
    /// user has confirmed the code matches (fail-closed).
    InitiatePairing {
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    },
    /// place already-received files back onto the OS clipboard so they can be
    /// pasted as files in the native file manager (the per-row Copy action of
    /// the received-files tray). Reuses the same clipboard path as the
    /// on-completion "paste as files" write.
    CopyFilesToClipboard(Vec<PathBuf>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Disabled,
    Enabled,
}

impl From<Status> for bool {
    fn from(status: Status) -> Self {
        match status {
            Status::Enabled => true,
            Status::Disabled => false,
        }
    }
}

#[cfg(unix)]
const LAN_MOUSE_SOCKET_NAME: &str = "lan-mouse-socket.sock";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let xdg_runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(Path::new(xdg_runtime_dir.as_str()).join(LAN_MOUSE_SOCKET_NAME))
}

#[cfg(all(unix, target_os = "macos"))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(Path::new(home.as_str())
        .join("Library")
        .join("Caches")
        .join(LAN_MOUSE_SOCKET_NAME))
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(unix)]
pub fn is_service_running() -> bool {
    let Ok(socket_path) = default_socket_path() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(windows)]
pub fn is_service_running() -> bool {
    std::net::TcpStream::connect("127.0.0.1:5252").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The IPC channel is newline-delimited JSON (serde, externally tagged by
    /// variant *name* — see `connect.rs`/`listen.rs`). Unlike the bincode data
    /// plane, reordering variants is therefore harmless, but *renaming* one (or
    /// changing its shape) silently breaks a skewed-version CLI/daemon. Pin the
    /// on-the-wire JSON of the shelf requests so an accidental rename or arity
    /// change fails loudly here.
    #[test]
    fn shelf_frontend_request_json_shape_is_stable() {
        let cases = [
            (FrontendRequest::ShelfPush, r#""ShelfPush""#),
            (FrontendRequest::ShelfApply(7), r#"{"ShelfApply":7}"#),
            (FrontendRequest::ShelfRemove(7), r#"{"ShelfRemove":7}"#),
            (
                FrontendRequest::ShelfPin(7, true),
                r#"{"ShelfPin":[7,true]}"#,
            ),
            (FrontendRequest::ShelfClear, r#""ShelfClear""#),
            (FrontendRequest::LockAll, r#""LockAll""#),
            (
                FrontendRequest::SetClipboardAutoSync(true),
                r#"{"SetClipboardAutoSync":true}"#,
            ),
            (FrontendRequest::SyncClipboard, r#""SyncClipboard""#),
            (FrontendRequest::Ping(42), r#"{"Ping":42}"#),
            (
                FrontendRequest::SetSwitchingEnabled(false),
                r#"{"SetSwitchingEnabled":false}"#,
            ),
        ];
        for (req, json) in cases {
            assert_eq!(
                serde_json::to_string(&req).unwrap(),
                json,
                "encoding of {req:?}"
            );
            let back: FrontendRequest = serde_json::from_str(json).unwrap();
            assert_eq!(back, req, "round-trip of {json}");
        }
    }

    /// The accept-files prompt round-trips a held offer over IPC: the
    /// daemon emits `IncomingFilesPending` and the frontend answers with
    /// `RespondToFileOffer`. A rename or field change to either would silently
    /// break a skewed CLI/daemon (the offer would never be answered), so pin
    /// both wire shapes here.
    #[test]
    fn file_offer_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&FrontendRequest::RespondToFileOffer {
                fingerprint: "ab:cd".into(),
                batch: 7,
                accept: true,
            })
            .unwrap(),
            r#"{"RespondToFileOffer":{"fingerprint":"ab:cd","batch":7,"accept":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&FrontendEvent::IncomingFilesPending {
                fingerprint: "ab:cd".into(),
                batch: 7,
                files: vec!["a.txt".into()],
                total_bytes: 42,
            })
            .unwrap(),
            r#"{"IncomingFilesPending":{"fingerprint":"ab:cd","batch":7,"files":["a.txt"],"total_bytes":42}}"#
        );
        assert_eq!(
            serde_json::from_str::<FrontendRequest>(
                r#"{"RespondToFileOffer":{"fingerprint":"ab:cd","batch":7,"accept":false}}"#
            )
            .unwrap(),
            FrontendRequest::RespondToFileOffer {
                fingerprint: "ab:cd".into(),
                batch: 7,
                accept: false,
            }
        );
    }

    /// The headless accept-files responder lists held offers via
    /// `ListFileOffers` → `FileOffers`. Pin both wire shapes (and the nested
    /// `FileOffer`) so a rename or arity change that would break a skewed
    /// CLI/daemon fails loudly here.
    #[test]
    fn list_file_offers_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&FrontendRequest::ListFileOffers).unwrap(),
            r#""ListFileOffers""#
        );
        assert_eq!(
            serde_json::to_string(&FrontendEvent::FileOffers(vec![FileOffer {
                fingerprint: "ab:cd".into(),
                batch: 7,
                files: vec!["a.txt".into()],
                total_bytes: 42,
            }]))
            .unwrap(),
            r#"{"FileOffers":[{"fingerprint":"ab:cd","batch":7,"files":["a.txt"],"total_bytes":42}]}"#
        );
        assert_eq!(
            serde_json::from_str::<FrontendRequest>(r#""ListFileOffers""#).unwrap(),
            FrontendRequest::ListFileOffers
        );
    }

    /// The stale-prompt dismissal sends `FileOfferExpired` when a held
    /// offer is auto-declined (TTL) or dropped (peer gone); the GTK frontend
    /// matches it against the pending prompt by `fingerprint`/`batch`. A rename
    /// or field change would silently strand the `timeout(0)` toast, so pin the
    /// wire shape (including the `reason` enum encoding) here.
    #[test]
    fn file_offer_expired_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&FrontendEvent::FileOfferExpired {
                fingerprint: "ab:cd".into(),
                batch: 7,
                reason: FileOfferExpiredReason::TimedOut,
            })
            .unwrap(),
            r#"{"FileOfferExpired":{"fingerprint":"ab:cd","batch":7,"reason":"TimedOut"}}"#
        );
        // `FrontendEvent` isn't `PartialEq`, so assert on the decoded fields.
        let decoded: FrontendEvent = serde_json::from_str(
            r#"{"FileOfferExpired":{"fingerprint":"ab:cd","batch":7,"reason":"PeerDisconnected"}}"#,
        )
        .unwrap();
        match decoded {
            FrontendEvent::FileOfferExpired {
                fingerprint,
                batch,
                reason,
            } => {
                assert_eq!(fingerprint, "ab:cd");
                assert_eq!(batch, 7);
                assert_eq!(reason, FileOfferExpiredReason::PeerDisconnected);
            }
            other => panic!("decoded wrong variant: {other:?}"),
        }
    }

    /// Same rationale as the shelf test: pin the on-the-wire JSON of the
    /// copy-files-to-send requests so an accidental rename/arity change of these
    /// IPC variants fails loudly rather than silently breaking a skewed CLI/daemon.
    #[test]
    fn send_clipboard_files_request_json_shape_is_stable() {
        let cases = [
            (
                FrontendRequest::SendClipboardFiles,
                r#""SendClipboardFiles""#,
            ),
            (
                FrontendRequest::SendClipboardFilesTo(7),
                r#"{"SendClipboardFilesTo":7}"#,
            ),
            (
                FrontendRequest::CopyFilesToClipboard(vec![PathBuf::from("/tmp/a.txt")]),
                r#"{"CopyFilesToClipboard":["/tmp/a.txt"]}"#,
            ),
        ];
        for (req, json) in cases {
            assert_eq!(
                serde_json::to_string(&req).unwrap(),
                json,
                "encoding of {req:?}"
            );
            let back: FrontendRequest = serde_json::from_str(json).unwrap();
            assert_eq!(back, req, "round-trip of {json}");
        }
    }

    /// The CLI's delivery guarantee hinges on the daemon echoing the exact
    /// `Pong(nonce)` for a `Ping(nonce)`. Pin both shapes so a rename or arity
    /// change that would break a skewed CLI/daemon fails loudly here.
    #[test]
    fn ping_pong_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&FrontendRequest::Ping(42)).unwrap(),
            r#"{"Ping":42}"#
        );
        assert_eq!(
            serde_json::to_string(&FrontendEvent::Pong(42)).unwrap(),
            r#"{"Pong":42}"#
        );
        assert_eq!(
            serde_json::from_str::<FrontendRequest>(r#"{"Ping":42}"#).unwrap(),
            FrontendRequest::Ping(42)
        );
        assert!(matches!(
            serde_json::from_str::<FrontendEvent>(r#"{"Pong":42}"#).unwrap(),
            FrontendEvent::Pong(42)
        ));
    }

    /// Suspend/resume drives the daemon via `SetSwitchingEnabled` and
    /// reflects state to frontends via the `SwitchingEnabled` event. Pin both
    /// shapes so a rename or arity change that would desync a skewed
    /// CLI/daemon fails loudly here.
    #[test]
    fn switching_enabled_json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&FrontendRequest::SetSwitchingEnabled(true)).unwrap(),
            r#"{"SetSwitchingEnabled":true}"#
        );
        assert_eq!(
            serde_json::to_string(&FrontendEvent::SwitchingEnabled(false)).unwrap(),
            r#"{"SwitchingEnabled":false}"#
        );
        assert_eq!(
            serde_json::from_str::<FrontendRequest>(r#"{"SetSwitchingEnabled":true}"#).unwrap(),
            FrontendRequest::SetSwitchingEnabled(true)
        );
        assert!(matches!(
            serde_json::from_str::<FrontendEvent>(r#"{"SwitchingEnabled":false}"#).unwrap(),
            FrontendEvent::SwitchingEnabled(false)
        ));
    }

    #[test]
    fn shelf_updated_event_round_trips() {
        let ev = FrontendEvent::ShelfUpdated(vec![ShelfItem {
            id: 3,
            kind: "text".into(),
            preview: "hello".into(),
            pinned: true,
        }]);
        let json = serde_json::to_string(&ev).unwrap();
        assert!(
            json.starts_with(r#"{"ShelfUpdated":"#),
            "tagged by variant name: {json}"
        );
        match serde_json::from_str::<FrontendEvent>(&json).unwrap() {
            FrontendEvent::ShelfUpdated(items) => {
                assert_eq!(
                    items,
                    vec![ShelfItem {
                        id: 3,
                        kind: "text".into(),
                        preview: "hello".into(),
                        pinned: true,
                    }]
                );
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The control-location indicator is driven entirely by this event,
    /// so pin its JSON shape: both the "control is remote" and "control
    /// returned" forms must round-trip so a skewed frontend/daemon can't
    /// mis-parse it (leaving a stale indicator up).
    #[test]
    fn control_status_event_shape_is_stable() {
        let remote = FrontendEvent::ControlStatus {
            active_client: Some(5),
            release_bind: Some("LeftCtrl+LeftAlt".into()),
        };
        assert_eq!(
            serde_json::to_string(&remote).unwrap(),
            r#"{"ControlStatus":{"active_client":5,"release_bind":"LeftCtrl+LeftAlt"}}"#
        );
        let home = FrontendEvent::ControlStatus {
            active_client: None,
            release_bind: None,
        };
        assert_eq!(
            serde_json::to_string(&home).unwrap(),
            r#"{"ControlStatus":{"active_client":null,"release_bind":null}}"#
        );
        // round-trip both forms back into the correct variant/fields
        match serde_json::from_str::<FrontendEvent>(&serde_json::to_string(&remote).unwrap())
            .unwrap()
        {
            FrontendEvent::ControlStatus {
                active_client,
                release_bind,
            } => {
                assert_eq!(active_client, Some(5));
                assert_eq!(release_bind.as_deref(), Some("LeftCtrl+LeftAlt"));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        match serde_json::from_str::<FrontendEvent>(&serde_json::to_string(&home).unwrap()).unwrap()
        {
            FrontendEvent::ControlStatus {
                active_client,
                release_bind,
            } => {
                assert_eq!(active_client, None);
                assert_eq!(release_bind, None);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
