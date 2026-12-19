//! The command line and the configuration file.

use crate::capture_test::TestCaptureArgs;
use crate::crypto;
use crate::emulation_test::TestEmulationArgs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env::VarError;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, io};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use mousehole_cli::CliArgs;
use mousehole_ipc::{DEFAULT_PORT, Position};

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
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    activate_on_startup: Option<bool>,
    enter_hook: Option<String>,
    leave_hook: Option<String>,
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }
}

#[derive(Parser, Debug)]
#[command(author, version=build::CLAP_LONG_VERSION, about, long_about = None)]
struct Args {
    /// the listen port for mousehole
    #[arg(short, long)]
    port: Option<u16>,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// whether to auto-accept incoming files or prompt before accepting them
    #[arg(long)]
    accept_files: Option<AcceptFiles>,

    /// subcommands
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// test input emulation
    TestEmulation(TestEmulationArgs),
    /// test input capture
    TestCapture(TestCaptureArgs),
    /// Control Mousehole from the command line
    Cli(CliArgs),
    /// run in daemon mode
    Daemon,
}

/// What to do with files received from an authorized peer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum AcceptFiles {
    /// save received files right away
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// ask before saving received files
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
    /// the (optional) toml config and it's path
    config_toml: Option<ConfigToml>,
    // filesystem watcher
    watcher: notify::RecommendedWatcher,
    // channel for filesystem events
    watch_rx: tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>,
}

pub struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub active: bool,
    pub enter_hook: Option<String>,
    pub leave_hook: Option<String>,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let enter_hook = toml.enter_hook;
        let leave_hook = toml.leave_hook;
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        Self {
            ips,
            hostname,
            port,
            pos,
            active,
            enter_hook,
            leave_hook,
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
        let position = Some(client.pos);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let enter_hook = client.enter_hook;
        let leave_hook = client.leave_hook;
        Self {
            hostname,
            ips,
            port,
            position,
            activate_on_startup,
            enter_hook,
            leave_hook,
        }
    }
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

/// Folder used by Lan Mouse, and by Mousehole before it had its own.
const LEGACY_CONFIG_DIR: &str = "lan-mouse";

/// Files taken over from [`LEGACY_CONFIG_DIR`], with their names here. Keeping the
/// certificate means other computers still recognise this one after the move.
const LEGACY_FILES: [(&str, &str); 3] = [
    ("config.toml", CONFIG_FILE_NAME),
    ("lan-mouse.pem", CERT_FILE_NAME),
    ("gtk-theme", "gtk-theme"),
];

