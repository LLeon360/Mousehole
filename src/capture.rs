//! Takes the keyboard and mouse of this computer once the pointer crosses a screen edge, and
//! sends their input to the client on the other side.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
};
use input_event::{Event, KeyboardEvent, PointerEvent, scancode, shortcut::Shortcut};
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_ipc::DeviceLostReason;
use mousehole_proto::ProtoEvent;
use tokio::{
    sync::mpsc::UnboundedSender,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

use crate::{
    connect::{ClientConnections, ConnectionError},
    motion_scale::MotionScale,
};

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    CaptureEnabled,
    /// Control moved to a client, from this computer or directly from another client. In contrast,
    /// [`ICaptureEvent::CaptureBegin`] is sent each time the pointer touches the edge, also if the
    /// client does not answer.
    ClientEntered(u64),
    /// The controlled client stopped accepting input, so the capture was released.
    /// [`ICaptureEvent::ClientLeft`] is sent in addition.
    ActiveClientLost(CaptureHandle, DeviceLostReason),
    /// The client is not controlled any more, for whatever reason. There is exactly one for
    /// every [`ICaptureEvent::ClientEntered`], also if capturing fails or ends.
    ClientLeft(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Clone, Debug)]
enum CaptureRequest {
    /// capture must release the mouse, for this reason
    Release(&'static str),
    /// move control to a client without the pointer crossing an edge
    JumpTo(CaptureHandle),
    /// the shortcuts to report
    SetShortcuts(Vec<Shortcut>),
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// set whether the pointer may cross to clients
    SetSwitchingEnabled(bool),
    SetReturnBind(Vec<scancode::Linux>),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: ClientConnections,
        release_bind: Vec<scancode::Linux>,
        return_bind: Vec<scancode::Linux>,
        shortcut_tx: UnboundedSender<Shortcut>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            active_name: String::new(),
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            motion_scale: Default::default(),
            pending_jump: None,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            return_bind: Rc::new(RefCell::new(return_bind)),
            shortcut_tx,
            shortcuts: Default::default(),
            state: Default::default(),
            switching_enabled: true,
            waiting_since: None,
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: mousehole_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    /// Return control to this computer. `reason` is for the log.
    pub(crate) fn release(&self, reason: &'static str) {
        self.request_tx
            .send(CaptureRequest::Release(reason))
            .expect("channel closed");
    }

    /// Move control to an active client, from this computer or from another client.
    pub(crate) fn jump_to(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::JumpTo(handle))
            .expect("channel closed");
    }

