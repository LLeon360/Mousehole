//! Asynchronous connection to the daemon, used by the command line.

use crate::{
    ConnectionError, FrontendEvent, FrontendRequest, IpcError, connect::BackOff,
    messages::encode_line,
};
use std::{
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use futures::{Stream, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio_stream::wrappers::LinesStream;

#[cfg(windows)]
use tokio::net::TcpStream as IpcStream;
#[cfg(unix)]
use tokio::net::UnixStream as IpcStream;

/// A stream of events that ends when the daemon closes the connection.
pub struct AsyncFrontendEventReader {
    lines: LinesStream<BufReader<ReadHalf<IpcStream>>>,
}

pub struct AsyncFrontendRequestWriter {
    tx: WriteHalf<IpcStream>,
}

impl Stream for AsyncFrontendEventReader {
    type Item = Result<FrontendEvent, IpcError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let line = ready!(self.lines.poll_next_unpin(cx));
        Poll::Ready(line.map(|line| Ok(serde_json::from_str(&line?)?)))
    }
}

impl AsyncFrontendRequestWriter {
    pub async fn request(&mut self, request: FrontendRequest) -> Result<(), IpcError> {
        let line = encode_line(&request);
        log::debug!("requesting: {}", line.trim_end());
        self.tx.write_all(line.as_bytes()).await?;
        Ok(())
    }
}

/// Connect to the service, waiting up to `timeout` for it to be running, or forever if `None`.
pub async fn connect_async(
    timeout: Option<Duration>,
) -> Result<(AsyncFrontendEventReader, AsyncFrontendRequestWriter), ConnectionError> {
    let stream = match timeout {
        Some(duration) => tokio::time::timeout(duration, wait_for_service())
            .await
            .map_err(|_| ConnectionError::Timeout)??,
        None => wait_for_service().await?,
    };
    let (rx, tx) = tokio::io::split(stream);
    let lines = LinesStream::new(BufReader::new(rx).lines());
    Ok((
        AsyncFrontendEventReader { lines },
        AsyncFrontendRequestWriter { tx },
    ))
}

#[cfg(unix)]
async fn open() -> Result<IpcStream, ConnectionError> {
    Ok(IpcStream::connect(crate::default_socket_path()?).await?)
}

#[cfg(windows)]
async fn open() -> Result<IpcStream, ConnectionError> {
    Ok(IpcStream::connect(crate::paths::IPC_ADDR).await?)
}

async fn wait_for_service() -> Result<IpcStream, ConnectionError> {
    let mut back_off = BackOff::default();
    loop {
        match open().await {
            // the daemon has not created its socket yet
            Err(ConnectionError::Io(_)) => tokio::time::sleep(back_off.next_delay()).await,
            result => return result,
        }
    }
}
