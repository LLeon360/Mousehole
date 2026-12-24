//! A backend that a test drives. It takes the place of the dummy backend on the thread that
//! [`install`] was called on, so that several computers can be simulated in one process.

use std::{
    cell::RefCell,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use futures_core::Stream;
use input_event::shortcut::Shortcut;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{Capture, CaptureError, CaptureEvent, Position};

/// What the screen and the input devices of the simulated computer do.
pub trait Script: Send + Sync {
    /// Capture was started. Events go to `events`.
    fn start(&self, events: UnboundedSender<(Position, CaptureEvent)>);
    fn create(&self, pos: Position);
    fn destroy(&self, pos: Position);
    fn release(&self);
    fn enter(&self, pos: Position) -> bool;
    /// Returns whether the script recognizes the shortcuts itself, also while nothing is
    /// captured. See [`super::InputCapture::set_shortcuts`].
    fn set_shortcuts(&self, shortcuts: Vec<Shortcut>, tx: UnboundedSender<Shortcut>) -> bool;
}

thread_local! {
    static SCRIPT: RefCell<Option<Arc<dyn Script>>> = const { RefCell::new(None) };
}

pub fn install(script: Arc<dyn Script>) {
    SCRIPT.set(Some(script));
}

pub(crate) struct ScriptedCapture {
    script: Arc<dyn Script>,
    events: UnboundedReceiver<(Position, CaptureEvent)>,
}

pub(crate) fn installed() -> Option<ScriptedCapture> {
    let script = SCRIPT.with_borrow(|s| s.clone())?;
    let (tx, events) = unbounded_channel();
    script.start(tx);
    Some(ScriptedCapture { script, events })
}

#[async_trait]
impl Capture for ScriptedCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.script.create(pos);
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.script.destroy(pos);
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        self.script.release();
        Ok(())
    }

    async fn enter(&mut self, pos: Position) -> Result<bool, CaptureError> {
        Ok(self.script.enter(pos))
    }

    async fn set_shortcuts(
        &mut self,
        shortcuts: Vec<Shortcut>,
        pressed_tx: UnboundedSender<Shortcut>,
    ) -> Result<bool, CaptureError> {
        Ok(self.script.set_shortcuts(shortcuts, pressed_tx))
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}

impl Stream for ScriptedCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.events.poll_recv(cx).map(|e| e.map(Ok))
    }
}
