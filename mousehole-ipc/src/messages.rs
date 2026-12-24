//! The messages exchanged between the daemon and its frontends.
//!
//! Each message is one line of JSON, tagged with the name of its variant. The daemon sends every
//! event to every connected frontend, so an event that answers one frontend's request also
//! reaches the others. A frontend that connects first receives the daemon's whole current state.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use input_event::shortcut::Shortcut;

use crate::{
    ClientConfig, ClientHandle, ClientState, Position, ShortcutSettings, Slot,
    keyboard::KeyboardSettings,
};

/// Sent by the daemon to its frontends.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    Created(ClientHandle, ClientConfig, ClientState),
    NoSuchClient(ClientHandle),
    /// the settings or the state of a client changed
    State(ClientHandle, ClientConfig, ClientState),
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// The computer from [`FrontendRequest::InitiatePairing`] did not answer, so it does not show
    /// its side of the pairing.
    PairingUnanswered {
        fingerprint: String,
    },
    /// Why no other computer can connect to this one, for example because another program uses
    /// the port. `None` if they can. [`FrontendRequest::ChangePort`] tries again, also with the
    /// same port.
    ListenProblem(Option<String>),
    /// Why the settings in `config.toml` are not in use or cannot be saved. `None` if all is well.
    ConfigProblem(Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    CaptureStatus(Status),
    EmulationStatus(Status),
    /// the authorized certificates have been updated (fingerprint to description)
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// an authorized computer connected to this one
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// the pointer of another computer entered this one
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// a computer that was connected to this one disconnected
    IncomingDisconnected(SocketAddr),
    /// A computer whose certificate is not authorized tried to connect to this one.
    ConnectionAttempt {
        fingerprint: String,
    },
    /// files were received from a peer and written to these paths
    IncomingFiles(Vec<PathBuf>),
    /// Files from the peer with this fingerprint could not be received, and none of them were
    /// kept. The peer does not learn about it.
    FilesReceiveFailed {
        fingerprint: String,
        reason: String,
    },
    /// Files were received and are held until the user accepts or declines them
    /// (`accept_files = "prompt"`). Answered with [`FrontendRequest::RespondToFileOffer`].
    IncomingFilesPending {
        fingerprint: String,
        batch: u64,
        files: Vec<String>,
        total_bytes: u64,
    },
    /// Files were sent, which does not mean that the peer could save them. This does not say whose
    /// request it answers, so with several frontends sending at once it may belong to another one.
    FilesSent {
        count: usize,
        /// The chosen files that were left out, with the reasons. `None` if there are none.
        skipped: Option<String>,
    },
    /// Files could not be sent. See [`FrontendEvent::FilesSent`] about several frontends.
    FilesSendFailed(String),
    /// Whether the desk map is shared, and where this computer is on it. A computer is shown at
    /// its [`ClientConfig::slot`] plus `this_computer`, which is (0, 0) without a shared map.
    DeskMap {
        shared: bool,
        this_computer: Slot,
    },
    /// whether the pointer may cross to other computers (`false` while suspended)
    SwitchingEnabled(bool),
    /// the shortcuts that do not belong to a client, and which kind of shortcuts is in use
    Shortcuts(ShortcutSettings),
    /// how keys are changed on their way to computers of another kind
    Keyboard(KeyboardSettings),
    /// the pointer speed of this computer in percent, see [`crate::DEFAULT_POINTER_SPEED`]
    PointerSpeed(u16),
    /// a peer was discovered on the local network via mDNS
    DiscoveredPeer {
        /// the name the peer advertises
        name: String,
        /// SHA-256 fingerprint of the certificate the peer claims to have
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    },
    /// a discovered peer is no longer advertised
    DiscoveredPeerLost {
        fingerprint: String,
    },
    /// A client became unavailable while it was controlled, or the pointer could not cross to it.
    /// Control is on this computer.
    ActiveDeviceLost {
        client: String,
        reason: DeviceLostReason,
    },
    /// reply to [`FrontendRequest::Ping`] with the same number
    Pong(u64),
    /// the clipboard shelf changed; carries all entries, newest first
    ShelfUpdated(Vec<ShelfItem>),
    /// A request about the clipboard or the shelf could not be carried out. A full sentence for
    /// the user.
    ClipboardFailed(String),
    /// Control moved to a client, or back to this computer (`active_client` is `None`). If the
    /// `show_control_indicator` setting is off, `active_client` is always `None`.
    ControlStatus {
        active_client: Option<ClientHandle>,
        /// the shortcut that returns control, for display; `None` when control is here
        release_bind: Option<String>,
    },
    /// Reply to [`FrontendRequest::ListFileOffers`]: every offer still waiting for an answer.
    /// The user was already asked about these through [`FrontendEvent::IncomingFilesPending`], so
    /// a frontend should not ask again when it sees this.
    FileOffers(Vec<FileOffer>),
    /// A held file offer can no longer be answered, so a prompt for it should be closed.
    FileOfferExpired {
        fingerprint: String,
        batch: u64,
        reason: FileOfferExpiredReason,
    },
    /// We did not connect to a client because the machine answering at its
    /// address has a certificate the user has not authorized. Sent once per
    /// client and certificate, not on every attempt to cross to it.
    PeerNotAuthorized {
        /// the client's hostname, or its address if it has none
        name: String,
        fingerprint: String,
        addr: SocketAddr,
    },
}

