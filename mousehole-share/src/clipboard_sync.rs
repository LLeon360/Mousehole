//! Decides which clipboard changes are sent to peers, and applies the ones received from them.

use crate::clipboard::{Clipboard, hash_image, hash_text};
use crate::protocol::{DataMsg, Image, ShelfContent};

/// Whether clipboard changes are sent to peers automatically. Content from peers is always
/// applied.
///
/// Automatic sync also sends copied passwords, which is why a user may want to turn it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardSyncMode {
    /// send every local change
    #[default]
    Auto,
    /// only send when the user asks, see [`crate::ShareManager::sync_clipboard_now`]
    Manual,
}

/// The local clipboard, together with what was last sent to or received from peers.
pub struct ClipboardSync {
    /// `None` if the OS clipboard could not be opened
    clipboard: Option<Clipboard>,
    last_synced: ContentHashes,
    mode: ClipboardSyncMode,
}

/// Hashes of the text and the image that are on the clipboard at the same time.
///
/// Content with a known hash is not sent, which keeps a received item from being sent back.
/// Whenever one of the two changes, the other is recorded as well. Otherwise an application that
/// offers text and an image for one copy would cause two messages, and copying the same text
/// again after an image would look like no change.
#[derive(Debug, Default, PartialEq)]
struct ContentHashes {
    text: Option<u64>,
    image: Option<u64>,
}

impl ClipboardSync {
    pub fn new(clipboard: Option<Clipboard>, mode: ClipboardSyncMode) -> Self {
        Self {
            clipboard,
            last_synced: ContentHashes::default(),
            mode,
        }
    }

    pub fn is_available(&self) -> bool {
        self.clipboard.is_some()
    }

    pub fn mode(&self) -> ClipboardSyncMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ClipboardSyncMode) {
        if self.mode != mode {
            log::info!("clipboard sync mode -> {mode:?}");
            self.mode = mode;
        }
    }

    /// Check the clipboard for a local change and return the message to send, if any. Text goes
    /// first if both text and image changed.
    ///
    /// In manual mode changes are recorded but not returned, so that switching back to automatic
    /// does not send something copied in the meantime.
    pub async fn poll(&mut self) -> Option<DataMsg> {
        let clipboard = self.clipboard.as_ref()?;
        let text = non_empty_text(clipboard).await;
        let text_hash = text.as_deref().map(hash_text);
        let changed = match text {
            Some(text) if text_hash != self.last_synced.text => {
                self.last_synced = ContentHashes {
                    text: text_hash,
                    image: image_hash(clipboard).await,
                };
                DataMsg::ClipboardText(text)
            }
            _ => {
                let (image, hash) = clipboard.get_image().await?;
                if self.last_synced.image == Some(hash) {
                    return None;
                }
                self.last_synced = ContentHashes {
                    text: text_hash,
                    image: Some(hash),
                };
                DataMsg::ClipboardImage(image)
            }
        };
        (self.mode == ClipboardSyncMode::Auto).then_some(changed)
    }

    /// Read the clipboard because the user asked to send it, text before image. The result counts
    /// as synced, so the next [`Self::poll`] does not send it again.
    pub async fn read(&mut self) -> Option<ShelfContent> {
        let Some(clipboard) = &self.clipboard else {
            log::warn!("cannot read the clipboard: clipboard unavailable");
            return None;
        };
        if let Some(text) = non_empty_text(clipboard).await {
            self.last_synced = ContentHashes {
                text: Some(hash_text(&text)),
                image: image_hash(clipboard).await,
            };
            return Some(ShelfContent::Text(text));
        }
        let (image, hash) = clipboard.get_image().await?;
        self.last_synced = ContentHashes {
            text: None,
            image: Some(hash),
        };
        Some(ShelfContent::Image(image))
    }

    /// Put text from a peer on the clipboard. Returns false if it was already there or could not
    /// be written.
    pub async fn receive_text(&mut self, text: String) -> bool {
        if self.last_synced.text == Some(hash_text(&text)) {
            return false;
        }
        self.write(ShelfContent::Text(text)).await
    }

    /// Put an image from a peer on the clipboard. Returns false if it was already there, is
    /// malformed or could not be written.
    pub async fn receive_image(&mut self, image: Image) -> bool {
        if !image.is_well_formed() {
            log::warn!(
                "dropping a {}x{} clipboard image with {} bytes",
                image.width,
                image.height,
                image.rgba.len()
            );
            return false;
        }
        if self.last_synced.image == Some(hash_image(&image)) {
            return false;
        }
        self.write(ShelfContent::Image(image)).await
    }

    /// Put `content` on the clipboard without sending it to peers. Returns whether that worked.
    pub async fn write(&mut self, content: ShelfContent) -> bool {
        let Some(clipboard) = &self.clipboard else {
            return false;
        };
        // After a failure the old content is still on the clipboard. Its hashes have to stay, or
        // the next poll would take it for a new copy and send it to every peer.
        match content {
            ShelfContent::Text(text) => {
                let hash = hash_text(&text);
                if !clipboard.set_text(text).await {
                    return false;
                }
                self.last_synced = ContentHashes {
                    text: Some(hash),
                    image: image_hash(clipboard).await,
                };
            }
            ShelfContent::Image(image) => {
                let hash = hash_image(&image);
                if !clipboard.set_image(image).await {
                    return false;
                }
                let text = non_empty_text(clipboard).await;
                self.last_synced = ContentHashes {
                    text: text.as_deref().map(hash_text),
                    image: Some(hash),
                };
            }
        }
        true
    }
}