/// Copy an existing configuration into `dir` the first time Mousehole runs, leaving
/// the original alone. Does nothing once `dir` exists.
fn import_legacy_config(legacy_dir: &Path, dir: &Path) -> Result<(), io::Error> {
    if dir.exists() || !legacy_dir.join("config.toml").exists() {
        return Ok(());
    }
    // Fill a temporary folder and rename it, so that an interrupted copy cannot
    // leave a half-filled folder that later runs would accept.
    let partial = dir.with_extension("import");
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    fs::create_dir_all(&partial)?;
    for (from, to) in LEGACY_FILES {
        let from = legacy_dir.join(from);
        if from.exists() {
            fs::copy(from, partial.join(to))?;
        }
    }
    let cert = partial.join(CERT_FILE_NAME);
    if cert.exists() {
        crypto::restrict_key_file_permissions(&cert)?;
    }
    fs::rename(&partial, dir)?;
    log::info!("imported the configuration in {legacy_dir:?} into {dir:?}");
    Ok(())
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

impl Config {
    pub fn new() -> Result<Self, ConfigError> {
        let args = Args::parse();

        let default_dir = mousehole_ipc::config_dir()?;
        let legacy_dir = mousehole_ipc::config_base_dir()?.join(LEGACY_CONFIG_DIR);
        if let Err(e) = import_legacy_config(&legacy_dir, &default_dir) {
            log::warn!("could not import the configuration in {legacy_dir:?}: {e}");
        }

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

        let config_toml = match ConfigToml::new(&config_path) {
            Err(e) => {
                log::warn!("{config_path:?}: {e}");
                log::warn!("Continuing without config file ...");
                None
            }
            Ok(c) => Some(c),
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
        };
        config.watch()?;
        Ok(config)
    }

    fn watch(&mut self) -> Result<(), notify::Error> {
        self.watcher
            .watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        Ok(())
    }

    fn unwatch(&mut self) -> Result<(), notify::Error> {
        self.watcher.unwatch(&self.config_dir)?;
        Ok(())
    }

    /// Wait until the configuration file has new contents, which are then in use.
    pub async fn changed(&mut self) {
        loop {
            let event = match self.watch_rx.recv().await.expect("channel closed") {
                Ok(event) => event,
                Err(e) => {
                    log::warn!("failed to watch {:?}: {e}", self.config_dir);
                    continue;
                }
            };
            if !event.paths.contains(&self.config_path)
                || !matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Data(_))
                )
            {
                continue;
            }
            match self.read_from_disk() {
                Ok(true) => return,
                Ok(false) => {}
                // some editors remove the file and create it again when saving
                Err(e) => log::warn!("{:?}: {e}", self.config_path),
            }
        }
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

    /// set whether local clipboard changes are sent to peers automatically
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

    /// set configured clients
    pub fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        self.toml_mut().clients = Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        self.toml_mut().authorized_fingerprints = Some(fingerprints);
    }

    /// set the listen port
    pub fn set_port(&mut self, port: u16) {
        self.toml_mut().port = Some(port);
    }

    fn toml_mut(&mut self) -> &mut ConfigToml {
        self.config_toml.get_or_insert_default()
    }

    fn read_from_disk(&mut self) -> Result<bool, io::Error> {
        log::info!("reading config from {:?}", self.config_path);

        let current_config = fs::read_to_string(&self.config_path)?;
        let current_config = match current_config.parse::<DocumentMut>() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("{:?} {e}", self.config_path());
                return Ok(false);
            }
        };
        let mut changed = false;
        match toml_edit::de::from_document::<ConfigToml>(current_config) {
            Ok(current_config) => {
                changed = self
                    .config_toml
                    .as_ref()
                    .is_none_or(|c| c != &current_config);
                self.config_toml.replace(current_config);
            }
            Err(e) => log::warn!("{:?} {e}", self.config_path()),
        };
        if changed {
            log::info!("config changed");
        } else {
            log::info!("config unchanged");
        }
        Ok(changed)
    }

    pub fn write_back(&mut self) -> Result<(), io::Error> {
        log::info!("writing config to {:?}", self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let new_config = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        /*
         * TODO merge with current config file to preserve comments
         * => eventually we might want to split this up into clients configured
         * via the config file and clients managed through the GUI / frontend.
         * The latter should be saved to $XDG_DATA_HOME instead of $XDG_CONFIG_HOME,
         * and clients configured through .config could be made permanent.
         * For now we just override the config file.
         */

        let _ = self.unwatch();
        /* write new config to file */
        if let Some(p) = self.config_path().parent() {
            fs::create_dir_all(p)?;
        }
        {
            let mut f = File::create(self.config_path())?;
            f.write_all(new_config.as_bytes())?;
            f.sync_all()?;
        }

        let _ = self.watch();

        Ok(())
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

    /// Files written by older versions contain settings that do not exist any more.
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

    #[tokio::test]
    async fn only_new_contents_are_reported() {
        let dir = scratch_dir("changed");
        let config_path = dir.join(CONFIG_FILE_NAME);
        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let mut config = Config {
            args: Args::parse_from(["mousehole"]),
            cert_path: dir.join(CERT_FILE_NAME),
            config_path: config_path.clone(),
            config_dir: dir.clone(),
            config_toml: None,
            watcher: notify::recommended_watcher(|_| {}).unwrap(),
            watch_rx,
        };
        let created = notify::Event::new(EventKind::Create(notify::event::CreateKind::File))
            .add_path(config_path.clone());

        // none of these may panic or count as a change
        tx.try_send(Err(notify::Error::generic("test"))).unwrap();
        tx.try_send(Ok(created.clone())).unwrap(); // the file does not exist
        assert!(poll!(pin!(config.changed())).is_pending());

        fs::write(&config_path, "port = [").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert!(poll!(pin!(config.changed())).is_pending());

        fs::write(&config_path, "port = 4343").unwrap();
        tx.try_send(Ok(created.clone())).unwrap();
        assert!(poll!(pin!(config.changed())).is_ready());
        assert_eq!(config.port(), 4343);

        tx.try_send(Ok(created)).unwrap();
        assert!(poll!(pin!(config.changed())).is_pending());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn imports_legacy_config_and_certificate_once() {
        let base = scratch_dir("import");
        let (legacy, dir) = (base.join("lan-mouse"), base.join("mousehole"));
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("config.toml"), "port = 4343").unwrap();
        fs::write(legacy.join("lan-mouse.pem"), "key").unwrap();

        import_legacy_config(&legacy, &dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(CONFIG_FILE_NAME)).unwrap(),
            "port = 4343"
        );
        assert_eq!(fs::read_to_string(dir.join(CERT_FILE_NAME)).unwrap(), "key");
        assert!(legacy.join("lan-mouse.pem").exists());

        fs::write(dir.join(CONFIG_FILE_NAME), "port = 5000").unwrap();
        import_legacy_config(&legacy, &dir).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(CONFIG_FILE_NAME)).unwrap(),
            "port = 5000"
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn imported_certificate_stays_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch_dir("import-mode");
        let (legacy, dir) = (base.join("lan-mouse"), base.join("mousehole"));
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("config.toml"), "").unwrap();
        fs::write(legacy.join("lan-mouse.pem"), "key").unwrap();
        fs::set_permissions(
            legacy.join("lan-mouse.pem"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        import_legacy_config(&legacy, &dir).unwrap();
        let mode = fs::metadata(dir.join(CERT_FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn nothing_to_import_creates_no_folder() {
        let base = scratch_dir("no-import");
        import_legacy_config(&base.join("lan-mouse"), &base.join("mousehole")).unwrap();
        assert!(!base.join("mousehole").exists());
        fs::remove_dir_all(base).unwrap();
    }
}
