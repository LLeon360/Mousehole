use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    mem::swap,
    task::{Poll, ready},
    time::Instant,
};

use async_trait::async_trait;
use futures::StreamExt;
use futures_core::Stream;

use input_event::{
    Event, KeyboardEvent, scancode,
    shortcut::{Modifiers, Shortcut},
};
use tokio::sync::mpsc::UnboundedSender;

use shortcuts::ShortcutFilter;

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};

#[cfg(any(windows, test))]
mod emergency_chord;
pub mod error;
mod shortcuts;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// input event coming from capture handle
    Input(Event),
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputCapture {
    /// capture backend
    capture: Box<dyn Capture>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from position to ids
    position_map: HashMap<Position, Vec<CaptureHandle>>,
    /// map from id to position
    id_map: HashMap<CaptureHandle, Position>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureEvent)>,
    /// the edge at which the backend captures input now
    captured: Option<Position>,
    /// The edge that gets the input instead of `captured`, after control has moved on to
    /// another computer without the pointer.
    redirect: Option<Position>,
    /// recognizes shortcuts for a backend that does not do it itself
    shortcuts: ShortcutFilter,
    /// The modifiers that are down, for `shortcuts`. In contrast to `pressed_keys` this is kept
    /// when control moves on, so that several shortcuts can be pressed without letting go.
    held: Modifiers,
}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(&mut self, id: CaptureHandle, pos: Position) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));

        self.id_map.insert(id, pos);

        if let Some(v) = self.position_map.get_mut(&pos) {
            v.push(id);
            Ok(())
        } else {
            self.position_map.insert(pos, vec![id]);
            self.capture.create(pos).await
        }
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");

        log::debug!("destroying capture {id} @ {pos}");
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            if self.captured == Some(pos) {
                self.captured = None;
                self.redirect = None;
            }
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.capture.destroy(pos).await?;
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.pressed_keys.clear();
        self.captured = None;
        self.redirect = None;
        self.held = Modifiers::none();
        self.capture.release().await
    }

    /// Capture the input at an edge as if the pointer had crossed it. There must be a client.
    /// Returns `false` if the backend can only do that when the pointer really crosses.
    pub async fn enter(&mut self, pos: Position) -> Result<bool, CaptureError> {
        if self.captured.is_none() {
            return self.capture.enter(pos).await;
        }
        // The input is captured already and only has to go elsewhere.
        self.redirect = Some(pos);
        let ids = self.position_map.get(&pos).into_iter().flatten();
        self.pending
            .extend(ids.map(|&id| (id, CaptureEvent::Begin)));
        Ok(true)
    }

    /// Whether the capture ends when the last client at this edge is destroyed, even though the
    /// input may go to a client at another edge.
    pub fn depends_on(&self, pos: Position) -> bool {
        self.captured == Some(pos)
    }

    /// Report each of these shortcuts to `pressed_tx` when it is pressed, and hide it from
    /// everything else. Most backends only see the keyboard while the input is captured.
    pub async fn set_shortcuts(
        &mut self,
        shortcuts: Vec<Shortcut>,
        pressed_tx: UnboundedSender<Shortcut>,
    ) -> Result<(), CaptureError> {
        let backend = self.capture.as_mut();
        if !backend
            .set_shortcuts(shortcuts.clone(), pressed_tx.clone())
            .await?
        {
            self.shortcuts.set(shortcuts, pressed_tx);
        }
        Ok(())
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(backend: Option<Backend>) -> Result<Self, CaptureCreationError> {
        let capture = create(backend).await?;
        Ok(Self {
            capture,
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
            captured: None,
            redirect: None,
            shortcuts: Default::default(),
            held: Default::default(),
        })
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    /// Whether a key belongs to a shortcut.
    fn is_shortcut(&mut self, key: u32, state: u8) -> bool {
        let Ok(key) = scancode::Linux::try_from(key) else {
            return false;
        };
        let pressed = state == 1;
        if let Some(modifier) = Modifiers::of_key(key) {
            self.held = if pressed {
                self.held.with(modifier)
            } else {
                self.held.without(modifier)
            };
        }
        self.shortcuts
            .takes(key, pressed, self.held, Instant::now())
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(e) = self.pending.pop_front() {
            return Poll::Ready(Some(Ok(e)));
        }

        // ready
        let event = ready!(self.capture.poll_next_unpin(cx));

        // stream closed
        let event = match event {
            Some(e) => e,
            None => return Poll::Ready(None),
        };

        // error occurred
        let (pos, event) = match event {
            Ok(e) => e,
            Err(e) => return Poll::Ready(Some(Err(e))),
        };
        let pos = if event == CaptureEvent::Begin {
            self.captured = Some(pos);
            self.redirect = None;
            pos
        } else {
            self.redirect.unwrap_or(pos)
        };

        // handle key presses
        if let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) = event {
            if self.is_shortcut(key, state) {
                // nothing to return, but there may be more events already
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.update_pressed_keys(key, state);
        }

        let len = self
            .position_map
            .get(&pos)
            .map(|ids| ids.len())
            .unwrap_or(0);

        match len {
            0 => Poll::Pending,
            1 => Poll::Ready(Some(Ok((
                self.position_map.get(&pos).expect("no id")[0],
                event,
            )))),
            _ => {
                let mut position_map = HashMap::new();
                swap(&mut self.position_map, &mut position_map);
                {
                    for &id in position_map.get(&pos).expect("position") {
                        self.pending.push_back((id, event));
                    }
                }
                swap(&mut self.position_map, &mut position_map);

                Poll::Ready(Some(Ok(self.pending.pop_front().expect("event"))))
            }
        }
    }
}

#[async_trait]
trait Capture: Stream<Item = Result<(Position, CaptureEvent), CaptureError>> + Unpin + Send {
    /// create a new client with the given id
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    /// Capture the input as if the pointer had crossed this edge, see [`InputCapture::enter`].
    async fn enter(&mut self, _pos: Position) -> Result<bool, CaptureError> {
        Ok(false)
    }

    /// Recognize shortcuts at any time, also while nothing is captured, and do not emit events
    /// for them. Returns `false` if the backend cannot do that.
    async fn set_shortcuts(
        &mut self,
        _shortcuts: Vec<Shortcut>,
        _pressed_tx: UnboundedSender<Shortcut>,
    ) -> Result<bool, CaptureError> {
        Ok(false)
    }

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;
}

async fn create_backend(
    backend: Backend,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(Box::new(libei::LibeiInputCapture::new().await?)),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(Box::new(layer_shell::LayerShellInputCapture::new()?)),
        #[cfg(x11)]
        Backend::X11 => Ok(Box::new(x11::X11InputCapture::new()?)),
        #[cfg(windows)]
        Backend::Windows => Ok(Box::new(windows::WindowsInputCapture::new())),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(Box::new(macos::MacOSInputCapture::new().await?)),
        Backend::Dummy => Ok(Box::new(dummy::DummyInputCapture::new())),
    }
}