    /// Send these shortcuts to the `shortcut_tx` of [`Capture::new`] whenever they are pressed.
    pub(crate) fn set_shortcuts(&self, shortcuts: Vec<Shortcut>) {
        let _ = self
            .request_tx
            .send(CaptureRequest::SetShortcuts(shortcuts));
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    pub(crate) fn set_switching_enabled(&self, enabled: bool) {
        let _ = self
            .request_tx
            .send(CaptureRequest::SetSwitchingEnabled(enabled));
    }

    pub(crate) fn set_return_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReturnBind(bind));
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    /// name of the active client for the log, which is still needed after the client was removed
    active_name: String,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: ClientConnections,
    /// clients that just failed to accept input, and when the pointer may cross to them again
    cross_cooldown: HashMap<CaptureHandle, Instant>,
    event_tx: Sender<ICaptureEvent>,
    /// adapts movement to the pointer speed of the active client
    motion_scale: MotionScale,
    /// a client to jump to as soon as it is connected, and when to give up
    pending_jump: Option<(CaptureHandle, Instant)>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    return_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    shortcut_tx: UnboundedSender<Shortcut>,
    shortcuts: Vec<Shortcut>,
    state: State,
    /// if `false`, no captures are installed at the screen edges
    switching_enabled: bool,
    /// since when we have been waiting for the active client to acknowledge
    waiting_since: Option<Instant>,
}

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_capture(&self, handle: CaptureHandle) -> Option<(Position, CaptureType)> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|&(_, pos, capture_type)| (pos, capture_type))
    }

    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            loop {
                tokio::select! {
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Reenable => break,
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release(_) | CaptureRequest::JumpTo(_) => {
                            /* nothing to do */
                        }
                        CaptureRequest::SetShortcuts(shortcuts) => self.shortcuts = shortcuts,
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::SetSwitchingEnabled(enabled) => {
                            self.switching_enabled = enabled;
                        }
                        CaptureRequest::SetReturnBind(bind) => {
                            self.return_bind.borrow_mut().clone_from(&bind);
                        }
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new(self.backend) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        capture
            .set_shortcuts(self.shortcuts.clone(), self.shortcut_tx.clone())
            .await?;
        let r = self.do_capture_session(&mut capture).await;
        self.pending_jump = None;

        // the session may have ended while a client was controlled
        self.cleanup_active_client(&mut capture, "input capture ended")
            .await;

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // `captures` is installed once switching is resumed
        if !self.switching_enabled {
            return Ok(());
        }
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    /// Install or remove the captures at the screen edges.
    async fn set_switching_enabled(
        &mut self,
        capture: &mut InputCapture,
        enabled: bool,
    ) -> Result<(), CaptureError> {
        if self.switching_enabled == enabled {
            return Ok(());
        }
        if enabled {
            log::info!("resuming edge switching");
            self.switching_enabled = true;
            self.create_captures(capture).await
        } else {
            log::info!("suspending edge switching");
            self.switching_enabled = false;
            self.release_capture(capture, "switching was suspended")
                .await?;
            // remove as many as possible before reporting an error
            let mut result = Ok(());
            for (handle, ..) in self.captures.clone() {
                if let Err(e) = capture.destroy(handle).await {
                    log::warn!("failed to destroy capture {handle}: {e}");
                    result = result.and(Err(e));
                }
            }
            result
        }
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        let mut ack_check = tokio::time::interval(ACK_CHECK_INTERVAL);
        ack_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                _ = ack_check.tick() => {
                    self.check_ack_timeout(capture).await?;
                    self.continue_jump(capture).await?;
                }
                (handle, event) = self.conn.recv() => {
                    self.handle_client_event(capture, handle, event).await?
                }
                e = self.request_rx.recv() => {
                    self.handle_request(capture, e.expect("channel closed")).await?
                }
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        Ok(())
    }

    async fn handle_client_event(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        event: ProtoEvent,
    ) -> Result<(), CaptureError> {
        // while a client is controlled, events from the others are ignored
        if self.active_client.is_some_and(|active| active != handle) {
            return Ok(());
        }
        // only `Ack` and `Leave` are relevant
        match event {
            // connection acknowlegded => set state to Sending
            ProtoEvent::Ack(_) => {
                log::info!("client {handle} acknowledged the connection!");
                self.state = State::Sending;
                self.waiting_since = None;
                self.cross_cooldown.remove(&handle);
            }
            // client disconnected
            ProtoEvent::Leave(_) => {
                let reason = match self.conn.refusal(handle) {
                    reason @ DeviceLostReason::GameMode if self.active_client.is_some() => {
                        // the pointer is at the edge now, which would report it again
                        PREV_REPORT_UNUSABLE.set(Some(Instant::now()));
                        self.event_tx
                            .send(ICaptureEvent::ActiveClientLost(handle, reason))
                            .expect("channel closed");
                        "it is in game mode"
                    }
                    _ => "the pointer came back over the edge",
                };
                self.release_capture(capture, reason).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_request(
        &mut self,
        capture: &mut InputCapture,
        request: CaptureRequest,
    ) -> Result<(), CaptureError> {
        match request {
            CaptureRequest::Reenable => { /* already active */ }
            CaptureRequest::Release(reason) => self.release_capture(capture, reason).await?,
            CaptureRequest::JumpTo(h) => self.jump_to(capture, h).await?,
            CaptureRequest::SetShortcuts(shortcuts) => {
                self.shortcuts.clone_from(&shortcuts);
                capture
                    .set_shortcuts(shortcuts, self.shortcut_tx.clone())
                    .await?;
            }
            CaptureRequest::Create(h, p, t) => {
                self.add_capture(h, p, t);
                if self.switching_enabled {
                    capture.create(h, p).await?;
                }
            }
            CaptureRequest::Destroy(h) => {
                // After a jump, the input for one client can come from the capture of another.
                let carries_input = self.active_client.is_some()
                    && self
                        .get_capture(h)
                        .is_some_and(|(pos, _)| capture.depends_on(pos));
                if self.active_client == Some(h) || carries_input {
                    self.release_capture(capture, "it was moved, turned off or removed")
                        .await?;
                }
                self.remove_capture(h);
                if self.switching_enabled {
                    capture.destroy(h).await?;
                }
            }
            CaptureRequest::SetReleaseBind(bind) => {
                self.release_bind.borrow_mut().clone_from(&bind);
            }
            CaptureRequest::SetSwitchingEnabled(enabled) => {
                self.set_switching_enabled(capture, enabled).await?;
            }
            CaptureRequest::SetReturnBind(bind) => {
                self.return_bind.borrow_mut().clone_from(&bind);
            }
        }
        Ok(())
    }

    /// Move control to a client as if the pointer had crossed the edge where it is.
    async fn jump_to(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        self.pending_jump = None;
        let is_client = self
            .get_capture(handle)
            .is_some_and(|(_, t)| t == CaptureType::Default);
        if !self.switching_enabled || !is_client || self.active_client == Some(handle) {
            return Ok(());
        }
        // The cooldown is for a pointer that rests at the edge, not for a deliberate attempt.
        self.cross_cooldown.remove(&handle);
        if self.conn.ready(handle) {
            return self.enter(capture, handle).await;
        }
        // The connection is only made when it is needed, so start it and keep the input where it
        // is until then. If that fails, the connection reports it.
        match self.conn.send(ProtoEvent::Ping, handle).await {
            Err(ConnectionError::TargetEmulationDisabled) => {
                self.event_tx
                    .send(ICaptureEvent::ActiveClientLost(
                        handle,
                        self.conn.refusal(handle),
                    ))
                    .expect("channel closed");
            }
            _ => self.pending_jump = Some((handle, Instant::now() + JUMP_TIMEOUT)),
        }
        Ok(())
    }

    /// Carry out a jump that had to wait for the connection.
    async fn continue_jump(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let Some((handle, deadline)) = self.pending_jump else {
            return Ok(());
        };
        if self.conn.ready(handle) {
            self.pending_jump = None;
            self.enter(capture, handle).await?;
        } else if self.conn.known_unusable(handle) {
            self.pending_jump = None;
            self.event_tx
                .send(ICaptureEvent::ActiveClientLost(
                    handle,
                    self.conn.refusal(handle),
                ))
                .expect("channel closed");
        } else if Instant::now() > deadline {
            log::info!("not jumping to client {handle}: it did not connect in time");
            self.pending_jump = None;
        }
        Ok(())
    }

    async fn enter(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        let Some((pos, _)) = self.get_capture(handle) else {
            return Ok(());
        };
        if !capture.enter(pos).await? {
            log::warn!("cannot jump to client {handle}: the capture backend does not support it");
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        if bind_pressed(&self.release_bind.borrow(), |b| capture.keys_pressed(b))
            || bind_pressed(&self.return_bind.borrow(), |b| capture.keys_pressed(b))
        {
            return self
                .release_capture(capture, "the release shortcut was pressed")
                .await;
        }

        // The backends queue events, so they can still arrive after switching was suspended or
        // the capture was destroyed.
        if !self.switching_enabled {
            return capture.release().await;
        }
        let Some((pos, capture_type)) = self.get_capture(handle) else {
            return Ok(());
        };

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if capture_type == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(pos) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            if !self.may_cross_to(handle) {
                return self
                    .release_capture(capture, "the pointer left it over another edge")
                    .await;
            }
            // The pointer may come directly from another client. The local capture stays, since
            // control moves straight on to the new one.
            self.cleanup_active_client(capture, "the pointer went on to another computer")
                .await;
            self.pending_jump = None;
            self.waiting_since = Some(Instant::now());
            self.motion_scale.reset();
            self.active_client.replace(handle);
            self.active_name = self.conn.client_name(handle);
            self.event_tx
                .send(ICaptureEvent::ClientEntered(handle))
                .expect("channel closed");
        }

        // Events from before the capture was released can arrive after the client was told that
        // we left. Sent now, a key would be pressed there that nothing releases again.
        if self.active_client.is_none() {
            return capture.release().await;
        }
        if self.active_client != Some(handle) {
            return Ok(());
        }

        let opposite_pos = to_proto_pos(pos.opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter(opposite_pos),
                State::Sending => ProtoEvent::Input(self.scale_motion(e, handle)),
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            self.handle_send_failure(capture, handle, e).await?;
        }
        Ok(())
    }

    /// Adapt pointer movement to the pointer speed of the client. It has to be done here and not
    /// by the receiver, because a receiver with an older version does not know about the speed.
    fn scale_motion(&mut self, event: Event, handle: CaptureHandle) -> Event {
        let Event::Pointer(PointerEvent::Motion { time, dx, dy }) = event else {
            return event;
        };
        let factor = self.conn.pointer_factor(handle);
        // Movement that is not yet a whole step is sent as zero. Sending is also how a lost
        // connection is noticed, which returns control to this computer.
        let (dx, dy) = self.motion_scale.apply(factor, dx, dy);
        Event::Pointer(PointerEvent::Motion { time, dx, dy })
    }

    /// Whether the pointer may cross to a client that is not controlled yet. Trying it with one
    /// that cannot take input would move the pointer there and back as long as it touches the
    /// edge, hundreds of times a second.
    fn may_cross_to(&self, handle: CaptureHandle) -> bool {
        if self.conn.known_unusable(handle) {
            debounce!(
                PREV_LOG_UNUSABLE,
                Duration::from_millis(500),
                log::warn!(
                    "not crossing to client {handle}: {:?}",
                    self.conn.refusal(handle)
                )
            );
            debounce!(PREV_REPORT_UNUSABLE, Duration::from_secs(30), {
                self.event_tx
                    .send(ICaptureEvent::ActiveClientLost(
                        handle,
                        self.conn.refusal(handle),
                    ))
                    .expect("channel closed");
            });
            return false;
        }
        if in_cross_cooldown(&self.cross_cooldown, handle, Instant::now()) {
            debounce!(
                PREV_LOG_COOLDOWN,
                Duration::from_millis(500),
                log::debug!("not crossing to client {handle}: the last attempt just failed")
            );
            return false;
        }
        true
    }

    fn start_cross_cooldown(&mut self, handle: CaptureHandle) {
        self.cross_cooldown
            .insert(handle, Instant::now() + CROSS_RETRY_COOLDOWN);
    }

    /// Release the capture after input could not be sent to the active client `handle`.
    async fn handle_send_failure(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        error: ConnectionError,
    ) -> Result<(), CaptureError> {
        const DUR: Duration = Duration::from_millis(500);
        let reason = match error {
            ConnectionError::TargetEmulationDisabled => Some(self.conn.refusal(handle)),
            // The first crossing only starts the connection. If it fails, the
            // connection reports that itself, with the cause.
            ConnectionError::Connecting if self.state == State::WaitingForAck => None,
            _ => Some(DeviceLostReason::Disconnected),
        };
        log::info!("stopped controlling {}: {error}", self.active_name);
        debounce!(PREV_LOG, DUR, {
            if let Some(reason) = reason {
                self.event_tx
                    .send(ICaptureEvent::ActiveClientLost(handle, reason))
                    .expect("channel closed");
            }
        });
        self.start_cross_cooldown(handle);
        // `release_capture` would try to send more events to the client
        self.active_client = None;
        self.waiting_since = None;
        self.state = State::WaitingForAck;
        self.event_tx
            .send(ICaptureEvent::ClientLeft(handle))
            .expect("channel closed");
        capture.release().await
    }

    /// Release the capture if the active client has not acknowledged in time. It may be
    /// connected and still not answer, and the pointer would be stuck at the screen edge.
    async fn check_ack_timeout(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        if !ack_overdue(self.state, self.waiting_since, Instant::now()) {
            return Ok(());
        }
        if let Some(handle) = self.active_client {
            self.start_cross_cooldown(handle);
            self.event_tx
                .send(ICaptureEvent::ActiveClientLost(
                    handle,
                    DeviceLostReason::Unreachable,
                ))
                .expect("channel closed");
        }
        self.release_capture(capture, "it did not acknowledge in time")
            .await
    }

    /// Release all keys on the active client, if there is one, and tell it that we leave. The
    /// local input stays captured. `reason` is for the log.
    async fn cleanup_active_client(&mut self, capture: &mut InputCapture, reason: &str) {
        self.state = State::WaitingForAck;
        self.waiting_since = None;
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            log::info!("stopped controlling {}: {reason}", self.active_name);
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
            // Keys that are down now, such as those of the release bind, will be released on
            // this computer, so the client never hears of it. `Leave` makes it release them as
            // well, but can get lost.
            for key in capture.take_pressed_keys() {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // The client keeps the modifiers separately from the keys. Without this, caps lock
            // would stay on.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
    }

    /// Return control to this computer. `reason` is for the log.
    async fn release_capture(
        &mut self,
        capture: &mut InputCapture,
        reason: &str,
    ) -> Result<(), CaptureError> {
        self.pending_jump = None;
        self.cleanup_active_client(capture, reason).await;
        capture.release().await
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
    static PREV_LOG_UNUSABLE: Cell<Option<Instant>> = const { Cell::new(None) };
    static PREV_REPORT_UNUSABLE: Cell<Option<Instant>> = const { Cell::new(None) };
    static PREV_LOG_COOLDOWN: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// how long the pointer stays on this computer after a client failed to accept input
const CROSS_RETRY_COOLDOWN: Duration = Duration::from_secs(1);

/// how long a jump waits for the connection to the client
const JUMP_TIMEOUT: Duration = Duration::from_secs(5);

/// how long to wait for a client to acknowledge that the pointer has crossed to it
const ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// how often to check whether [`ACK_TIMEOUT`] has passed
const ACK_CHECK_INTERVAL: Duration = Duration::from_millis(200);

fn in_cross_cooldown(
    cooldown: &HashMap<CaptureHandle, Instant>,
    handle: CaptureHandle,
    now: Instant,
) -> bool {
    cooldown.get(&handle).is_some_and(|&until| now < until)
}

fn ack_overdue(state: State, waiting_since: Option<Instant>, now: Instant) -> bool {
    state == State::WaitingForAck
        && waiting_since.is_some_and(|since| now.duration_since(since) >= ACK_TIMEOUT)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: mousehole_ipc::Position) -> input_capture::Position {
    match pos {
        mousehole_ipc::Position::Left => input_capture::Position::Left,
        mousehole_ipc::Position::Right => input_capture::Position::Right,
        mousehole_ipc::Position::Top => input_capture::Position::Top,
        mousehole_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

/// Whether all keys of a release or return bind are pressed. An empty bind is never pressed: it
/// turns the shortcut off, while `keys_pressed` is true for an empty list.
fn bind_pressed(
    bind: &[scancode::Linux],
    keys_pressed: impl FnOnce(&[scancode::Linux]) -> bool,
) -> bool {
    !bind.is_empty() && keys_pressed(bind)
}

fn to_proto_pos(pos: input_capture::Position) -> mousehole_proto::Position {
    match pos {
        input_capture::Position::Left => mousehole_proto::Position::Left,
        input_capture::Position::Right => mousehole_proto::Position::Right,
        input_capture::Position::Top => mousehole_proto::Position::Top,
        input_capture::Position::Bottom => mousehole_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{client::ClientManager, listen::ListenEvent, testing::Pair};
    use input_capture::{Backend, Position};
    use input_event::scancode::Linux::{KeyHome, KeyLeftAlt, KeyLeftCtrl};
    use webrtc_dtls::crypto::Certificate;

    const KEY_DOWN: CaptureEvent = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
        time: 0,
        key: KeyHome as u32,
        state: 1,
    }));

    /// A task that is not running, without any clients.
    fn test_task() -> (CaptureTask, Receiver<ICaptureEvent>) {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        test_task_with(ClientConnections::new(
            cert,
            ClientManager::default(),
            Default::default(),
            channel().0,
            channel().0,
        ))
    }

    fn test_task_with(conn: ClientConnections) -> (CaptureTask, Receiver<ICaptureEvent>) {
        let (event_tx, event_rx) = channel();
        let task = CaptureTask {
            active_client: None,
            active_name: String::new(),
            backend: Some(Backend::Dummy),
            cancellation_token: CancellationToken::new(),
            captures: Vec::new(),
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            motion_scale: Default::default(),
            pending_jump: None,
            request_rx: channel().1,
            release_bind: Default::default(),
            return_bind: Default::default(),
            shortcut_tx: tokio::sync::mpsc::unbounded_channel().0,
            shortcuts: Default::default(),
            state: State::default(),
            switching_enabled: true,
            waiting_since: None,
        };
        (task, event_rx)
    }

    async fn dummy_capture() -> InputCapture {
        InputCapture::new(Some(Backend::Dummy))
            .await
            .expect("dummy capture")
    }

    /// Counts the `ClientLeft` events reported once `task` is done.
    async fn clients_left(task: CaptureTask, mut events: Receiver<ICaptureEvent>) -> usize {
        drop(task);
        let mut count = 0;
        while let Some(event) = events.recv().await {
            if matches!(event, ICaptureEvent::ClientLeft(_)) {
                count += 1;
            }
        }
        count
    }

    /// The leave hook runs once per `ClientLeft`, so every way of leaving a
    /// client must report it exactly once.
    #[tokio::test]
    async fn leaving_a_client_is_reported_once() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // deliberate release
                let (mut task, events) = test_task();
                let mut cap = dummy_capture().await;
                task.active_client = Some(0);
                task.release_capture(&mut cap, "test")
                    .await
                    .expect("release");
                task.release_capture(&mut cap, "test")
                    .await
                    .expect("release");
                assert_eq!(clients_left(task, events).await, 1);

                // crossing to a peer that cannot be reached
                let (mut task, events) = test_task();
                task.add_capture(0, Position::Left, CaptureType::Default);
                task.handle_capture_event(&mut cap, (0, CaptureEvent::Begin))
                    .await
                    .expect("handle event");
                assert_eq!(clients_left(task, events).await, 1);
            })
            .await;
    }

    /// The backends can deliver events after the capture was released, destroyed or suspended.
    #[tokio::test]
    async fn late_events_are_not_sent_to_a_client() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut task, _events) = test_task();
                let mut cap = dummy_capture().await;
                let late_events = [
                    // capture 1 was destroyed
                    (true, (1, CaptureEvent::Begin)),
                    (true, (1, KEY_DOWN)),
                    // capture 0 was released
                    (true, (0, KEY_DOWN)),
                    (false, (0, CaptureEvent::Begin)),
                ];
                task.add_capture(0, Position::Left, CaptureType::Default);
                for (switching_enabled, event) in late_events {
                    task.switching_enabled = switching_enabled;
                    task.handle_capture_event(&mut cap, event)
                        .await
                        .expect("handle event");
                    assert_eq!(task.active_client, None);
                    // there is no connection, so an attempt to send would have failed
                    assert!(task.cross_cooldown.is_empty(), "{event:?} was sent");
                }
            })
            .await;
    }

    #[tokio::test]
    async fn client_is_left_when_capturing_ends() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let Pair {
                    mut listener,
                    conns,
                    handle,
                    ..
                } = Pair::connect().await;
                let (mut task, events) = test_task_with(conns);
                let (_request_tx, request_rx) = channel();
                task.request_rx = request_rx;
                task.add_capture(handle, Position::Left, CaptureType::Default);
                let cancellation_token = task.cancellation_token.clone();
                let task = spawn_local(task.run());

                let until_left = async {
                    while let Some(event) = listener.next().await {
                        let ListenEvent::Msg { event, addr } = event else {
                            continue;
                        };
                        match event {
                            ProtoEvent::Enter(_) => listener.reply(addr, ProtoEvent::Ack(0)).await,
                            ProtoEvent::Input(_) => cancellation_token.cancel(),
                            ProtoEvent::Leave(_) => return,
                            _ => {}
                        }
                    }
                };
                tokio::time::timeout(Duration::from_secs(10), until_left)
                    .await
                    .expect("the client was not told");
                task.await.expect("capture task");
                drop(events);
            })
            .await;
    }

    /// The connection is only made when control moves to a client for the first time, which a
    /// jump must not take for a failure.
    #[tokio::test]
    async fn a_jump_waits_for_the_connection() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let Pair {
                    conns,
                    clients,
                    handle,
                    ..
                } = Pair::connect().await;
                let (mut task, _events) = test_task_with(conns);
                let mut cap = dummy_capture().await;
                task.add_capture(handle, Position::Left, CaptureType::Default);

                clients.set_alive(handle, None);
                task.jump_to(&mut cap, handle).await.expect("jump");
                task.continue_jump(&mut cap).await.expect("continue");
                assert!(task.pending_jump.is_some());
                clients.set_alive(handle, Some(true));
                task.continue_jump(&mut cap).await.expect("continue");
                assert!(task.pending_jump.is_none());

                // game mode and unknown clients
                clients.set_alive(handle, None);
                task.jump_to(&mut cap, handle + 1).await.expect("jump");
                assert!(task.pending_jump.is_none());
                task.switching_enabled = false;
                task.jump_to(&mut cap, handle).await.expect("jump");
                assert!(task.pending_jump.is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn movement_is_scaled_by_the_speeds_of_both_computers() {
        let clients = ClientManager::default();
        let handle = clients.add_client();
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let conn = ClientConnections::new(
            cert,
            clients.clone(),
            Default::default(),
            channel().0,
            channel().0,
        );
        let (mut task, _events) = test_task_with(conn);
        let motion = |dx, dy| Event::Pointer(PointerEvent::Motion { time: 7, dx, dy });

        assert_eq!(
            task.scale_motion(motion(0.5, 2.0), handle),
            motion(0.5, 2.0)
        );
        clients.set_pointer_speed(handle, 150, 1);
        clients.set_own_pointer_speed(50);
        assert_eq!(
            task.scale_motion(motion(1.0, -2.0), handle),
            motion(3.0, -6.0)
        );
        let CaptureEvent::Input(key) = KEY_DOWN else {
            unreachable!()
        };
        assert_eq!(task.scale_motion(key, handle), key);
    }

    /// `InputCapture::create` panics if a handle already exists, and `destroy` if it does not.
    #[tokio::test]
    async fn captures_are_reinstalled_after_switching_was_suspended() {
        let (mut task, _events) = test_task();
        let mut cap = dummy_capture().await;

        // two of them share an edge
        task.add_capture(0, Position::Left, CaptureType::Default);
        task.add_capture(1, Position::Left, CaptureType::EnterOnly);
        task.add_capture(2, Position::Right, CaptureType::Default);
        task.create_captures(&mut cap).await.expect("create");
        let mut set_enabled = async |task: &mut CaptureTask, enabled| {
            task.set_switching_enabled(&mut cap, enabled)
                .await
                .expect("set_switching_enabled");
        };

        set_enabled(&mut task, false).await;
        set_enabled(&mut task, false).await;
        // added while switching is suspended
        task.add_capture(3, Position::Top, CaptureType::Default);
        set_enabled(&mut task, true).await;
        set_enabled(&mut task, true).await;
        set_enabled(&mut task, false).await;
        set_enabled(&mut task, true).await;
    }

    #[test]
    fn empty_bind_is_never_pressed() {
        assert!(!bind_pressed(&[], |_| true));
        assert!(!bind_pressed(&[], |_| false));
    }

    #[test]
    fn bind_needs_all_keys() {
        let bind = [KeyLeftCtrl, KeyLeftAlt, KeyHome];
        assert!(bind_pressed(&bind, |b| b == bind));
        assert!(!bind_pressed(&bind, |_| false));
    }

    #[test]
    fn cooldown_ends_and_applies_to_one_client() {
        let now = Instant::now();
        let end = now + CROSS_RETRY_COOLDOWN;
        let cooldown = HashMap::from([(0, end)]);

        assert!(in_cross_cooldown(&cooldown, 0, now));
        assert!(!in_cross_cooldown(&cooldown, 0, end));
        assert!(!in_cross_cooldown(&cooldown, 1, now));
    }

    #[test]
    fn ack_is_overdue_only_while_waiting() {
        let start = Instant::now();
        let end = start + ACK_TIMEOUT;

        assert!(!ack_overdue(State::WaitingForAck, Some(start), start));
        assert!(ack_overdue(State::WaitingForAck, Some(start), end));
        assert!(!ack_overdue(State::WaitingForAck, None, end));
        assert!(!ack_overdue(State::Sending, Some(start), end));
    }
}
