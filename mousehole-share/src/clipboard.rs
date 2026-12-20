//! Access to the OS clipboard through [`arboard`].
//!
//! `arboard::Clipboard` is not `Send` on every platform, its calls can block, and on X11 it has to
//! stay alive to keep serving what it has put on the clipboard. It therefore lives on its own
//! thread, which handles requests in the order they were made.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::mpsc;
use std::thread;

use tokio::sync::oneshot;

use crate::protocol::Image;

enum Request {
    GetText(oneshot::Sender<Option<String>>),
    SetText(String, oneshot::Sender<bool>),
    GetImage(oneshot::Sender<Option<(Image, u64)>>),
    SetImage(Image, oneshot::Sender<bool>),
}

#[derive(Debug, thiserror::Error)]
#[error("clipboard unavailable: {0}")]
pub struct ClipboardError(String);

/// Handle to the clipboard thread.
pub struct Clipboard {
    requests: mpsc::Sender<Request>,
}

impl Clipboard {
    /// Start the clipboard thread and wait until it has opened the clipboard.
    pub fn new() -> Result<Self, ClipboardError> {
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let (requests, request_rx) = mpsc::channel::<Request>();
        thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut clipboard = match arboard::Clipboard::new() {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                while let Ok(request) = request_rx.recv() {
                    handle_request(&mut clipboard, request);
                }
            })
            .map_err(|e| ClipboardError(e.to_string()))?;
        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self { requests }),
            Ok(Err(e)) => Err(ClipboardError(e)),
            Err(_) => Err(ClipboardError("clipboard thread exited".into())),
        }
    }

    pub async fn get_text(&self) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        self.requests.send(Request::GetText(tx)).ok()?;
        rx.await.ok().flatten()
    }

    /// Returns whether the system accepted the text. It may refuse, for example on Windows while
    /// another program has the clipboard open.
    pub async fn set_text(&self, text: String) -> bool {
        let (tx, rx) = oneshot::channel();
        let _ = self.requests.send(Request::SetText(text, tx));
        rx.await.unwrap_or(false)
    }

    /// The image on the clipboard and its [`hash_image`]. The clipboard thread computes the hash,
    /// because that takes milliseconds for a large screenshot, and the event loop's thread also
    /// forwards mouse movement.
    pub async fn get_image(&self) -> Option<(Image, u64)> {
        let (tx, rx) = oneshot::channel();
        self.requests.send(Request::GetImage(tx)).ok()?;
        rx.await.ok().flatten()
    }

    /// Returns whether the system accepted the image.
    pub async fn set_image(&self, image: Image) -> bool {
        let (tx, rx) = oneshot::channel();
        let _ = self.requests.send(Request::SetImage(image, tx));
        rx.await.unwrap_or(false)
    }
}

fn handle_request(clipboard: &mut arboard::Clipboard, request: Request) {
    match request {
        Request::GetText(reply) => {
            let _ = reply.send(clipboard.get_text().ok());
        }
        Request::SetText(text, reply) => {
            let result = clipboard.set_text(text);
            if let Err(e) = &result {
                log::warn!("failed to set clipboard text: {e}");
            }
            let _ = reply.send(result.is_ok());
        }
        Request::GetImage(reply) => {
            let image = clipboard.get_image().ok().map(|i| Image {
                width: i.width as u32,
                height: i.height as u32,
                rgba: i.bytes.into_owned(),
            });
            let _ = reply.send(with_hash(image));
        }
        Request::SetImage(image, reply) => {
            let data = arboard::ImageData {
                width: image.width as usize,
                height: image.height as usize,
                bytes: image.rgba.into(),
            };
            let result = clipboard.set_image(data);
            if let Err(e) = &result {
                log::warn!("failed to set clipboard image: {e}");
            }
            let _ = reply.send(result.is_ok());
        }
    }
}

fn with_hash(image: Option<Image>) -> Option<(Image, u64)> {
    image.map(|image| {
        let hash = hash_image(&image);
        (image, hash)
    })
}

pub fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

pub fn hash_image(image: &Image) -> u64 {
    let mut hasher = DefaultHasher::new();
    image.width.hash(&mut hasher);
    image.height.hash(&mut hasher);
    image.rgba.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Stands in for the OS clipboard, so that tests leave the real one alone.
    #[derive(Clone, Default)]
    pub struct FakeClipboard(Arc<Mutex<Contents>>);

    #[derive(Default)]
    struct Contents {
        text: Option<String>,
        image: Option<Image>,
        read_only: bool,
    }

    impl FakeClipboard {
        /// What a user copying something does: replace all representations.
        pub fn copy(&self, text: Option<&str>, image: Option<Image>) {
            let mut contents = self.0.lock().unwrap();
            contents.text = text.map(str::to_owned);
            contents.image = image;
        }

        /// Refuse everything Mousehole writes, as Windows does while another program has the
        /// clipboard open.
        pub fn make_read_only(&self) {
            self.0.lock().unwrap().read_only = true;
        }

        fn write(&self, text: Option<&str>, image: Option<Image>) -> bool {
            let writable = !self.0.lock().unwrap().read_only;
            if writable {
                self.copy(text, image);
            }
            writable
        }

        pub fn text(&self) -> Option<String> {
            self.0.lock().unwrap().text.clone()
        }

        pub fn open(&self) -> Clipboard {
            let (requests, rx) = mpsc::channel();
            let fake = self.clone();
            thread::spawn(move || {
                while let Ok(request) = rx.recv() {
                    match request {
                        Request::GetText(reply) => {
                            let _ = reply.send(fake.text());
                        }
                        Request::SetText(text, reply) => {
                            let _ = reply.send(fake.write(Some(&text), None));
                        }
                        Request::GetImage(reply) => {
                            let image = fake.0.lock().unwrap().image.clone();
                            let _ = reply.send(with_hash(image));
                        }
                        Request::SetImage(image, reply) => {
                            let _ = reply.send(fake.write(None, Some(image)));
                        }
                    }
                }
            });
            Clipboard { requests }
        }
    }
}
