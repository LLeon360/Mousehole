//! Cross-platform clipboard access via [`arboard`].
//!
//! `arboard::Clipboard` is not `Send` on every platform and, on X11, must stay
//! alive to keep serving content it has set. We therefore own it on a dedicated
//! OS thread and talk to it over channels, so clipboard I/O never blocks the
//! single-threaded service event loop (which also drives input emulation).

use std::sync::mpsc;
use std::thread;

use tokio::sync::oneshot;

/// Raw RGBA image (`rgba.len() == width * height * 4`).
#[derive(Clone, Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum Cmd {
    GetText(oneshot::Sender<Option<String>>),
    SetText(String),
    GetImage(oneshot::Sender<Option<Image>>),
    SetImage(Image),
}

#[derive(Debug, thiserror::Error)]
#[error("clipboard unavailable: {0}")]
pub struct ClipboardError(String);

/// Handle to the clipboard worker thread.
pub struct Clipboard {
    tx: mpsc::Sender<Cmd>,
}

impl Clipboard {
    /// Spawn the clipboard worker thread and wait for it to initialize.
    pub fn new() -> Result<Self, ClipboardError> {
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let (tx, rx) = mpsc::channel::<Cmd>();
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
                while let Ok(cmd) = rx.recv() {
                    handle_cmd(&mut clipboard, cmd);
                }
            })
            .map_err(|e| ClipboardError(e.to_string()))?;
        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self { tx }),
            Ok(Err(e)) => Err(ClipboardError(e)),
            Err(_) => Err(ClipboardError("clipboard thread exited".into())),
        }
    }

    pub async fn get_text(&self) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Cmd::GetText(tx)).ok()?;
        rx.await.ok().flatten()
    }

    pub fn set_text(&self, text: String) {
        let _ = self.tx.send(Cmd::SetText(text));
    }

    pub async fn get_image(&self) -> Option<Image> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Cmd::GetImage(tx)).ok()?;
        rx.await.ok().flatten()
    }

    pub fn set_image(&self, image: Image) {
        let _ = self.tx.send(Cmd::SetImage(image));
    }
}

fn handle_cmd(clipboard: &mut arboard::Clipboard, cmd: Cmd) {
    match cmd {
        Cmd::GetText(resp) => {
            let _ = resp.send(clipboard.get_text().ok());
        }
        Cmd::SetText(text) => {
            if let Err(e) = clipboard.set_text(text) {
                log::debug!("failed to set clipboard text: {e}");
            }
        }
        Cmd::GetImage(resp) => {
            let image = clipboard.get_image().ok().map(|i| Image {
                width: i.width as u32,
                height: i.height as u32,
                rgba: i.bytes.into_owned(),
            });
            let _ = resp.send(image);
        }
        Cmd::SetImage(image) => {
            let data = arboard::ImageData {
                width: image.width as usize,
                height: image.height as usize,
                bytes: std::borrow::Cow::Owned(image.rgba),
            };
            if let Err(e) = clipboard.set_image(data) {
                log::debug!("failed to set clipboard image: {e}");
            }
        }
    }
}