/// Sent by a frontend to the daemon.
#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// activate a client, or deactivate it (`false`)
    Activate(ClientHandle, bool),
    Create,
    /// change the port that Mousehole listens on
    ChangePort(u16),
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    ResolveDns(ClientHandle),
    UpdateHostname(ClientHandle, Option<String>),
    UpdatePort(ClientHandle, u16),
    /// move a client to a slot relative to this computer, like [`ClientConfig::slot`]
    UpdatePosition(ClientHandle, Slot),
    /// move this computer on the shared desk map, to a place of the map
    PlaceThisComputer(Slot),
    /// Use one desk map on all computers, in which (0, 0) is the same computer from everywhere.
    SetSharedDeskMap(bool),
    /// change the pointer speed of a client, or of this computer (`None`), in percent
    SetPointerSpeed(Option<ClientHandle>, u16),
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    EnableCapture,
    EnableEmulation,
    /// ask for the whole current state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the command run when the pointer enters the client
    UpdateEnterHook(ClientHandle, Option<String>),
    /// change the command run when the pointer leaves the client
    UpdateLeaveHook(ClientHandle, Option<String>),
    SaveConfiguration,
    /// send files to every connected peer
    SendFiles(Vec<PathBuf>),
    /// send files to one client
    SendFilesTo(ClientHandle, Vec<PathBuf>),
    /// Allow control to move to other computers, or turn on game mode (`false`): the pointer
    /// stays here, and all shortcuts are left to the programs except for the one that ends
    /// game mode.
    SetSwitchingEnabled(bool),
    /// change the shortcuts that do not belong to a client
    SetShortcuts(ShortcutSettings),
    /// change how keys are changed on their way to computers of another kind
    SetKeyboard(KeyboardSettings),
    /// change the shortcut that moves control to a client, or remove it
    SetClientShortcut(ClientHandle, Option<Shortcut>),
    /// Ignore all shortcuts (`true`) while the user chooses one, so that those already in use
    /// can be pressed as well.
    PauseShortcuts(bool),
    /// Accept or decline the files announced by [`FrontendEvent::IncomingFilesPending`].
    /// Declined files are deleted.
    RespondToFileOffer {
        fingerprint: String,
        batch: u64,
        accept: bool,
    },
    /// lock the screen of this computer and of every connected peer
    LockAll,
    /// send the files on this computer's clipboard to every connected peer
    SendClipboardFiles,
    /// send the files on this computer's clipboard to one client
    SendClipboardFilesTo(ClientHandle),
    /// Send every clipboard change to the peers automatically, or only on
    /// [`FrontendRequest::SyncClipboard`] (`false`).
    SetClipboardAutoSync(bool),
    /// send the current clipboard to the peers now
    SyncClipboard,
    /// Ask for a [`FrontendEvent::Pong`] with the same number. The daemon reads the requests of
    /// one connection in order, so the reply proves that it has read all earlier ones.
    Ping(u64),
    /// put the current clipboard on the shared shelf
    ShelfPush,
    /// copy the shelf entry with this id to the clipboard
    ShelfApply(u64),
    /// remove the shelf entry with this id
    ShelfRemove(u64),
    /// pin or unpin the shelf entry with this id
    ShelfPin(u64, bool),
    /// remove all shelf entries that are not pinned
    ShelfClear,
    /// authorize a discovered peer and create a client for it
    AddDiscovered {
        name: String,
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    },
    /// ask for the file offers waiting for an answer, see [`FrontendEvent::FileOffers`]
    ListFileOffers,
    /// Connect to a discovered peer once, so that it learns our certificate and can show the
    /// same [pairing code](crate::sas). This authorizes nothing; send
    /// [`FrontendRequest::AddDiscovered`] after the user has confirmed the code.
    InitiatePairing {
        fingerprint: String,
        addrs: Vec<IpAddr>,
        port: u16,
    },
    /// copy files that were already received to the clipboard, to be pasted in a file manager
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

