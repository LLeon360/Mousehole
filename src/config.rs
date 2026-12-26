//! The command line and the configuration file.

use clap::{Parser, Subcommand, ValueEnum};
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env::VarError;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;

use mousehole_cli::CliArgs;
use mousehole_ipc::{
    DEFAULT_POINTER_SPEED, DEFAULT_PORT, POINTER_SPEED_RANGE, Position, Shortcut, ShortcutError,
    ShortcutScheme, ShortcutSettings, Slot, SystemLock, keyboard::KeyboardSettings,
    parse_fingerprint,
};

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

use shadow_rs::shadow;

shadow!(build);

/// The short commit hash of this build in the form sent to peers, see
/// [`mousehole_proto::ProtoEvent::Hello`]. Filled up with `?` if it is shorter.
pub fn local_commit() -> [u8; 8] {
    let bytes = build::SHORT_COMMIT.as_bytes();
    let mut out = [b'?'; 8];
    let n = bytes.len().min(8);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

const CONFIG_FILE_NAME: &str = "config.toml";
const CERT_FILE_NAME: &str = "mousehole.pem";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct ConfigToml {
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    /// A second shortcut that returns control to this machine, which can be easier to press
    /// than `release_bind`. Off if empty or unset.
    return_bind: Option<Vec<scancode::Linux>>,
    cert_path: Option<PathBuf>,
    clients: Option<Vec<TomlClient>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    accept_files: Option<AcceptFiles>,
    clipboard_auto_sync: Option<bool>,
    /// show a message on this machine while another one is being controlled, on by default
    show_control_indicator: Option<bool>,
    /// pointer speed of this computer in percent, see [`DEFAULT_POINTER_SPEED`]
    pointer_speed: Option<u16>,
    /// when the user chose `pointer_speed`, in milliseconds since the Unix epoch
    pointer_speed_changed_at: Option<u64>,
    shortcuts: Option<TomlShortcuts>,
    /// how keys are changed on their way to a Mac from another computer, or from a Mac
    keyboard: Option<KeyboardSettings>,
    /// where the computers are on the shared desk map
    desk_map: Option<Vec<TomlPlace>>,
}

/// The place of one computer on the shared desk map.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TomlPlace {
    /// certificate fingerprint of the computer
    pub computer: String,
    /// column and row, see [`Slot`]
    pub slot: [i8; 2],
    /// when a user chose it, in milliseconds since the Unix epoch, 0 for a guess
    pub changed_at: u64,
}

/// A shortcut in the file. An empty text turns it off, while a missing entry means the default.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShortcutChoice(pub Option<Shortcut>);

impl TryFrom<String> for ShortcutChoice {
    type Error = ShortcutError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.trim().is_empty() {
            return Ok(Self(None));
        }
        text.parse().map(|shortcut| Self(Some(shortcut)))
    }
}

impl From<ShortcutChoice> for String {
    fn from(choice: ShortcutChoice) -> Self {
        choice.0.map(String::from).unwrap_or_default()
    }
}

/// [`ShortcutSettings`] in the file
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct TomlShortcuts {
    enabled: Option<bool>,
    /// missing in files from before there was a choice
    scheme: Option<ShortcutScheme>,
    /// whether all computers use one desk map, off by default
    shared_desk_map: Option<bool>,
    /// when the user chose `shared_desk_map`, in milliseconds since the Unix epoch
    shared_desk_map_changed_at: Option<u64>,
    home: Option<ShortcutChoice>,
    home_changed_at: Option<u64>,
    game_mode: Option<ShortcutChoice>,
    lock_all: Option<ShortcutChoice>,
    system_lock: Option<SystemLock>,
    /// when the user chose `system_lock`, in milliseconds since the Unix epoch
    system_lock_changed_at: Option<u64>,
    middle: Option<ShortcutChoice>,
    left: Option<ShortcutChoice>,
    right: Option<ShortcutChoice>,
    top: Option<ShortcutChoice>,
    bottom: Option<ShortcutChoice>,
    /// places further from the middle. A table, so it has to stay last.
    slots: Option<BTreeMap<Slot, ShortcutChoice>>,
}

/// The places next to the middle, which have their own entries in the file.
const SIDES: [Slot; 4] = [Slot::LEFT, Slot::RIGHT, Slot::TOP, Slot::BOTTOM];

impl TomlShortcuts {
    fn new(settings: &ShortcutSettings, home_changed_at: u64) -> Self {
        // "" for one that is off, because a missing entry means the default
        let at = |slot| Some(ShortcutChoice(settings.positions.get(&slot).copied()));
        let [left, right, top, bottom] = SIDES.map(at);
        let others: BTreeMap<_, _> = settings
            .positions
            .iter()
            .filter(|(slot, _)| **slot != Slot::MIDDLE && !SIDES.contains(slot))
            .map(|(slot, s)| (*slot, ShortcutChoice(Some(*s))))
            .collect();
        Self {
            enabled: Some(settings.enabled),
            scheme: Some(settings.scheme),
            shared_desk_map: Some(settings.shared_desk_map),
            // kept by `Config::set_shortcuts`
            shared_desk_map_changed_at: None,
            home: Some(ShortcutChoice(settings.home)),
            home_changed_at: (home_changed_at != 0).then_some(home_changed_at),
            game_mode: Some(ShortcutChoice(settings.game_mode)),
            lock_all: Some(ShortcutChoice(settings.lock_all)),
            system_lock: Some(settings.system_lock),
            // kept by `Config::set_shortcuts`
            system_lock_changed_at: None,
            middle: at(Slot::MIDDLE),
            left,
            right,
            top,
            bottom,
            slots: (!others.is_empty()).then_some(others),
        }
    }
}

