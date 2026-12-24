//! The daemon's end of the channel.

use futures::{Stream, StreamExt, stream::SelectAll};
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    io::ErrorKind,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio_stream::wrappers::LinesStream;

#[cfg(windows)]
use tokio::net::{TcpListener as IpcListener, TcpStream as IpcStream};
#[cfg(unix)]
use tokio::net::{UnixListener as IpcListener, UnixStream as IpcStream};

use crate::{
    FrontendEvent, FrontendRequest, IpcError, IpcListenerCreationError, messages::encode_line,
};

/// How long a frontend may take to accept an event. One that has stopped reading would otherwise
/// block the daemon's event loop, and with it the way back from a controlled computer.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// Accepts frontends, yields their requests and broadcasts events to them.
///
/// Yields a [`FrontendRequest::Sync`] of its own whenever a frontend connects, so that the
/// daemon sends it the current state.
pub struct AsyncFrontendListener {
    listener: IpcListener,
    #[cfg(unix)]
    socket_path: PathBuf,
    requests: SelectAll<RequestStream>,
    tx_streams: Vec<WriteHalf<IpcStream>>,
}

impl AsyncFrontendListener {
    pub async fn new() -> Result<Self, IpcListenerCreationError> {
        #[cfg(unix)]
        return Self::bind_to(crate::default_socket_path()?).await;
        #[cfg(windows)]
        {
            let bound = IpcListener::bind(crate::paths::IPC_ADDR).await;
            Ok(Self {
                listener: bound.map_err(bind_error)?,
                requests: SelectAll::new(),
                tx_streams: vec![],
            })
        }
    }

    /// Listen on a socket file other than the usual one. For tests that run several daemons.
    #[cfg(unix)]
    pub async fn bind_to(socket_path: PathBuf) -> Result<Self, IpcListenerCreationError> {
        remove_stale_socket(&socket_path).await?;
        Ok(Self {
            listener: IpcListener::bind(&socket_path).map_err(bind_error)?,
            socket_path,
            requests: SelectAll::new(),
            tx_streams: vec![],
        })
    }

    /// Sends an event to every connected frontend. Disconnects those that are gone or do not read
    /// what they are sent.
    pub async fn broadcast(&mut self, notify: FrontendEvent) {
        let line = encode_line(&notify);
        let mut i = 0;
        while i < self.tx_streams.len() {
            let stream = &mut self.tx_streams[i];
            match tokio::time::timeout(SEND_TIMEOUT, stream.write_all(line.as_bytes())).await {
                Ok(Ok(())) => i += 1,
                result => {
                    if result.is_err() {
                        log::warn!("disconnecting a frontend that does not read its events");
                    }
                    // the other half of the stream keeps the socket open
                    let _ = stream.shutdown().await;
                    self.tx_streams.swap_remove(i);
                }
            }
        }
    }
}

fn bind_error(error: std::io::Error) -> IpcListenerCreationError {
    match error.kind() {
        ErrorKind::AddrInUse => IpcListenerCreationError::AlreadyRunning,
        _ => IpcListenerCreationError::Bind(error),
    }
}

/// Removes the socket file of a daemon that is no longer running, which would prevent binding.
#[cfg(unix)]
async fn remove_stale_socket(
    socket_path: &std::path::Path,
) -> Result<(), IpcListenerCreationError> {
    if !socket_path.exists() {
        return Ok(());
    }
    match IpcStream::connect(socket_path).await {
        Ok(_) => Err(IpcListenerCreationError::AlreadyRunning),
        Err(e) => {
            log::debug!("{socket_path:?}: {e} - removing left behind socket");
            let _ = std::fs::remove_file(socket_path);
            Ok(())
        }
    }
}