/// Why a client cannot be controlled, see [`FrontendEvent::ActiveDeviceLost`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum DeviceLostReason {
    /// The client is connected but cannot inject input, for example because macOS has not been
    /// given the Accessibility permission.
    EmulationUnavailable,
    /// the client is in game mode and takes no input
    GameMode,
    /// an established connection dropped or timed out
    Disconnected,
    /// the client could not be reached in the first place
    Unreachable,
    /// The computer that answers at the client's address has another certificate than the one the
    /// client was paired with, see [`ClientConfig::fingerprint`]. Either the client was
    /// reinstalled and has to be removed and paired again, or another computer has its address
    /// now. Nothing was sent to it. Reported once per client and certificate.
    DifferentComputer,
    /// The address of the client belongs to this computer itself. Reported once per client.
    ThisComputer,
}

/// Why a file offer can no longer be answered, see [`FrontendEvent::FileOfferExpired`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOfferExpiredReason {
    /// the user did not answer in time, so the files were deleted
    TimedOut,
    /// the sending peer disconnected
    PeerDisconnected,
}

/// Received files held until the user accepts or declines them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOffer {
    /// SHA-256 certificate fingerprint of the sending peer
    pub fingerprint: String,
    /// identifies the offer among those of the same peer
    pub batch: u64,
    /// file names, sanitized
    pub files: Vec<String>,
    /// total size in bytes
    pub total_bytes: u64,
}

/// An entry of the clipboard shelf, without its full content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShelfItem {
    /// only meaningful on this computer; peers may number the same entry differently
    pub id: u64,
    /// `"text"` or `"image"`
    pub kind: String,
    /// one line describing the content
    pub preview: String,
    /// pinned entries are not dropped when the shelf is full
    pub pinned: bool,
}