async fn create(
    backend: Option<Backend>,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    if let Some(backend) = backend {
        let b = create_backend(backend).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
    ] {
        match create_backend(backend).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::Pin, task::Context};
    use tokio::sync::mpsc::unbounded_channel;

    /// Emits these events and then ends. It knows nothing about shortcuts.
    struct Scripted(VecDeque<(Position, CaptureEvent)>);

    impl Stream for Scripted {
        type Item = Result<(Position, CaptureEvent), CaptureError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    #[async_trait]
    impl Capture for Scripted {
        async fn create(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn destroy(&mut self, _: Position) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn release(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
        async fn terminate(&mut self) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    fn key(key: scancode::Linux, state: u8) -> CaptureEvent {
        CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: key as u32,
            state,
        }))
    }

    async fn capture(events: impl IntoIterator<Item = CaptureEvent>) -> InputCapture {
        let events = events.into_iter().map(|e| (Position::Left, e)).collect();
        let mut capture = InputCapture {
            capture: Box::new(Scripted(events)),
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: Default::default(),
            captured: None,
            redirect: None,
            shortcuts: Default::default(),
            held: Default::default(),
        };
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Right).await.unwrap();
        capture
    }

    #[tokio::test]
    async fn control_can_move_on_to_a_client_at_another_edge() {
        use scancode::Linux::KeyA;
        let mut capture = capture([CaptureEvent::Begin, key(KeyA, 1), key(KeyA, 0)]).await;
        assert!(
            !capture.enter(Position::Right).await.unwrap(),
            "not captured"
        );
        assert_eq!(
            capture.next().await.unwrap().unwrap(),
            (1, CaptureEvent::Begin)
        );

        assert!(capture.enter(Position::Right).await.unwrap());
        assert!(capture.depends_on(Position::Left));
        assert_eq!(
            capture.next().await.unwrap().unwrap(),
            (2, CaptureEvent::Begin)
        );
        assert_eq!(capture.next().await.unwrap().unwrap(), (2, key(KeyA, 1)));
        capture.release().await.unwrap();
        assert!(!capture.depends_on(Position::Left));
        assert_eq!(capture.next().await.unwrap().unwrap(), (1, key(KeyA, 0)));
    }

    #[tokio::test]
    async fn the_key_of_a_shortcut_is_not_sent_to_the_client() {
        use scancode::Linux::{Key1, KeyA, KeyLeftAlt, KeyLeftCtrl};
        let mut capture = capture([
            CaptureEvent::Begin,
            key(KeyLeftCtrl, 1),
            key(KeyLeftAlt, 1),
            key(Key1, 1),
            key(Key1, 0),
            key(KeyA, 1),
        ])
        .await;
        let (tx, mut pressed) = unbounded_channel();
        let shortcut = Shortcut::ctrl_alt(Key1);
        capture.set_shortcuts(vec![shortcut], tx).await.unwrap();

        let mut seen = vec![];
        while let Some(event) = capture.next().await {
            seen.push(event.unwrap().1);
        }
        let expected = [
            CaptureEvent::Begin,
            key(KeyLeftCtrl, 1),
            key(KeyLeftAlt, 1),
            key(KeyA, 1),
        ];
        assert_eq!(seen, expected);
        assert_eq!(pressed.try_recv(), Ok(shortcut));
    }
}