async fn non_empty_text(clipboard: &Clipboard) -> Option<String> {
    clipboard.get_text().await.filter(|text| !text.is_empty())
}

async fn image_hash(clipboard: &Clipboard) -> Option<u64> {
    clipboard.get_image().await.map(|(_, hash)| hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::fake::FakeClipboard;

    fn sync(clipboard: &FakeClipboard) -> ClipboardSync {
        ClipboardSync::new(Some(clipboard.open()), ClipboardSyncMode::Auto)
    }

    fn text(text: &str) -> Option<DataMsg> {
        Some(DataMsg::ClipboardText(text.into()))
    }

    fn image(shade: u8) -> Image {
        Image {
            width: 1,
            height: 1,
            rgba: vec![shade; 4],
        }
    }

    #[tokio::test]
    async fn each_change_is_sent_once() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        assert_eq!(sync.poll().await, None);

        clipboard.copy(Some("a"), None);
        assert_eq!(sync.poll().await, text("a"));
        assert_eq!(sync.poll().await, None);

        clipboard.copy(None, Some(image(1)));
        assert_eq!(sync.poll().await, Some(DataMsg::ClipboardImage(image(1))));
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn text_and_image_of_one_copy_are_sent_as_text_only() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        clipboard.copy(Some("cell"), Some(image(1)));
        assert_eq!(sync.poll().await, text("cell"));
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn same_text_is_sent_again_after_an_image() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        clipboard.copy(Some("a"), None);
        sync.poll().await;
        clipboard.copy(None, Some(image(1)));
        sync.poll().await;

        clipboard.copy(Some("a"), None);
        assert_eq!(sync.poll().await, text("a"));
    }

    #[tokio::test]
    async fn same_text_is_applied_again_after_a_received_image() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        assert!(sync.receive_text("a".into()).await);
        assert!(!sync.receive_text("a".into()).await);
        assert!(sync.receive_image(image(1)).await);
        assert!(sync.receive_text("a".into()).await);
        assert_eq!(clipboard.text().as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn received_content_is_not_sent_back() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        sync.receive_text("a".into()).await;
        assert_eq!(sync.poll().await, None);
        sync.receive_image(image(1)).await;
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn old_content_is_not_sent_after_a_failed_write() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        clipboard.copy(Some("old"), None);
        assert_eq!(sync.poll().await, text("old"));

        clipboard.make_read_only();
        assert!(!sync.receive_text("new".into()).await);
        assert_eq!(sync.poll().await, None);
        assert!(!sync.receive_image(image(1)).await);
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn changes_in_manual_mode_are_not_sent_later() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        sync.set_mode(ClipboardSyncMode::Manual);
        clipboard.copy(Some("password"), None);
        assert_eq!(sync.poll().await, None);
        sync.set_mode(ClipboardSyncMode::Auto);
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn content_read_on_request_is_not_sent_again() {
        let clipboard = FakeClipboard::default();
        let mut sync = sync(&clipboard);
        clipboard.copy(Some("a"), Some(image(1)));
        assert_eq!(sync.read().await, Some(ShelfContent::Text("a".into())));
        assert_eq!(sync.poll().await, None);
    }

    #[tokio::test]
    async fn malformed_image_is_dropped() {
        let mut sync = sync(&FakeClipboard::default());
        let malformed = Image {
            rgba: vec![0; 3],
            ..image(1)
        };
        assert!(!sync.receive_image(malformed).await);
        assert_eq!(sync.last_synced, ContentHashes::default());
    }
}