/// Encodes a message as the line that is sent over the channel.
pub(crate) fn encode_line(message: &impl Serialize) -> String {
    let mut line = serde_json::to_string(message).expect("messages are valid JSON");
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;

    /// Not every message implements `PartialEq`, so this compares the encoded form.
    fn assert_round_trips<M: Serialize + DeserializeOwned>(message: M) {
        let line = encode_line(&message);
        let json = line.strip_suffix('\n').unwrap();
        assert!(!json.contains('\n'), "must be a single line: {json}");
        let decoded: M = serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"));
        assert_eq!(encode_line(&decoded), line);
    }

    fn client() -> (ClientConfig, ClientState) {
        let addr: SocketAddr = "[fe80::1]:4242".parse().unwrap();
        let config = ClientConfig {
            hostname: Some("laptop".into()),
            fix_ips: vec![addr.ip()],
            port: 5000,
            slot: Slot::new(2, -1),
            pos_changed_at: 1_700_000_000_000,
            pointer_speed: 150,
            pointer_speed_changed_at: 1_700_000_000_000,
            cmd: Some("first line\nsecond \"line\"".into()),
            leave_cmd: None,
            fingerprint: Some("ab:cd".into()),
            shortcut: Some("Ctrl+Alt+2".parse().unwrap()),
            shortcut_changed_at: 1_700_000_000_000,
        };
        let state = ClientState {
            active: true,
            active_addr: Some(addr),
            dns_ips: vec![addr.ip()],
            ips: [addr.ip()].into(),
            peer_commit: Some(*b"c3b5d20f"),
            ..Default::default()
        };
        (config, state)
    }

    #[test]
    fn events_round_trip() {
        let addr: SocketAddr = "192.168.0.2:4242".parse().unwrap();
        let fingerprint = || "ab:cd".to_string();
        let (config, state) = client();
        let events = [
            FrontendEvent::Enumerate(vec![(3, config.clone(), state.clone())]),
            FrontendEvent::Created(3, config, state),
            FrontendEvent::PortChanged(4242, Some("in use".into())),
            FrontendEvent::CaptureStatus(Status::Enabled),
            FrontendEvent::AuthorizedUpdated([(fingerprint(), "laptop".into())].into()),
            FrontendEvent::DeviceEntered {
                fingerprint: fingerprint(),
                addr,
                pos: Position::Left,
            },
            FrontendEvent::IncomingFiles(vec!["/tmp/a b.txt".into()]),
            FrontendEvent::FilesReceiveFailed {
                fingerprint: fingerprint(),
                reason: "the disk is full".into(),
            },
            FrontendEvent::DiscoveredPeer {
                name: "laptop".into(),
                fingerprint: fingerprint(),
                addrs: vec![addr.ip()],
                port: 4242,
            },
            FrontendEvent::ActiveDeviceLost {
                client: "laptop".into(),
                reason: DeviceLostReason::Unreachable,
            },
            FrontendEvent::Pong(u64::MAX),
            FrontendEvent::DeskMap {
                shared: true,
                this_computer: Slot::new(-1, 1),
            },
            FrontendEvent::ShelfUpdated(vec![ShelfItem {
                id: 3,
                kind: "text".into(),
                preview: "hello".into(),
                pinned: true,
            }]),
            FrontendEvent::ControlStatus {
                active_client: Some(5),
                release_bind: None,
            },
            FrontendEvent::FileOffers(vec![FileOffer {
                fingerprint: fingerprint(),
                batch: 7,
                files: vec!["a.txt".into()],
                total_bytes: 42,
            }]),
            FrontendEvent::FileOfferExpired {
                fingerprint: fingerprint(),
                batch: 7,
                reason: FileOfferExpiredReason::PeerDisconnected,
            },
        ];
        for event in events {
            assert_round_trips(event);
        }
    }

    #[test]
    fn requests_round_trip() {
        let requests = [
            FrontendRequest::Create,
            FrontendRequest::Enumerate(),
            FrontendRequest::Activate(0, true),
            FrontendRequest::UpdateHostname(0, None),
            FrontendRequest::UpdatePosition(0, Slot::new(2, -1)),
            FrontendRequest::PlaceThisComputer(Slot::MIDDLE),
            FrontendRequest::SetSharedDeskMap(true),
            FrontendRequest::UpdateFixIps(0, vec!["::1".parse().unwrap()]),
            FrontendRequest::SendFilesTo(0, vec!["/tmp/a\nb".into()]),
            FrontendRequest::Ping(u64::MAX),
            FrontendRequest::RespondToFileOffer {
                fingerprint: "ab:cd".into(),
                batch: 7,
                accept: true,
            },
            FrontendRequest::InitiatePairing {
                fingerprint: "ab:cd".into(),
                addrs: vec!["192.168.0.2".parse().unwrap()],
                port: 4242,
            },
        ];
        for request in requests {
            assert_round_trips(request);
        }
    }
}
