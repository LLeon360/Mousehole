//! The command line arguments. The doc comments on them are the text of `mousehole cli help`.

use std::{net::IpAddr, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};
use mousehole_ipc::{
    ClientHandle, DEFAULT_PORT, POINTER_SPEED_RANGE, ShortcutScheme, Slot,
    arrangement::parse_place, keyboard::ModifierLayout, parse_fingerprint,
};

/// Shown at the end of `mousehole cli help`. The main program replaces the description of
/// [`CliArgs`] with that of its `cli` subcommand, so this text would be lost there.
const INTRODUCTION: &str = "\
A client is another computer that this one shares its keyboard, mouse, clipboard and files with.
Every command except `doctor` needs Mousehole to be running.

Connecting to another computer:
  mousehole cli doctor                         Shows how to open the firewall
  mousehole cli add-client --hostname laptop   Prints the id of the new client, such as 0
  mousehole cli set-position 0 right           The laptop is to the right of this screen
  mousehole cli activate 0

Both computers also have to authorize each other, see `mousehole cli help authorize-key`.";

/// Control Mousehole from the command line
#[derive(Parser, Clone, Debug, PartialEq, Eq)]
#[command(name = "mousehole cli", after_help = INTRODUCTION)]
pub struct CliArgs {
    #[command(subcommand)]
    pub(crate) command: CliSubcommand,
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum CliSubcommand {
    #[command(flatten)]
    Daemon(DaemonCommand),
    /// Show how to let other computers through the firewall
    ///
    /// Checks whether Mousehole is running, and lists the commands that open the firewall of this
    /// computer. Works without Mousehole running.
    Doctor {
        /// Run the commands that open the firewall (needs administrator rights)
        #[arg(long)]
        apply: bool,
        /// The port Mousehole uses
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
}

/// The commands that need a running daemon.
#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum DaemonCommand {
    /// Add a client
    ///
    /// The client is placed on the left and is inactive, see `set-position` and `activate`.
    AddClient(Client),
    /// Remove a client
    RemoveClient {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
    },
    /// Connect to a client and let the pointer cross to it
    Activate {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
    },
    /// Stop using a client without removing it
    Deactivate {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
    },
    /// List the clients
    List,
    /// Set the hostname of a client
    SetHost {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
        /// The new hostname; leave it out to remove the current one
        host: Option<String>,
    },
    /// Set the port of a client
    SetPort {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
        /// The port Mousehole uses on that computer
        port: u16,
    },
    /// Set where a client is relative to this screen
    SetPosition {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
        /// left, right, top or bottom, or column,row for a place further away, such as 2,0.
        /// Columns grow to the right and rows downwards
        #[arg(allow_hyphen_values = true, value_parser = parse_place)]
        pos: Slot,
    },
    /// Choose how keys are changed between a Mac and other computers. The rest is in the
    /// `[keyboard]` section of config.toml
    SetKeyboard {
        /// Which keyboards the choice is for: those of Macs, which control PCs, or those of
        /// PCs, which control Macs. That of this computer if left out
        #[arg(long)]
        from: Option<KeyboardKind>,
        /// What Ctrl, Alt and the Windows or Command key become
        #[arg(long)]
        modifiers: Option<Modifiers>,
        /// Whether system shortcuts such as Alt+Tab and Command+Tab stand for each other
        #[arg(long)]
        system_shortcuts: Option<bool>,
    },
    /// Choose what the shortcuts that move control are bound to. The keys are set in the window
    /// or in the `[shortcuts]` section of config.toml
    SetShortcuts {
        /// A shortcut for each computer, or for each position
        #[arg(long)]
        scheme: Option<Scheme>,
        /// Whether a position means the same computer on every keyboard. Choosing positions
        /// turns this on
        #[arg(long)]
        shared_desk_map: Option<bool>,
    },
    /// Set how fast the pointer is on a computer, so that it feels the same on all of them
    SetPointerSpeed {
        /// The speed in percent, from 10 to 1000. 100 is normal
        #[arg(value_parser = pointer_speed_parser())]
        percent: u16,
        /// Id of the client, as shown by `list`; leave it out to set the speed of this computer
        #[arg(long)]
        id: Option<ClientHandle>,
    },
    /// Set the IP addresses of a client
    SetIps {
        /// Id of the client, as shown by `list`
        id: ClientHandle,
        /// The new addresses; leave them out to use only the hostname
        ips: Vec<IpAddr>,
    },
    /// Try again to capture the keyboard and mouse of this computer
    EnableCapture,
    /// Try again to let other computers control this one
    EnableEmulation,
    /// Print the fingerprint that identifies this computer
    Fingerprint,
    /// Authorize a computer, identified by the fingerprint of its certificate
    AuthorizeKey {
        /// A name for the computer
        description: String,
        /// The fingerprint that `mousehole cli fingerprint` prints on that computer
        #[arg(value_parser = fingerprint)]
        sha256_fingerprint: String,
    },
    /// Withdraw the authorization of a computer
    RemoveAuthorizedKey {
        /// The fingerprint that was authorized
        #[arg(value_parser = fingerprint)]
        sha256_fingerprint: String,
    },
    /// Save the current settings to the configuration file
    SaveConfig,
    /// Send files to every connected computer
    SendFiles {
        /// The files to send
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Keep the pointer on this computer until `resume`
    Suspend,
    /// Let the pointer cross to other computers again
    Resume,
    /// Lock the screen of this and every connected computer
    LockAll,
    /// Send the files that were copied in the file manager
    SendClipboardFiles {
        /// Send only to the client with this id, instead of every connected computer
        #[arg(long)]
        to: Option<ClientHandle>,
    },
    /// Choose when the clipboard is sent to the other computers
    ClipboardSync { mode: ClipboardSyncArg },
    /// Send the clipboard to the other computers now
    SyncClipboard,
    /// Manage the clipboard shelf, a list of copied items that all computers share
    #[command(subcommand)]
    Shelf(ShelfCommand),
    /// Accept or decline files that other computers sent
    ///
    /// Only needed if the configuration file contains `accept_files = "prompt"`. Files that are
    /// not accepted within two minutes are declined.
    #[command(subcommand)]
    AcceptFiles(AcceptFilesCommand),
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    /// Name of the computer on the network
    #[arg(long)]
    pub(crate) hostname: Option<String>,
    /// The port Mousehole uses on that computer, if it is not the default one
    #[arg(long)]
    pub(crate) port: Option<u16>,
    /// IP address of the computer; can be given several times
    #[arg(long)]
    pub(crate) ips: Option<Vec<IpAddr>>,
    /// Command to run when the pointer enters the client
    #[arg(long)]
    pub(crate) enter_hook: Option<String>,
    /// Command to run when the pointer leaves the client
    #[arg(long)]
    pub(crate) leave_hook: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ClipboardSyncArg {
    /// Whenever it changes
    Auto,
    /// Only on `sync-clipboard`
    Manual,
}

impl ClipboardSyncArg {
    pub(crate) fn is_auto(self) -> bool {
        matches!(self, ClipboardSyncArg::Auto)
    }
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum AcceptFilesCommand {
    /// List the files waiting to be accepted
    List,
    /// Accept files and move them to the folder for received files
    ///
    /// Nothing happens if the files are no longer waiting; `list` shows those that are.
    Accept {
        /// Fingerprint of the computer that sent them, as shown by `list`
        fingerprint: String,
        /// Number of the batch, as shown by `list`
        batch: u64,
    },
    /// Decline files and delete them
    ///
    /// Nothing happens if the files are no longer waiting; `list` shows those that are.
    Decline {
        /// Fingerprint of the computer that sent them, as shown by `list`
        fingerprint: String,
        /// Number of the batch, as shown by `list`
        batch: u64,
    },
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum ShelfCommand {
    /// Put the current clipboard on the shelf
    Push,
    /// List the entries, newest first
    List,
    /// Copy an entry to the clipboard
    Apply {
        /// Id of the entry, as shown by `list`
        id: u64,
    },
    /// Remove an entry
    Remove {
        /// Id of the entry, as shown by `list`
        id: u64,
    },
    /// Keep an entry when the shelf is full
    Pin {
        /// Id of the entry, as shown by `list`
        id: u64,
    },
    /// Undo `pin`
    Unpin {
        /// Id of the entry, as shown by `list`
        id: u64,
    },
    /// Remove all entries that are not pinned
    Clear,
}

fn fingerprint(text: &str) -> Result<String, &'static str> {
    parse_fingerprint(text).ok_or("a SHA-256 fingerprint has 64 hexadecimal digits")
}

fn pointer_speed_parser() -> clap::builder::RangedI64ValueParser<u16> {
    let (slowest, fastest) = (*POINTER_SPEED_RANGE.start(), *POINTER_SPEED_RANGE.end());
    clap::value_parser!(u16).range(i64::from(slowest)..=i64::from(fastest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &str) -> Result<DaemonCommand, clap::Error> {
        let args = ["mousehole cli"].into_iter().chain(args.split(' '));
        match CliArgs::try_parse_from(args)?.command {
            CliSubcommand::Daemon(command) => Ok(command),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn definition_is_consistent() {
        CliArgs::command().debug_assert();
    }

    #[test]
    fn answering_a_file_offer_requires_fingerprint_and_batch() {
        assert_eq!(
            parse("accept-files decline ab:cd 9").unwrap(),
            DaemonCommand::AcceptFiles(AcceptFilesCommand::Decline {
                fingerprint: "ab:cd".into(),
                batch: 9,
            })
        );
        assert!(parse("accept-files accept ab:cd").is_err());
    }

    #[test]
    fn several_addresses_can_be_given() {
        let ips = vec!["10.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
        match parse("add-client --ips 10.0.0.1 --ips ::1").unwrap() {
            DaemonCommand::AddClient(client) => assert_eq!(client.ips, Some(ips.clone())),
            other => panic!("unexpected command: {other:?}"),
        }
        assert_eq!(
            parse("set-ips 0 10.0.0.1 ::1").unwrap(),
            DaemonCommand::SetIps { id: 0, ips }
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Modifiers {
    LikeThisKeyboard,
    SamePosition,
    AsLabelled,
}

impl From<Modifiers> for ModifierLayout {
    fn from(modifiers: Modifiers) -> Self {
        match modifiers {
            Modifiers::LikeThisKeyboard => Self::LikeThisKeyboard,
            Modifiers::SamePosition => Self::SamePosition,
            Modifiers::AsLabelled => Self::AsLabelled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Scheme {
    Computer,
    Position,
}

impl From<Scheme> for ShortcutScheme {
    fn from(scheme: Scheme) -> Self {
        match scheme {
            Scheme::Computer => Self::Computer,
            Scheme::Position => Self::Position,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum KeyboardKind {
    Mac,
    Pc,
}