impl From<&TomlShortcuts> for ShortcutSettings {
    fn from(toml: &TomlShortcuts) -> Self {
        let default = Self::default();
        let sides = [toml.left, toml.right, toml.top, toml.bottom];
        // Before there was a choice, shortcuts for edges were only there if the user had set
        // them. They stay in use then, exactly as they were, and count from this computer.
        let had_edges =
            toml.scheme.is_none() && sides.iter().any(|c| c.is_some_and(|c| c.0.is_some()));
        let scheme = toml.scheme.unwrap_or(if had_edges {
            ShortcutScheme::Position
        } else {
            default.scheme
        });
        let shared_desk_map = toml
            .shared_desk_map
            .unwrap_or(toml.scheme == Some(ShortcutScheme::Position));
        let home = toml.home.map_or(default.home, |choice| choice.0);
        let game_mode = toml.game_mode.map_or(default.game_mode, |choice| choice.0);
        let lock_all = toml.lock_all.and_then(|choice| choice.0);
        // the shortcut for this computer was also the one for the middle
        let middle = toml.middle.or(toml.home);

        let mut positions = BTreeMap::new();
        let others = toml
            .slots
            .iter()
            .flatten()
            .map(|(slot, c)| (*slot, Some(*c)));
        let next = SIDES.into_iter().zip(sides);
        // the entries with a name come last, so that they win
        for (slot, choice) in others.chain([(Slot::MIDDLE, middle)]).chain(next) {
            if let Some(shortcut) = choice.and_then(|c| c.0) {
                positions.insert(slot, shortcut);
            }
        }
        for (slot, shortcut) in default.positions {
            let chosen = match slot {
                Slot::MIDDLE => middle.is_some(),
                Slot::LEFT => had_edges || toml.left.is_some(),
                Slot::RIGHT => had_edges || toml.right.is_some(),
                Slot::TOP => had_edges || toml.top.is_some(),
                _ => had_edges || toml.bottom.is_some(),
            };
            // a default must not take a shortcut away from what the user gave it to
            let used = game_mode == Some(shortcut)
                || lock_all == Some(shortcut)
                || positions.values().any(|s| *s == shortcut);
            if !chosen && !used {
                positions.insert(slot, shortcut);
            }
        }
        Self {
            enabled: toml.enabled.unwrap_or(default.enabled),
            scheme,
            shared_desk_map,
            home,
            game_mode,
            lock_all,
            system_lock: toml.system_lock.unwrap_or(default.system_lock),
            positions,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    /// `[x, y]` for a place further away than the next screen, which `position` cannot express.
    /// It replaces `position`, which is then only there for older builds.
    slot: Option<[i8; 2]>,
    /// when the user chose `position`, in milliseconds since the Unix epoch
    position_changed_at: Option<u64>,
    /// like the options of the same name for this computer
    pointer_speed: Option<u16>,
    pointer_speed_changed_at: Option<u64>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    leave_hook: Option<String>,
    fingerprint: Option<String>,
    shortcut: Option<ShortcutChoice>,
    shortcut_changed_at: Option<u64>,
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }
}

// The doc comments on the arguments are the text of `mousehole help`.
#[derive(Parser, Debug)]
#[command(author, version=build::CLAP_LONG_VERSION, about, long_about = None)]
struct Args {
    /// The port to listen on, and the one clients are expected to use [default: 4242]
    #[arg(short, long)]
    port: Option<u16>,

    /// Use this configuration file instead of the one in the configuration folder of the user
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// How to capture the keyboard and mouse of this computer [default: the first that works]
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// How to play the input of other computers on this one [default: the first that works]
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// Use the certificate and private key in this file, which is created if it does not exist
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// What to do with files that another computer sends [default: auto]
    #[arg(long)]
    accept_files: Option<AcceptFiles>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// Move the pointer in a figure of eight, to test the emulation of input
    ///
    /// Continues until you press Ctrl+C.
    TestEmulation,
    /// Print the captured input, to test the capture of input
    ///
    /// Move the pointer to an edge of the screen to begin. The keyboard and mouse are then
    /// captured until you press Escape. Press Ctrl+C in the terminal to stop the test.
    TestCapture,
    /// Control Mousehole from the command line
    Cli(CliArgs),
    /// Run in the background without opening a window
    Daemon,
}

/// What to do with files received from an authorized peer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum AcceptFiles {
    /// Save them right away
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// Ask before saving them
    #[serde(rename = "prompt")]
    Prompt,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum CaptureBackend {
    #[cfg(libei_capture)]
    #[serde(rename = "input-capture-portal")]
    InputCapturePortal,
    #[cfg(layer_shell_capture)]
    #[serde(rename = "layer-shell")]
    LayerShell,
    #[cfg(x11_capture)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    #[value(name = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11_capture)]
            CaptureBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            CaptureBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => write!(f, "MacOS"),
            CaptureBackend::Dummy => write!(f, "dummy"),
        }
    }
}

