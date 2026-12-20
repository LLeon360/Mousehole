//! The connection of one command to the daemon.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use mousehole_ipc::{
    AsyncFrontendEventReader, AsyncFrontendRequestWriter, ClientConfig, ClientHandle, ClientState,
    FileOffer, FrontendEvent, FrontendRequest, ShelfItem, connect_async,
};

use crate::CliError;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// The daemon answers at once, so it only takes this long if it hangs.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct Daemon {
    events: AsyncFrontendEventReader,
    requests: AsyncFrontendRequestWriter,
}

impl Daemon {
    pub(crate) async fn connect() -> Result<Self, CliError> {
        let (events, requests) = connect_async(Some(CONNECT_TIMEOUT)).await?;
        Ok(Self { events, requests })
    }

    /// Sends a request. Call [`finish`](Self::finish) before exiting, or it may get lost.
    pub(crate) async fn send(&mut self, request: FrontendRequest) -> Result<(), CliError> {
        Ok(self.requests.request(request).await?)
    }

    /// Reads events until `pick` accepts one. Returns `None` after the timeout, or if the daemon
    /// closes the connection.
    pub(crate) async fn wait_for<T>(
        &mut self,
        timeout: Duration,
        mut pick: impl FnMut(FrontendEvent) -> Option<T>,
    ) -> Result<Option<T>, CliError> {
        let search = async {
            while let Some(event) = self.events.next().await {
                if let Some(found) = pick(event?) {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        };
        tokio::time::timeout(timeout, search)
            .await
            .unwrap_or(Ok(None))
    }

    /// Like [`wait_for`](Self::wait_for), for an event that the daemon sends without delay.
    pub(crate) async fn reply<T>(
        &mut self,
        pick: impl FnMut(FrontendEvent) -> Option<T>,
    ) -> Result<T, CliError> {
        self.wait_for(REPLY_TIMEOUT, pick)
            .await?
            .ok_or(CliError::NoResponse)
    }

    /// Waits until the daemon has read all requests sent so far, and passes the events that
    /// arrive in the meantime to `on_event`.
    pub(crate) async fn wait_until_read(
        &mut self,
        mut on_event: impl FnMut(FrontendEvent),
    ) -> Result<(), CliError> {
        let nonce = nonce();
        self.send(FrontendRequest::Ping(nonce)).await?;
        self.reply(|event| match event {
            FrontendEvent::Pong(n) if n == nonce => Some(()),
            event => {
                on_event(event);
                None
            }
        })
        .await
    }

    /// Makes sure that the requests arrive before the program exits. On Windows the daemon is
    /// reached over TCP, and closing that connection discards what it has not read yet.
    pub(crate) async fn finish(&mut self) -> Result<(), CliError> {
        match self.wait_until_read(|_| ()).await {
            Err(CliError::NoResponse) => {
                log::warn!("the Mousehole service did not confirm the request, it may be lost");
                Ok(())
            }
            result => result,
        }
    }

    pub(crate) async fn clients(
        &mut self,
    ) -> Result<Vec<(ClientHandle, ClientConfig, ClientState)>, CliError> {
        self.send(FrontendRequest::Enumerate()).await?;
        self.reply(|event| match event {
            FrontendEvent::Enumerate(clients) => Some(clients),
            _ => None,
        })
        .await
    }

    /// The fingerprint of this computer's certificate. Like [`Self::shelf`], this works once per
    /// command.
    pub(crate) async fn own_fingerprint(&mut self) -> Result<String, CliError> {
        self.reply(|event| match event {
            FrontendEvent::PublicKeyFingerprint(fingerprint) => Some(fingerprint),
            _ => None,
        })
        .await
    }

    /// The entries of the shelf. They are part of the state that the daemon sends on every new
    /// connection, so this works once per command.
    pub(crate) async fn shelf(&mut self) -> Result<Vec<ShelfItem>, CliError> {
        self.reply(|event| match event {
            FrontendEvent::ShelfUpdated(items) => Some(items),
            _ => None,
        })
        .await
    }

    /// The received files that wait for the user to accept them.
    pub(crate) async fn file_offers(&mut self) -> Result<Vec<FileOffer>, CliError> {
        self.send(FrontendRequest::ListFileOffers).await?;
        self.reply(|event| match event {
            FrontendEvent::FileOffers(offers) => Some(offers),
            _ => None,
        })
        .await
    }

    /// Returns `id` if the shelf has such an entry.
    pub(crate) async fn existing_shelf_item(&mut self, id: u64) -> Result<u64, CliError> {
        if self.shelf().await?.iter().any(|item| item.id == id) {
            Ok(id)
        } else {
            Err(CliError::NoSuchShelfItem(id))
        }
    }

    /// Returns `id` if there is such a client. The daemon does not report every request for a
    /// client that does not exist, so a mistyped id would go unnoticed.
    pub(crate) async fn existing_client(
        &mut self,
        id: ClientHandle,
    ) -> Result<ClientHandle, CliError> {
        let clients = self.clients().await?;
        if clients.iter().any(|(handle, _, _)| *handle == id) {
            Ok(id)
        } else {
            Err(CliError::NoSuchClient(id))
        }
    }
}

/// A number that tells our `Pong` from those that answer other frontends, because the daemon
/// sends every event to all of them.
fn nonce() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (u64::from(std::process::id()) << 32)
}
