//! Where Mousehole keeps its configuration and how a frontend reaches the daemon.

use std::{
    env::{self, VarError},
    path::PathBuf,
};
use thiserror::Error;

const APP_DIR: &str = "mousehole";

#[cfg(unix)]
const SOCKET_NAME: &str = "mousehole.sock";

/// tokio has no Unix sockets on Windows, so the daemon listens on loopback TCP there. Unlike the
/// Unix socket, which only its owner can open, every program on the computer can connect to it.
#[cfg(windows)]
pub(crate) const IPC_ADDR: &str = "127.0.0.1:5253";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

/// The per-user directory that application configuration folders live in.
pub fn config_base_dir() -> Result<PathBuf, VarError> {
    #[cfg(unix)]
    let (configured, home) = ("XDG_CONFIG_HOME", "HOME");
    #[cfg(not(unix))]
    let (configured, home) = ("LOCALAPPDATA", "USERPROFILE");
    match env::var(configured) {
        Ok(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => Ok(PathBuf::from(env::var(home)?).join(".config")),
    }
}

/// The folder holding `config.toml`, the certificate and the theme preference.
pub fn config_dir() -> Result<PathBuf, VarError> {
    Ok(config_base_dir()?.join(APP_DIR))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(PathBuf::from(runtime_dir).join(SOCKET_NAME))
}

#[cfg(target_os = "macos")]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Caches")
        .join(SOCKET_NAME))
}