impl From<CaptureBackend> for input_capture::Backend {
    fn from(backend: CaptureBackend) -> Self {
        match backend {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => Self::InputCapturePortal,
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => Self::LayerShell,
            #[cfg(x11_capture)]
            CaptureBackend::X11 => Self::X11,
            #[cfg(windows)]
            CaptureBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => Self::MacOs,
            CaptureBackend::Dummy => Self::Dummy,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum EmulationBackend {
    #[cfg(wlroots_emulation)]
    #[serde(rename = "wlroots")]
    Wlroots,
    #[cfg(libei_emulation)]
    #[serde(rename = "libei")]
    Libei,
    #[cfg(rdp_emulation)]
    #[serde(rename = "xdp")]
    Xdp,
    #[cfg(x11_emulation)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    #[value(name = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl From<EmulationBackend> for input_emulation::Backend {
    fn from(backend: EmulationBackend) -> Self {
        match backend {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => Self::Wlroots,
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => Self::Libei,
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => Self::Xdp,
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => Self::X11,
            #[cfg(windows)]
            EmulationBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => Self::MacOs,
            EmulationBackend::Dummy => Self::Dummy,
        }
    }
}

impl Display for EmulationBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => write!(f, "libei"),
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            EmulationBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => write!(f, "macos"),
            EmulationBackend::Dummy => write!(f, "dummy"),
        }
    }
}

#[derive(Debug)]
pub struct Config {
    /// command line arguments
    args: Args,
    /// path to the certificate file used
    cert_path: PathBuf,
    /// path to the config file used
    config_path: PathBuf,
    /// path to config directory (parent of above)
    config_dir: PathBuf,
    /// the (optional) content of the config file
    config_toml: Option<ConfigToml>,
    // filesystem watcher
    watcher: notify::RecommendedWatcher,
    // channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
    /// why the file is not used or could not be written, for the user
    problem: Option<String>,
}

/// What [`Config::changed`] has noticed.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigChange {
    /// the file has new settings, which are in use now
    Settings,
    /// only [`Config::problem`] has changed
    Problem,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub slot: Slot,
    pub pos_changed_at: u64,
    pub pointer_speed: u16,
    pub pointer_speed_changed_at: u64,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub leave_hook: Option<String>,
    /// SHA-256 fingerprint of the certificate the client must have
    pub fingerprint: Option<String>,
    /// `None` if neither the user nor Mousehole has chosen one yet
    pub shortcut: Option<ShortcutChoice>,
    pub shortcut_changed_at: u64,
}

/// The speed in use for a value from the file. Out of range, the nearest possible one is taken.
fn pointer_speed_from_toml(percent: Option<u16>) -> u16 {
    percent
        .unwrap_or(DEFAULT_POINTER_SPEED)
        .clamp(*POINTER_SPEED_RANGE.start(), *POINTER_SPEED_RANGE.end())
}

/// The values to save for a pointer speed and the time it was chosen. The time is also needed for
/// the default speed, if the user went back to it.
fn pointer_speed_to_toml(percent: u16, changed_at: u64) -> (Option<u16>, Option<u64>) {
    (
        (percent != DEFAULT_POINTER_SPEED).then_some(percent),
        (changed_at != 0).then_some(changed_at),
    )
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let leave_hook = toml.leave_hook;
        // an invalid one matches no certificate, which is safer than accepting any
        let fingerprint = toml
            .fingerprint
            .map(|fp| parse_fingerprint(&fp).unwrap_or(fp));
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let slot = toml
            .slot
            .map(|[x, y]| Slot::new(x, y))
            .filter(|slot| slot.is_valid() && *slot != Slot::MIDDLE)
            .unwrap_or_else(|| Slot::adjacent(toml.position.unwrap_or_default()));
        let pos_changed_at = toml.position_changed_at.unwrap_or(0);
        Self {
            ips,
            hostname,
            port,
            slot,
            pos_changed_at,
            pointer_speed: pointer_speed_from_toml(toml.pointer_speed),
            pointer_speed_changed_at: toml.pointer_speed_changed_at.unwrap_or(0),
            active,
            enter_hook,
            leave_hook,
            fingerprint,
            shortcut: toml.shortcut,
            shortcut_changed_at: toml.shortcut_changed_at.unwrap_or(0),
        }
    }
}

impl From<ConfigClient> for TomlClient {
    fn from(client: ConfigClient) -> Self {
        let hostname = client.hostname;
        let mut ips = client.ips.into_iter().collect::<Vec<_>>();
        ips.sort();
        let ips = Some(ips);
        let port = if client.port == DEFAULT_PORT {
            None
        } else {
            Some(client.port)
        };
        let position = Some(client.slot.nearest_edge());
        let slot = client
            .slot
            .edge()
            .is_none()
            .then_some([client.slot.x, client.slot.y]);
        let position_changed_at = (client.pos_changed_at != 0).then_some(client.pos_changed_at);
        let (pointer_speed, pointer_speed_changed_at) =
            pointer_speed_to_toml(client.pointer_speed, client.pointer_speed_changed_at);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let leave_hook = client.leave_hook;
        Self {
            hostname,
            ips,
            port,
            position,
            slot,
            position_changed_at,
            pointer_speed,
            pointer_speed_changed_at,
            activate_on_startup,
            enter_hook,
            leave_hook,
            fingerprint: client.fingerprint,
            shortcut: client.shortcut,
            shortcut_changed_at: (client.shortcut_changed_at != 0)
                .then_some(client.shortcut_changed_at),
        }
    }
}