#[cfg(unix)]
impl Drop for AsyncFrontendListener {
    fn drop(&mut self) {
        log::debug!("remove socket: {:?}", self.socket_path);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Stream for AsyncFrontendListener {
    type Item = Result<FrontendRequest, IpcError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // `Ready(None)` only means that no frontend is connected at the moment
        if let Poll::Ready(Some(request)) = self.requests.poll_next_unpin(cx) {
            return Poll::Ready(Some(request));
        }
        let mut sync = false;
        while let Poll::Ready(Ok((stream, _))) = self.listener.poll_accept(cx) {
            let (rx, tx) = tokio::io::split(stream);
            self.requests.push(RequestStream::new(rx));
            self.tx_streams.push(tx);
            sync = true;
        }
        if sync {
            Poll::Ready(Some(Ok(FrontendRequest::Sync)))
        } else {
            Poll::Pending
        }
    }
}

/// The requests of one connection.
///
/// Ends if the first line is not a request. On Windows the channel is a TCP port on localhost,
/// which any website can make the browser send an HTTP request to. Without this check the HTTP
/// headers would be skipped as invalid and a request hidden in the body would be carried out,
/// for example one that authorizes the attacker's certificate.
struct RequestStream {
    lines: LinesStream<BufReader<ReadHalf<IpcStream>>>,
    state: RequestStreamState,
}

#[derive(PartialEq)]
enum RequestStreamState {
    ExpectFirst,
    Accepted,
    Rejected,
}

impl RequestStream {
    fn new(rx: ReadHalf<IpcStream>) -> Self {
        Self {
            lines: LinesStream::new(BufReader::new(rx).lines()),
            state: RequestStreamState::ExpectFirst,
        }
    }
}

impl Stream for RequestStream {
    type Item = Result<FrontendRequest, IpcError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.state == RequestStreamState::Rejected {
            return Poll::Ready(None);
        }
        let line = match ready!(self.lines.poll_next_unpin(cx)) {
            Some(Ok(line)) => line,
            Some(Err(e)) => {
                log::debug!("frontend connection failed: {e}");
                return Poll::Ready(None);
            }
            None => return Poll::Ready(None),
        };
        let request = serde_json::from_str(&line).map_err(IpcError::from);
        if self.state == RequestStreamState::ExpectFirst {
            self.state = match request {
                Ok(_) => RequestStreamState::Accepted,
                Err(_) => RequestStreamState::Rejected,
            };
        }
        Poll::Ready(Some(request))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn listener(name: &str) -> AsyncFrontendListener {
        let socket_path =
            std::env::temp_dir().join(format!("mousehole-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket_path);
        AsyncFrontendListener {
            listener: IpcListener::bind(&socket_path).unwrap(),
            socket_path,
            requests: SelectAll::new(),
            tx_streams: vec![],
        }
    }

    async fn next_request(
        listener: &mut AsyncFrontendListener,
    ) -> Option<Result<FrontendRequest, IpcError>> {
        tokio::time::timeout(Duration::from_millis(200), listener.next())
            .await
            .ok()
            .flatten()
    }

    /// Larger than a socket buffer, so it cannot be written in one go.
    #[tokio::test]
    async fn broadcasts_large_events_completely() {
        let mut listener = listener("large");
        let mut frontend = IpcStream::connect(&listener.socket_path).await.unwrap();
        listener.next().await;

        let event = FrontendEvent::FilesSendFailed("x".repeat(4 << 20));
        let expected = encode_line(&event);
        let mut received = vec![0; expected.len()];
        let (_, read) = tokio::join!(
            listener.broadcast(event),
            tokio::time::timeout(Duration::from_secs(10), frontend.read_exact(&mut received)),
        );
        read.expect("the whole event arrives").unwrap();
        assert!(received == expected.as_bytes());
    }

    #[tokio::test]
    async fn a_frontend_that_does_not_read_is_disconnected() {
        let mut listener = listener("stuck");
        let mut frontend = IpcStream::connect(&listener.socket_path).await.unwrap();
        listener.next().await;

        let event = FrontendEvent::FilesSendFailed("x".repeat(4 << 20));
        tokio::time::timeout(SEND_TIMEOUT * 3, listener.broadcast(event))
            .await
            .expect("broadcast must not wait for the frontend");
        assert!(listener.tx_streams.is_empty());

        // what was sent before can still be read, then the connection ends
        let mut received = Vec::new();
        let read = frontend.read_to_end(&mut received);
        tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("the connection is closed")
            .unwrap();
    }

    #[tokio::test]
    async fn ignores_requests_inside_an_http_request() {
        let mut listener = listener("http");
        let mut browser = IpcStream::connect(&listener.socket_path).await.unwrap();
        let body = encode_line(&FrontendRequest::AuthorizeKey("x".into(), "ab:cd".into()));
        let http = format!("POST / HTTP/1.1\r\nHost: 127.0.0.1:5253\r\n\r\n{body}");
        browser.write_all(http.as_bytes()).await.unwrap();

        let sync = next_request(&mut listener).await;
        assert!(matches!(sync, Some(Ok(FrontendRequest::Sync))));
        assert!(matches!(next_request(&mut listener).await, Some(Err(_))));
        assert!(next_request(&mut listener).await.is_none());
    }

    #[tokio::test]
    async fn an_unknown_request_does_not_end_the_connection() {
        let mut listener = listener("unknown");
        let mut frontend = IpcStream::connect(&listener.socket_path).await.unwrap();
        let lines = "{\"Ping\":1}\n\"Unknown\"\n{\"Ping\":2}\n";
        frontend.write_all(lines.as_bytes()).await.unwrap();

        let sync = next_request(&mut listener).await;
        assert!(matches!(sync, Some(Ok(FrontendRequest::Sync))));
        let first = next_request(&mut listener).await;
        assert!(matches!(first, Some(Ok(FrontendRequest::Ping(1)))));
        assert!(matches!(next_request(&mut listener).await, Some(Err(_))));
        let last = next_request(&mut listener).await;
        assert!(matches!(last, Some(Ok(FrontendRequest::Ping(2)))));
    }
}
