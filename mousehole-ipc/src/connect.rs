//! Blocking connection to the daemon, used by the window.

use crate::{ConnectionError, FrontendEvent, FrontendRequest, IpcError, messages::encode_line};
use std::{
    io::{self, BufReader, Lines, prelude::*},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::net::TcpStream as IpcStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream as IpcStream;

pub struct FrontendEventReader {
    lines: Lines<BufReader<IpcStream>>,
}

pub struct FrontendRequestWriter {
    stream: IpcStream,
}

impl FrontendEventReader {
    /// Blocks until the next event. `None` means the daemon closed the connection.
    pub fn next_event(&mut self) -> Option<Result<FrontendEvent, IpcError>> {
        let line = self.lines.next()?;
        Some(
            line.map_err(IpcError::from)
                .and_then(|line| Ok(serde_json::from_str(&line)?)),
        )
    }
}

impl FrontendRequestWriter {
    pub fn request(&mut self, request: FrontendRequest) -> Result<(), io::Error> {
        let line = encode_line(&request);
        log::debug!("requesting: {}", line.trim_end());
        self.stream.write_all(line.as_bytes())
    }
}

/// Connect to the service, waiting up to `timeout` for it to be running.
pub fn connect(
    timeout: Duration,
) -> Result<(FrontendEventReader, FrontendRequestWriter), ConnectionError> {
    split(wait_for_service(timeout)?)
}

/// Whether a daemon is already running, found out by connecting to its socket.
pub fn is_service_running() -> bool {
    open().is_ok()
}

#[cfg(unix)]
fn open() -> Result<IpcStream, ConnectionError> {
    Ok(IpcStream::connect(crate::default_socket_path()?)?)
}

#[cfg(windows)]
fn open() -> Result<IpcStream, ConnectionError> {
    Ok(IpcStream::connect(crate::paths::IPC_ADDR)?)
}

fn split(
    stream: IpcStream,
) -> Result<(FrontendEventReader, FrontendRequestWriter), ConnectionError> {
    let lines = BufReader::new(stream.try_clone()?).lines();
    Ok((
        FrontendEventReader { lines },
        FrontendRequestWriter { stream },
    ))
}

fn wait_for_service(timeout: Duration) -> Result<IpcStream, ConnectionError> {
    let give_up = Instant::now() + timeout;
    let mut back_off = BackOff::default();
    loop {
        match open() {
            // the daemon has not created its socket yet
            Err(ConnectionError::Io(_)) if Instant::now() < give_up => {
                thread::sleep(back_off.next_delay())
            }
            Err(ConnectionError::Io(_)) => return Err(ConnectionError::Timeout),
            result => return result,
        }
    }
}

/// Delays between connection attempts, doubling from 20 ms up to one second.
pub(crate) struct BackOff(Duration);

impl Default for BackOff {
    fn default() -> Self {
        Self(Duration::from_millis(10))
    }
}

impl BackOff {
    pub(crate) fn next_delay(&mut self) -> Duration {
        self.0 = self.0.saturating_mul(2).min(Duration::from_secs(1));
        self.0
    }
}