/// An error as part of a sentence. The message for a syntax error normally has several lines, which
/// quote the file.
fn describe(error: &ConfigError) -> String {
    let ConfigError::Toml(e) = error else {
        return error.to_string();
    };
    let text = e.to_string();
    let place = text.lines().next().unwrap_or_default();
    let place = place.trim_start_matches("TOML parse error at ");
    format!("{place}: {}", e.message().replace('\n', ", "))
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Var(#[from] VarError),
    #[error(transparent)]
    Watcher(#[from] notify::Error),
}

/// Saving a setting overwrites the configuration file. If it cannot be read, for example because
/// of a typo, the clients and authorized computers in it would be lost.
fn keep_unreadable_config(path: &Path) {
    let error = match ConfigToml::new(path) {
        Ok(_) => return,
        Err(ConfigError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => e,
    };
    let copy = path.with_extension("toml.invalid");
    match fs::copy(path, &copy) {
        Ok(_) => log::warn!("{path:?} is overwritten, a copy was saved as {copy:?}: {error}"),
        Err(e) => log::warn!("could not save a copy of {path:?}: {e}"),
    }
}

/// Replace the contents of a file so that it is complete at any time, even if the program is
/// stopped or the disk is full.
fn replace_file(path: &Path, contents: &str) -> io::Result<()> {
    // A symbolic link stays, and the file it points to is replaced.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let permissions = match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => Some(file.metadata()?.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        // A read-only file stays as it is. On Unix, the rename below would replace it.
        Err(e) => return Err(e),
    };
    let temporary = &path.with_extension("toml.tmp");
    let write = |path: &Path| {
        let mut file = File::create(path)?;
        if let Some(permissions) = &permissions {
            file.set_permissions(permissions.clone())?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    };
    let result = match write(temporary) {
        // Some files cannot be replaced, for example one that another program has open on Windows
        // or that is mounted into a container.
        Ok(()) => fs::rename(temporary, path).or_else(|e| {
            log::debug!("cannot replace {path:?}: {e}");
            write(path)
        }),
        // new files are not allowed in this folder
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => write(path),
        Err(e) => Err(e),
    };
    let _ = fs::remove_file(temporary);
    result
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        Self::from_args(Args::parse())
    }

    /// The configuration as if this command line had been given.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn from_command_line(line: &[&str]) -> Result<Self, ConfigError> {
        Self::from_args(Args::parse_from(line))
    }

    fn from_args(args: Args) -> Result<Self, ConfigError> {
        let default_dir = mousehole_ipc::config_dir()?;

        // --config <file> overrules default location
        let config_path = args
            .config
            .clone()
            .unwrap_or(default_dir.join(CONFIG_FILE_NAME));
        let config_dir = config_path
            .parent()
            .expect("config directory")
            .to_path_buf();

        // On some platforms only an existing folder can be watched for changes. The default file
        // gives the user something to edit.
        fs::create_dir_all(&config_dir)?;
        if !config_path.exists() {
            let default_toml = toml::to_string_pretty(&ConfigToml::default())
                .expect("default ConfigToml serialization cannot fail");
            fs::write(&config_path, default_toml)?;
        }

        let (config_toml, problem) = match ConfigToml::new(&config_path) {
            Err(e) => {
                log::warn!("{config_path:?}: {e}");
                log::warn!("Continuing without config file ...");
                let problem = format!(
                    "{} cannot be read, so your computers and settings are missing here ({}). \
                     Correct the file before you change anything in this window. Otherwise it is \
                     replaced, and the old contents are in {CONFIG_FILE_NAME}.invalid.",
                    config_path.display(),
                    describe(&e)
                );
                (None, Some(problem))
            }
            Ok(c) => (Some(c), None),
        };

        // --cert-path <file> overrules default location
        let cert_path = args
            .cert_path
            .clone()
            .or(config_toml.as_ref().and_then(|c| c.cert_path.clone()))
            .unwrap_or(default_dir.join(CERT_FILE_NAME));

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        let mut config = Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            watcher,
            watch_rx,
            problem,
        };
        config.watch()?;
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        let mode = notify::RecursiveMode::NonRecursive;
        self.watcher.watch(&self.config_dir, mode)?;
        // changes behind a symbolic link are not seen in the folder of the link
        let target = fs::canonicalize(&self.config_path).ok();
        let config_dir = fs::canonicalize(&self.config_dir).ok();
        match target.as_deref().and_then(Path::parent) {
            Some(dir) if config_dir.as_deref() != Some(dir) => self.watcher.watch(dir, mode),
            _ => Ok(()),
        }
    }

    /// Why the settings in the file are not the ones in use, or why they cannot be saved.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Wait until the configuration file has new contents, which are then in use unless they are
    /// invalid.
    pub async fn changed(&mut self) -> ConfigChange {
        loop {
            let event = match self.watch_rx.recv().await.expect("channel closed") {
                Ok(event) => event,
                Err(e) => {
                    log::warn!("failed to watch {:?}: {e}", self.config_dir);
                    continue;
                }
            };
            if !self.may_have_changed(&event) {
                continue;
            }
            match self.read_from_disk() {
                Ok(true) => return ConfigChange::Settings,
                Ok(false) => {
                    if self.problem.take().is_some() {
                        return ConfigChange::Problem;
                    }
                }
                // some editors remove the file and create it again when saving
                Err(ConfigError::Io(e)) => log::debug!("{:?}: {e}", self.config_path),
                Err(e) => {
                    log::warn!("{:?} is not used: {e}", self.config_path);
                    let problem = Some(format!(
                        "{} has an error, so your last change to it is not used ({}).",
                        self.config_path.display(),
                        describe(&e)
                    ));
                    if self.problem != problem {
                        self.problem = problem;
                        return ConfigChange::Problem;
                    }
                }
            }
        }
    }

    /// Whether the event can mean that the file has new contents. Systems report a change in
    /// different ways, and many programs write another file and rename it, so every kind of event
    /// counts that is not certain to be something else.
    fn may_have_changed(&self, event: &notify::Event) -> bool {
        if matches!(event.kind, EventKind::Access(_) | EventKind::Remove(_)) {
            return false;
        }
        // Only the names are compared, since the folder may be reported by another path.
        let target = fs::canonicalize(&self.config_path).ok();
        let names = [
            self.config_path.file_name(),
            target.as_deref().and_then(Path::file_name),
        ];
        event.paths.iter().any(|p| names.contains(&p.file_name()))
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// public key fingerprints authorized for connection
    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|(fp, name)| (parse_fingerprint(&fp).unwrap_or(fp), name))
            .collect()
    }

    /// path to certificate
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// optional input-capture backend override
    pub fn capture_backend(&self) -> Option<CaptureBackend> {
        self.args
            .capture_backend
            .or(self.config_toml.as_ref().and_then(|c| c.capture_backend))
    }

    /// optional input-emulation backend override
    pub fn emulation_backend(&self) -> Option<EmulationBackend> {
        self.args
            .emulation_backend
            .or(self.config_toml.as_ref().and_then(|c| c.emulation_backend))
    }

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    /// list of configured clients
    pub fn clients(&self) -> Vec<ConfigClient> {
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .collect()
    }

    /// what to do with received files
    pub fn accept_files(&self) -> AcceptFiles {
        self.args
            .accept_files
            .or(self.config_toml.as_ref().and_then(|c| c.accept_files))
            .unwrap_or_default()
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// second bind for returning control to the host, empty if there is none
    pub fn return_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.return_bind.clone())
            .unwrap_or_default()
    }

    /// whether local clipboard changes are sent to peers automatically
    pub fn clipboard_auto_sync(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.clipboard_auto_sync)
            .unwrap_or(true)
    }

    pub fn set_clipboard_auto_sync(&mut self, auto: bool) {
        self.toml_mut().clipboard_auto_sync = Some(auto);
    }

    /// whether to show a message while another machine is being controlled
    pub fn show_control_indicator(&self) -> bool {
        self.config_toml
            .as_ref()
            .and_then(|c| c.show_control_indicator)
            .unwrap_or(true)
    }

    /// the pointer speed of this computer in percent
    pub fn pointer_speed(&self) -> u16 {
        pointer_speed_from_toml(self.config_toml.as_ref().and_then(|c| c.pointer_speed))
    }

    /// when the user last chose the pointer speed of this computer, 0 if never
    pub fn pointer_speed_changed_at(&self) -> u64 {
        self.config_toml
            .as_ref()
            .and_then(|c| c.pointer_speed_changed_at)
            .unwrap_or(0)
    }

    pub fn set_pointer_speed(&mut self, percent: u16, changed_at: u64) {
        let toml = self.toml_mut();
        (toml.pointer_speed, toml.pointer_speed_changed_at) =
            pointer_speed_to_toml(percent, changed_at);
    }

    /// the shortcuts that do not belong to a client
    pub fn shortcuts(&self) -> ShortcutSettings {
        self.config_toml
            .as_ref()
            .and_then(|c| c.shortcuts.as_ref())
            .map(ShortcutSettings::from)
            .unwrap_or_default()
    }

    /// when the shortcut for this computer was chosen, see
    /// [`mousehole_ipc::ClientConfig::shortcut_changed_at`]
    pub fn home_shortcut_changed_at(&self) -> u64 {
        self.config_toml
            .as_ref()
            .and_then(|c| c.shortcuts.as_ref()?.home_changed_at)
            .unwrap_or(0)
    }

    pub fn set_shortcuts(&mut self, settings: &ShortcutSettings, home_changed_at: u64) {
        let old = self.toml_mut().shortcuts.take().unwrap_or_default();
        self.toml_mut().shortcuts = Some(TomlShortcuts {
            shared_desk_map_changed_at: old.shared_desk_map_changed_at,
            system_lock_changed_at: old.system_lock_changed_at,
            ..TomlShortcuts::new(settings, home_changed_at)
        });
    }

    /// when the user chose [`ShortcutSettings::system_lock`], 0 if never
    pub fn system_lock_changed_at(&self) -> u64 {
        let toml = self.config_toml.as_ref();
        let shortcuts = toml.and_then(|c| c.shortcuts.as_ref());
        shortcuts
            .and_then(|s| s.system_lock_changed_at)
            .unwrap_or(0)
    }

    pub fn set_system_lock(&mut self, choice: SystemLock, changed_at: u64) {
        let mut settings = self.shortcuts();
        settings.system_lock = choice;
        self.set_shortcuts(&settings, self.home_shortcut_changed_at());
        if let Some(shortcuts) = self.toml_mut().shortcuts.as_mut() {
            shortcuts.system_lock_changed_at = (changed_at != 0).then_some(changed_at);
        }
    }

    /// whether all computers use one desk map, and when the user chose that (0 if never)
    pub fn shared_desk_map(&self) -> (bool, u64) {
        let toml = self.config_toml.as_ref();
        let shortcuts = toml.and_then(|c| c.shortcuts.as_ref());
        (
            // the default depends on the kind of shortcuts, see `ShortcutSettings::from`
            self.shortcuts().shared_desk_map,
            shortcuts
                .and_then(|s| s.shared_desk_map_changed_at)
                .unwrap_or(0),
        )
    }

    /// the places on the shared desk map
    pub fn desk_map(&self) -> Vec<TomlPlace> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.desk_map.clone())
            .unwrap_or_default()
    }

    pub fn set_desk_map(&mut self, shared: bool, changed_at: u64, places: Vec<TomlPlace>) {
        let toml = self.toml_mut();
        if shared || changed_at != 0 {
            let shortcuts = toml.shortcuts.get_or_insert_default();
            shortcuts.shared_desk_map = Some(shared);
            shortcuts.shared_desk_map_changed_at = (changed_at != 0).then_some(changed_at);
        }
        toml.desk_map = (!places.is_empty()).then_some(places);
    }

    pub fn keyboard(&self) -> KeyboardSettings {
        self.config_toml
            .as_ref()
            .and_then(|c| c.keyboard.clone())
            .unwrap_or_default()
    }

    pub fn set_keyboard(&mut self, settings: &KeyboardSettings) {
        self.toml_mut().keyboard =
            (*settings != KeyboardSettings::default()).then(|| settings.clone());
    }

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        self.toml_mut().clients = Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        self.toml_mut().authorized_fingerprints = Some(fingerprints);
    }

    pub fn set_port(&mut self, port: u16) {
        self.toml_mut().port = Some(port);
    }

    fn toml_mut(&mut self) -> &mut ConfigToml {
        self.config_toml.get_or_insert_default()
    }

    /// Returns whether the file has other settings than those in use, and uses them if so.
    fn read_from_disk(&mut self) -> Result<bool, ConfigError> {
        let config = Some(ConfigToml::new(&self.config_path)?);
        let changed = self.config_toml != config;
        if changed {
            log::info!("{:?} has changed", self.config_path);
            self.config_toml = config;
            self.problem = None;
        }
        Ok(changed)
    }

    pub fn write_back(&mut self) -> Result<(), io::Error> {
        let result = self.write_to_disk();
        self.problem = result.as_ref().err().map(|e| {
            format!(
                "{} cannot be written ({e}), so changes you make are lost when Mousehole quits. \
                 Check that the disk has free space and that the file is not write-protected.",
                self.config_path.display()
            )
        });
        result
    }

    fn write_to_disk(&mut self) -> Result<(), io::Error> {
        log::debug!("writing config to {:?}", self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let new_config = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        // TODO: keep the comments that the user wrote in the file

        if !self.config_dir.exists() {
            fs::create_dir_all(&self.config_dir)?;
            if let Err(e) = self.watch() {
                log::warn!("failed to watch {:?}: {e}", self.config_dir);
            }
        }
        keep_unreadable_config(&self.config_path);
        // This is reported as a change as well. `read_from_disk` then finds the settings in use.
        replace_file(&self.config_path, &new_config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;
    use std::pin::pin;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mousehole-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The file may come from another version, with settings that do not exist here.
    #[test]
    fn unknown_settings_are_ignored() {
        let config: ConfigToml = toml::from_str(
            r#"
            port = 4343
            old_setting = true
            [[clients]]
            hostname = "thorium"
            host_name = "thorium"
            "#,
        )
        .unwrap();
        assert_eq!(config.port, Some(4343));
        assert_eq!(
            config.clients.unwrap()[0].hostname.as_deref(),
            Some("thorium")
        );
    }

    /// A configuration in `dir` that does not watch the file. Events come from the sender.
    fn test_config(
        dir: &Path,
    ) -> (
        Config,
        tokio::sync::mpsc::Sender<Result<notify::Event, notify::Error>>,
    ) {
        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let config = Config {
            args: Args::parse_from(["mousehole"]),
            cert_path: dir.join(CERT_FILE_NAME),
            config_path: dir.join(CONFIG_FILE_NAME),
            config_dir: dir.to_owned(),
            config_toml: None,
            watcher: notify::recommended_watcher(|_| {}).unwrap(),
            watch_rx,
            problem: None,
        };
        (config, tx)
    }

    #[tokio::test]
    async fn only_new_contents_are_reported() {
        let dir = scratch_dir("changed");
        let (mut config, tx) = test_config(&dir);
        let config_path = config.config_path.clone();
        let created = notify::Event::new(EventKind::Create(notify::event::CreateKind::File))
            .add_path(config_path.clone());

        // none of these may panic or count as a change
        tx.try_send(Err(notify::Error::generic("test"))).unwrap();
        tx.try_send(Ok(created.clone())).unwrap(); // the file does not exist
        assert!(poll!(pin!(config.changed())).is_pending());

        fs::write(&config_path, "port = [").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert_eq!(config.changed().await, ConfigChange::Problem);
        assert!(config.problem().unwrap().contains("line 1"));
        tx.try_send(Ok(created.clone())).unwrap();
        assert!(poll!(pin!(config.changed())).is_pending());

        fs::write(&config_path, "port = 4343").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert_eq!(config.changed().await, ConfigChange::Settings);
        assert_eq!(config.port(), 4343);
        assert_eq!(config.problem(), None);

        // a mistake that is undone again
        fs::write(&config_path, "port = [").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert_eq!(config.changed().await, ConfigChange::Problem);
        fs::write(&config_path, "port = 4343").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert_eq!(config.changed().await, ConfigChange::Problem);
        assert_eq!(config.problem(), None);

        tx.try_send(Ok(created)).unwrap();
        assert!(poll!(pin!(config.changed())).is_pending());
        fs::remove_dir_all(dir).unwrap();
    }

    /// With the real watcher: the ways in which other programs save a file.
    #[tokio::test]
    async fn edits_by_other_programs_are_noticed() {
        let dir = scratch_dir("watch");
        let (mut config, tx) = test_config(&dir);
        let path = config.config_path.clone();
        fs::write(&path, "").unwrap();
        config.watcher = notify::recommended_watcher(move |event| {
            let _ = tx.blocking_send(event);
        })
        .unwrap();
        config.watch().unwrap();

        let in_place = |text: &str| fs::write(&path, text).unwrap();
        let rename = |text: &str| {
            let other = dir.join("sedXYZ");
            fs::write(&other, text).unwrap();
            fs::rename(other, &path).unwrap();
        };
        for port in 1..=4 {
            let text = format!("port = {port}");
            if port % 2 == 0 {
                rename(&text);
            } else {
                in_place(&text);
            }
            tokio::time::timeout(std::time::Duration::from_secs(10), config.changed())
                .await
                .expect("the change was not noticed");
            assert_eq!(config.port(), port);
            // watching continues after a save, and the save itself is not taken for a change
            config.set_clients(config.clients());
            config.set_authorized_keys(Default::default());
            config.write_back().unwrap();
            let own = tokio::time::timeout(std::time::Duration::from_millis(300), config.changed());
            assert!(own.await.is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clients_are_the_same_after_saving() {
        let dir = scratch_dir("clients");
        let (mut config, _tx) = test_config(&dir);
        let fingerprint = vec!["ab"; 32].join(":");
        let toml = format!(
            "[[clients]]\nhostname = \"a\"\nfingerprint = \"{}\"\n\n[[clients]]\nhostname = \"b\"\n",
            fingerprint.to_uppercase()
        );
        fs::write(&config.config_path, toml).unwrap();
        assert!(config.read_from_disk().unwrap());
        config.set_clients(config.clients());
        config.write_back().unwrap();

        config.config_toml = None;
        assert!(config.read_from_disk().unwrap());
        let fingerprints: Vec<_> = config
            .clients()
            .into_iter()
            .map(|c| c.fingerprint)
            .collect();
        assert_eq!(fingerprints, [Some(fingerprint), None]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pointer_speeds_are_saved_unless_they_are_the_default() {
        let dir = scratch_dir("speed");
        let (mut config, _tx) = test_config(&dir);
        let toml = "pointer_speed = 5\n[[clients]]\npointer_speed = 2000\n[[clients]]\n";
        fs::write(&config.config_path, toml).unwrap();
        assert!(config.read_from_disk().unwrap());
        assert_eq!(
            (config.pointer_speed(), config.pointer_speed_changed_at()),
            (10, 0)
        );
        let speeds: Vec<_> = config.clients().iter().map(|c| c.pointer_speed).collect();
        assert_eq!(speeds, [1000, 100]);

        let mut save = |percent, changed_at| {
            let mut clients = config.clients();
            clients.truncate(1);
            clients[0].pointer_speed = percent;
            clients[0].pointer_speed_changed_at = changed_at;
            config.set_clients(clients);
            config.set_pointer_speed(percent, changed_at);
            config.write_back().unwrap();
            config.read_from_disk().unwrap();
            assert_eq!(config.pointer_speed(), percent);
            assert_eq!(config.pointer_speed_changed_at(), changed_at);
            assert_eq!(config.clients()[0].pointer_speed, percent);
            assert_eq!(config.clients()[0].pointer_speed_changed_at, changed_at);
            fs::read_to_string(&config.config_path).unwrap()
        };
        assert_eq!(save(150, 7).matches("pointer_speed = 150").count(), 2);
        // going back to the default is a choice as well, and has to win over an older one
        let text = save(100, 8);
        assert!(!text.contains("pointer_speed ="));
        assert_eq!(text.matches("pointer_speed_changed_at = 8").count(), 2);
        assert!(!save(100, 0).contains("pointer_speed"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_file_is_kept_when_it_is_overwritten() {
        let dir = scratch_dir("invalid");
        let (mut config, _tx) = test_config(&dir);
        let invalid = dir.join("config.toml.invalid");
        config.write_back().unwrap();
        config.write_back().unwrap();
        assert!(!invalid.exists());

        fs::write(&config.config_path, "port = [").unwrap();
        config.write_back().unwrap();
        assert_eq!(fs::read_to_string(&invalid).unwrap(), "port = [");
        assert!(ConfigToml::new(&config.config_path).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failure_to_save_is_a_problem_until_it_works_again() {
        let dir = scratch_dir("unwritable");
        let (mut config, _tx) = test_config(&dir);
        fs::create_dir(&config.config_path).unwrap(); // a folder cannot be written to
        assert!(config.write_back().is_err());
        assert!(config.problem().unwrap().contains("cannot be written"));

        fs::remove_dir(&config.config_path).unwrap();
        config.write_back().unwrap();
        assert_eq!(config.problem(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_links_and_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let dir = scratch_dir("replace");
        let (link, target) = (dir.join("config.toml"), dir.join("dotfile.toml"));
        fs::write(&target, "old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &link).unwrap();
        let inode = fs::metadata(&target).unwrap().ino();

        replace_file(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        let metadata = fs::metadata(&target).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_ne!(metadata.ino(), inode, "the file was written in place");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "nothing is left");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shortcuts_are_the_same_after_saving() {
        let mut toml = ConfigToml::default();
        let mut settings = ShortcutSettings {
            game_mode: None,
            home: Some("Ctrl+Alt+M".parse().unwrap()),
            ..Default::default()
        };
        settings
            .positions
            .insert(Slot::new(2, -1), "F14".parse().unwrap());
        toml.shortcuts = Some(TomlShortcuts::new(&settings, 5));
        let text = toml::to_string_pretty(&toml).unwrap();
        assert!(text.contains("game_mode = \"\""), "{text}");
        let read: ConfigToml = toml::from_str(&text).unwrap();
        assert_eq!(ShortcutSettings::from(&read.shortcuts.unwrap()), settings);
    }

    #[test]
    fn missing_shortcuts_are_the_defaults() {
        let read: ConfigToml = toml::from_str("[shortcuts]\nhome = \"F13\"").unwrap();
        let settings = ShortcutSettings::from(&read.shortcuts.unwrap());
        assert_eq!(settings.home, Some("F13".parse().unwrap()));
        assert_eq!(settings.game_mode, ShortcutSettings::default().game_mode);
        assert!(settings.enabled);
        assert_eq!(settings.scheme, ShortcutScheme::Computer);
        // the middle follows the shortcut that was chosen for this computer
        assert_eq!(
            settings.positions.get(&Slot::MIDDLE),
            settings.home.as_ref()
        );
        assert_eq!(settings.positions.len(), 5);
    }

    fn shortcuts_of(text: &str) -> ShortcutSettings {
        let read: ConfigToml = toml::from_str(&format!("[shortcuts]\n{text}")).unwrap();
        ShortcutSettings::from(&read.shortcuts.unwrap())
    }

    #[test]
    fn shortcuts_for_edges_from_an_older_file_stay_in_use() {
        let settings = shortcuts_of("left = \"F13\"\nhome = \"F15\"");
        assert_eq!(settings.scheme, ShortcutScheme::Position);
        assert!(!settings.shared_desk_map);
        let expected = [(Slot::LEFT, "F13"), (Slot::MIDDLE, "F15")];
        let expected = expected.map(|(slot, s)| (slot, s.parse().unwrap()));
        assert_eq!(settings.positions, BTreeMap::from(expected));
        // and stay so after saving
        let toml = ConfigToml {
            shortcuts: Some(TomlShortcuts::new(&settings, 0)),
            ..Default::default()
        };
        let read: ConfigToml = toml::from_str(&toml::to_string_pretty(&toml).unwrap()).unwrap();
        assert_eq!(ShortcutSettings::from(&read.shortcuts.unwrap()), settings);
    }

    #[test]
    fn chosen_positions_come_with_defaults_and_the_shared_map() {
        let settings = shortcuts_of("scheme = \"position\"\nleft = \"Ctrl+Alt+Up\"\nright = \"\"");
        assert!(settings.shared_desk_map);
        let at = |slot| settings.positions.get(&slot).map(ToString::to_string);
        assert_eq!(at(Slot::LEFT).as_deref(), Some("Ctrl+Alt+Up"));
        assert_eq!(at(Slot::RIGHT), None);
        // its default is taken
        assert_eq!(at(Slot::TOP), None);
        assert_eq!(at(Slot::BOTTOM).as_deref(), Some("Ctrl+Alt+Down"));
        assert!(!shortcuts_of("scheme = \"position\"\nshared_desk_map = false").shared_desk_map);
    }

    #[test]
    fn places_further_out_can_be_given_in_the_file() {
        let settings = shortcuts_of("[shortcuts.slots]\n\"1,-1\" = \"F13\"");
        assert_eq!(
            settings.positions.get(&Slot::new(1, -1)),
            Some(&"F13".parse().unwrap())
        );
        // it is not one of the edges of an older file
        assert_eq!(settings.scheme, ShortcutScheme::Computer);
    }

    #[test]
    fn a_place_further_away_is_saved_with_an_edge_for_older_builds() {
        let save = |text: &str| {
            let client: TomlClient = toml::from_str(text).unwrap();
            let client = ConfigClient::from(client);
            let slot = client.slot;
            (slot, toml::to_string(&TomlClient::from(client)).unwrap())
        };
        // a file from before slots
        let (slot, text) = save("position = \"right\"");
        assert_eq!(slot, Slot::new(1, 0));
        assert!(!text.contains("slot"), "{text}");

        let (slot, text) = save("position = \"left\"\nslot = [2, -1]");
        assert_eq!(slot, Slot::new(2, -1));
        assert!(text.contains("position = \"right\""), "{text}");
        assert!(text.contains("slot = [2, -1]"), "{text}");

        // the middle is this computer
        assert_eq!(save("slot = [0, 0]").0, Slot::new(-1, 0));
    }
}
