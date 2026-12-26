//! Takes the keyboard and mouse of this computer once the pointer crosses a screen edge, and
//! sends their input to the client on the other side.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
};
use input_event::{Event, KeyboardEvent, PointerEvent, scancode, shortcut::Shortcut};
use local_channel::mpsc::{Receiver, Sender, channel};
use mousehole_ipc::keyboard::KeyboardSettings;
use mousehole_ipc::{
    DeviceLostReason, Slot,
    arrangement::{Neighbor, leads_home, neighbor, route},
};
use mousehole_proto::ProtoEvent;
use tokio::{
    sync::mpsc::UnboundedSender,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

use crate::{
    connect::{ClientConnections, ConnectionError},
    key_translation::{KeyTranslator, Translation},
    motion_scale::MotionScale,
};

pub(crate) struct Capture {
    keyboard: Rc<RefCell<KeyboardSettings>>,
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
    /// The user pressed the shortcut that locks the screen of the controlled client.
    LockClient(CaptureHandle),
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
    /// add a capture client, or a client in a slot further away
    Create(CaptureHandle, Slot, CaptureType),
    Destroy(CaptureHandle),
    /// whether another computer controls this one and says where its pointer goes
    SetDriven(bool),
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
        let keyboard: Rc<RefCell<KeyboardSettings>> = Default::default();
        let capture_task = CaptureTask {
            keyboard: keyboard.clone(),
            active_client: None,
            active_name: String::new(),
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            installed: Default::default(),
            source: None,
            entry: mousehole_ipc::Position::Left,
            jump: None,
            driven: false,
            held_buttons: Default::default(),
            hopped_at: None,
            onward_sent: None,
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            motion_scale: Default::default(),
            key_translator: Default::default(),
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
            keyboard,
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

    /// Add a client in a slot, or an [`CaptureType::EnterOnly`] capture at the edge next to
    /// which the slot is.
    pub(crate) fn create(&self, handle: CaptureHandle, slot: Slot, capture_type: CaptureType) {
        self.request_tx
            .send(CaptureRequest::Create(handle, slot, capture_type))
            .expect("channel closed");
    }

    /// While another computer says where its pointer on this one goes, the pointer does not move
    /// on to clients of this computer.
    pub(crate) fn set_driven(&self, driven: bool) {
        let _ = self.request_tx.send(CaptureRequest::SetDriven(driven));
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

    /// How keys are changed on their way to a computer of another kind.
    pub(crate) fn set_keyboard(&self, settings: KeyboardSettings) {
        *self.keyboard.borrow_mut() = settings;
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

/// How long the backend has to begin the capture that a jump asked for. It ignores the request
/// while a mouse button is held, and the next crossing of that edge must not be taken for it.
const JUMP_BEGIN: Duration = Duration::from_millis(250);

/// A jump from this computer that waits for the capture at an edge to begin.
struct Jump {
    source: CaptureHandle,
    target: CaptureHandle,
    /// the edge of the target at which the pointer enters
    entry: mousehole_ipc::Position,
    asked_at: Instant,
}

struct CaptureTask {
    keyboard: Rc<RefCell<KeyboardSettings>>,
    active_client: Option<CaptureHandle>,
    /// name of the active client for the log, which is still needed after the client was removed
    active_name: String,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    /// all clients and `EnterOnly` captures, whether or not they have a capture at an edge
    captures: Vec<(CaptureHandle, Slot, CaptureType)>,
    /// the captures that exist at the edges now
    installed: HashMap<CaptureHandle, Position>,
    /// The capture whose input goes to the active client. That is another handle if the client is
    /// not next to this computer, or if control moved on to it from another one.
    source: Option<CaptureHandle>,
    /// the edge of the active client's screen at which the pointer entered it
    entry: mousehole_ipc::Position,
    /// A jump that waits for the backend to capture: the capture it uses, the client it leads to
    /// and the edge at which to enter that one.
    jump: Option<Jump>,
    /// see [`Capture::set_driven`]
    driven: bool,
    /// mouse buttons that are down on the active client
    held_buttons: HashSet<u32>,
    /// when control last moved from one client to the next
    hopped_at: Option<Instant>,
    /// when the active client was last told where its neighbors are
    onward_sent: Option<Instant>,
    conn: ClientConnections,
    /// clients that just failed to accept input, and when the pointer may cross to them again
    cross_cooldown: HashMap<CaptureHandle, Instant>,
    event_tx: Sender<ICaptureEvent>,
    /// adapts movement to the pointer speed of the active client
    motion_scale: MotionScale,
    key_translator: KeyTranslator,
    /// A client to move to as soon as it is connected, when to give up, and the edge at which to
    /// enter it. The edge is `None` for a jump, which takes the shortest way.
    pending_jump: Option<(CaptureHandle, Instant, Option<mousehole_ipc::Position>)>,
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
    fn add_capture(&mut self, handle: CaptureHandle, slot: Slot, capture_type: CaptureType) {
        self.remove_capture(handle);
        self.captures.push((handle, slot, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    /// the clients and their slots
    fn clients(&self) -> Vec<(CaptureHandle, Slot)> {
        self.captures
            .iter()
            .filter(|(.., t)| *t == CaptureType::Default)
            .map(|&(h, slot, _)| (h, slot))
            .collect()
    }

    fn slot_of(&self, handle: CaptureHandle) -> Option<Slot> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|&(_, slot, _)| slot)
    }

    /// The edge of this computer's screen at which a capture belongs. A client has one if the
    /// pointer reaches it directly: nothing is between it and this computer.
    fn edge_of(&self, handle: CaptureHandle) -> Option<Position> {
        let &(_, slot, capture_type) = self.captures.iter().find(|(h, ..)| *h == handle)?;
        let edge = match capture_type {
            CaptureType::EnterOnly => slot.edge()?,
            CaptureType::Default => {
                let clients = self.clients();
                EDGES.into_iter().find(|&edge| {
                    neighbor(&clients, Slot::MIDDLE, edge) == Neighbor::Computer(handle)
                })?
            }
        };
        Some(to_capture_pos(edge))
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(h, _, t)| t == CaptureType::Default && self.edge_of(h) == Some(pos))
    }

    fn get_capture(&self, handle: CaptureHandle) -> Option<(Position, CaptureType)> {
        let &(.., capture_type) = self.captures.iter().find(|(h, ..)| *h == handle)?;
        Some((self.edge_of(handle)?, capture_type))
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
                        CaptureRequest::SetDriven(driven) => self.driven = driven,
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
        self.installed.clear();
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

    /// Make the captures at the edges match the clients and their slots.
    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // `captures` is installed once switching is resumed
        if !self.switching_enabled {
            return Ok(());
        }
        let wanted: Vec<_> = self
            .captures
            .iter()
            .filter_map(|&(h, ..)| Some((h, self.edge_of(h)?)))
            .collect();
        let stale: Vec<_> = self
            .installed
            .iter()
            .filter(|&(&h, &pos)| !wanted.contains(&(h, pos)))
            .map(|(&h, _)| h)
            .collect();
        // the capture that the input comes from is going away
        if self.source.is_some_and(|s| stale.contains(&s)) {
            self.release_capture(capture, "the arrangement changed")
                .await?;
        }
        // remove all before adding, and as many as possible before reporting an error
        let mut result = Ok(());
        for handle in stale {
            self.installed.remove(&handle);
            if let Err(e) = capture.destroy(handle).await {
                log::warn!("failed to destroy capture {handle}: {e}");
                result = result.and(Err(e));
            }
        }
        result?;
        for (handle, pos) in wanted {
            if self.installed.contains_key(&handle) {
                continue;
            }
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
            self.installed.insert(handle, pos);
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
            for (handle, _) in std::mem::take(&mut self.installed) {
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
                    self.repeat_onward(capture).await?;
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
                if self.active_client == Some(handle) {
                    self.send_onward(capture, handle).await?;
                }
            }
            // client disconnected
            ProtoEvent::Leave(_) => {
                match self.conn.refusal(handle) {
                    reason @ DeviceLostReason::GameMode if self.active_client.is_some() => {
                        // the pointer is at the edge now, which would report it again
                        PREV_REPORT_UNUSABLE.set(Some(Instant::now()));
                        self.event_tx
                            .send(ICaptureEvent::ActiveClientLost(handle, reason))
                            .expect("channel closed");
                        self.release_capture(capture, "it is in game mode").await?;
                    }
                    // the pointer left over the edge it entered at
                    _ if self.active_client.is_some() && self.state == State::Sending => {
                        self.travel(capture, self.entry).await?;
                    }
                    _ => {
                        self.release_capture(capture, "the pointer came back over the edge")
                            .await?;
                    }
                }
            }
            ProtoEvent::EdgeReached(edge)
                if self.active_client == Some(handle) && self.state == State::Sending =>
            {
                self.travel(capture, from_proto_pos(edge)).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The pointer left the screen of the active client over `edge`. Move control to whatever is
    /// there.
    async fn travel(
        &mut self,
        capture: &mut InputCapture,
        edge: mousehole_ipc::Position,
    ) -> Result<(), CaptureError> {
        let Some((active, from)) = self
            .active_client
            .and_then(|active| Some((active, self.slot_of(active)?)))
        else {
            return Ok(());
        };
        let next = match neighbor(&self.clients(), from, edge) {
            Neighbor::Computer(next) if next != active => next,
            // There is always a way back over the edge that led there.
            Neighbor::Nothing if edge != self.entry => return Ok(()),
            _ => {
                return self
                    .release_capture(capture, "the pointer came back over the edge")
                    .await;
            }
        };
        let home_beyond = leads_home(from, edge);
        // A drag would end on this computer and not start on the next one.
        let settling = !home_beyond && self.hopped_at.is_some_and(|at| at.elapsed() < HOP_SETTLE);
        if !self.held_buttons.is_empty()
            || settling
            || self.pending_jump.is_some_and(|(h, ..)| h == next)
        {
            return Ok(());
        }
        let cooling = in_cross_cooldown(&self.cross_cooldown, next, Instant::now());
        if self.conn.ready(next) && !cooling {
            return self.switch_to(capture, next, edge.opposite()).await;
        }
        if home_beyond || edge == self.entry {
            // The user has to be able to get back past a computer that is asleep, also from a
            // corner, where home is not straight behind the edge of entry.
            let _ = self.conn.send(ProtoEvent::Ping, next).await;
            return self
                .release_capture(capture, "the computer on the way back cannot be reached")
                .await;
        }
        if self.conn.known_unusable(next) || cooling {
            // reports why, and control stays where it is
            self.may_cross_to(next);
        } else {
            // the connection is made when it is first needed
            let _ = self.conn.send(ProtoEvent::Ping, next).await;
            let deadline = Instant::now() + HOP_TIMEOUT;
            self.pending_jump = Some((next, deadline, Some(edge.opposite())));
        }
        Ok(())
    }

    /// Move control to a client, from this computer or from another client, and tell it that the
    /// pointer enters at the edge `entry`. The input has to be captured.
    async fn switch_to(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        entry: mousehole_ipc::Position,
    ) -> Result<(), CaptureError> {
        let from_client = self.active_client.is_some();
        // The local capture stays, since control moves straight on to the new one.
        self.cleanup_active_client(capture, "the pointer went on to another computer")
            .await;
        self.pending_jump = None;
        self.waiting_since = Some(Instant::now());
        self.motion_scale.reset();
        self.key_translator.reset();
        self.active_client = Some(handle);
        self.active_name = self.conn.client_name(handle);
        self.entry = entry;
        self.hopped_at = from_client.then(Instant::now);
        self.event_tx
            .send(ICaptureEvent::ClientEntered(handle))
            .expect("channel closed");
        let enter = ProtoEvent::Enter(to_proto_pos(to_capture_pos(entry)));
        if let Err(e) = self.conn.send(enter, handle).await {
            return self.handle_send_failure(capture, handle, e).await;
        }
        Ok(())
    }

    /// Tell the active client behind which edges of its screen the arrangement has something, so
    /// that it reports when the pointer gets there.
    ///
    /// Failing to send it ends the control like failing to send input. Sending starts a new
    /// connection if the old one is gone, for example because Mousehole was restarted there. Input
    /// sent over that one would be typed into a computer that was never entered, and that does not
    /// watch for the pointer to come back.
    async fn send_onward(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        let Some(from) = self.slot_of(handle) else {
            return Ok(());
        };
        let clients = self.clients();
        // the way back over the edge of entry is reported in any case
        let edges = EDGES
            .into_iter()
            .filter(|&edge| edge != self.entry)
            .filter(|&edge| neighbor(&clients, from, edge) != Neighbor::Nothing)
            .fold(0, |mask, edge| {
                mask | (1 << u8::from(to_proto_pos(to_capture_pos(edge))))
            });
        self.onward_sent = Some(Instant::now());
        if let Err(e) = self.conn.send(ProtoEvent::Onward(edges), handle).await {
            return self.handle_send_failure(capture, handle, e).await;
        }
        Ok(())
    }

    /// The list is repeated, because it can get lost, and because the client forgets it when it
    /// stops coming, for example if our `Leave` was lost.
    async fn repeat_onward(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let due = self
            .onward_sent
            .is_none_or(|at| at.elapsed() >= ONWARD_INTERVAL);
        match self.active_client {
            Some(active) if due && self.state == State::Sending => {
                self.send_onward(capture, active).await
            }
            _ => Ok(()),
        }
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
            CaptureRequest::Create(h, slot, t) => {
                self.add_capture(h, slot, t);
                self.create_captures(capture).await?;
            }
            CaptureRequest::SetDriven(driven) => self.driven = driven,
            CaptureRequest::Destroy(h) => {
                if self.active_client == Some(h) || self.source == Some(h) {
                    self.release_capture(capture, "it was moved, turned off or removed")
                        .await?;
                }
                self.remove_capture(h);
                self.create_captures(capture).await?;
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
        let is_client = self.clients().iter().any(|&(h, _)| h == handle);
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
            _ => self.pending_jump = Some((handle, Instant::now() + JUMP_TIMEOUT, None)),
        }
        Ok(())
    }

    /// Carry out a move that had to wait for the connection.
    async fn continue_jump(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let Some((handle, deadline, entry)) = self.pending_jump else {
            return Ok(());
        };
        if self.conn.ready(handle) {
            self.pending_jump = None;
            // a drag may have begun while waiting
            if entry.is_some() && !self.held_buttons.is_empty() {
                return Ok(());
            }
            match entry {
                Some(entry) => self.switch_to(capture, handle, entry).await?,
                None => self.enter(capture, handle).await?,
            }
        } else if self.conn.known_unusable(handle) {
            self.pending_jump = None;
            self.event_tx
                .send(ICaptureEvent::ActiveClientLost(
                    handle,
                    self.conn.refusal(handle),
                ))
                .expect("channel closed");
        } else if Instant::now() > deadline {
            log::info!("not moving to client {handle}: it did not connect in time");
            self.pending_jump = None;
        }
        Ok(())
    }

    /// Jump to a client, entering it from the side that the pointer would come from.
    async fn enter(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        let clients = self.clients();
        let Some(way) = route(&clients, handle) else {
            log::warn!("cannot jump to client {handle}: no computer leads to it");
            return Ok(());
        };
        let entry = way.last.opposite();
        if self.active_client.is_some() {
            return self.switch_to(capture, handle, entry).await;
        }
        // capture at the edge where the way to it starts
        let Neighbor::Computer(source) = neighbor(&clients, Slot::MIDDLE, way.first) else {
            return Ok(());
        };
        self.jump = Some(Jump {
            source,
            target: handle,
            entry,
            asked_at: Instant::now(),
        });
        if !capture.enter(to_capture_pos(way.first)).await? {
            self.jump = None;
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
                capture.release_in_place().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin {
            let jump = self
                .jump
                .take()
                .filter(|jump| jump.source == handle && jump.asked_at.elapsed() < JUMP_BEGIN);
            // The pointer of another computer is here, and that one decides where it goes.
            if jump.is_none() && self.driven {
                self.forget_capture(capture, "another computer is controlling this one")
                    .await;
                return capture.release_in_place().await;
            }
            let (target, entry) = jump.map_or_else(
                || (handle, from_proto_pos(to_proto_pos(pos.opposite()))),
                |jump| (jump.target, jump.entry),
            );
            if Some(target) != self.active_client {
                if !self.may_cross_to(target) {
                    return self
                        .release_capture(capture, "the pointer left it over another edge")
                        .await;
                }
                self.source = Some(handle);
                return self.switch_to(capture, target, entry).await;
            }
            self.source = Some(handle);
        }

        // Events from before the capture was released can arrive after the client was told that
        // we left. Sent now, a key would be pressed there that nothing releases again.
        let Some(active) = self.active_client else {
            return capture.release().await;
        };
        if self.source != Some(handle) {
            return Ok(());
        }

        let enter = ProtoEvent::Enter(to_proto_pos(to_capture_pos(self.entry)));

        let events = match event {
            CaptureEvent::Begin => vec![enter],
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => vec![enter],
                State::Sending => {
                    let e = self.scale_motion(e, active);
                    self.note_buttons(e);
                    let settings = self.keyboard.borrow();
                    let translation = Translation {
                        settings: &settings,
                        mac: cfg!(target_os = "macos"),
                        target: self.conn.peer_system(active),
                    };
                    let events = self.key_translator.translate(&translation, e);
                    events.into_iter().map(ProtoEvent::Input).collect()
                }
            },
        };

        if self.key_translator.take_lock_request() {
            self.event_tx
                .send(ICaptureEvent::LockClient(active))
                .expect("channel closed");
            // A locked screen cannot send the pointer back, and Windows+L has locked this
            // computer too.
            return self.release_capture(capture, "locking that computer").await;
        }

        for event in events {
            if let Err(e) = self.conn.send(event, active).await {
                return self.handle_send_failure(capture, active, e).await;
            }
        }
        Ok(())
    }

    fn note_buttons(&mut self, event: Event) {
        if let Event::Pointer(PointerEvent::Button { button, state, .. }) = event {
            if state == 0 {
                self.held_buttons.remove(&button);
            } else {
                self.held_buttons.insert(button);
            }
        }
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
        self.pending_jump = None;
        self.jump = None;
        self.active_client = None;
        self.source = None;
        self.held_buttons.clear();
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
        self.held_buttons.clear();
        self.onward_sent = None;
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            log::info!("stopped controlling {}: {reason}", self.active_name);
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
            // Keys that are down now, such as those of the release bind, will be released on
            // this computer, so the client never hears of it. `Leave` makes it release them as
            // well, but can get lost.
            let pressed: Vec<u32> = capture
                .take_pressed_keys()
                .into_iter()
                .map(|key| key as u32)
                .collect();
            for key in self.key_translator.release_all(&pressed) {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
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
        self.forget_capture(capture, reason).await;
        capture.release().await
    }

    /// Everything of [`Self::release_capture`] that comes before the backend lets go.
    async fn forget_capture(&mut self, capture: &mut InputCapture, reason: &str) {
        self.pending_jump = None;
        self.jump = None;
        self.source = None;
        self.cleanup_active_client(capture, reason).await;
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

/// How long the pointer's move to the next client waits for the connection. Later than that, the
/// user no longer expects it.
const HOP_TIMEOUT: Duration = Duration::from_secs(1);

/// After moving from one client to the next, the edges are ignored this long: a backend can report
/// the edge that the pointer rests at as soon as it starts to watch it, which would send the
/// pointer back and forth.
const HOP_SETTLE: Duration = Duration::from_millis(250);

/// how often the active client is told about its neighbors
pub(crate) const ONWARD_INTERVAL: Duration = Duration::from_millis(500);

const EDGES: [mousehole_ipc::Position; 4] = [
    mousehole_ipc::Position::Left,
    mousehole_ipc::Position::Right,
    mousehole_ipc::Position::Top,
    mousehole_ipc::Position::Bottom,
];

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

fn from_proto_pos(pos: mousehole_proto::Position) -> mousehole_ipc::Position {
    match pos {
        mousehole_proto::Position::Left => mousehole_ipc::Position::Left,
        mousehole_proto::Position::Right => mousehole_ipc::Position::Right,
        mousehole_proto::Position::Top => mousehole_ipc::Position::Top,
        mousehole_proto::Position::Bottom => mousehole_ipc::Position::Bottom,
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
        // nobody is left to tell if the daemon is gone already
        let _ = self.tx.send(self.on_drop.take().expect("item"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listen::PeerListener;
    use crate::{client::ClientManager, listen::ListenEvent, testing::Pair};
    use input_capture::Backend;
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
            installed: Default::default(),
            source: None,
            entry: mousehole_ipc::Position::Left,
            jump: None,
            driven: false,
            held_buttons: Default::default(),
            hopped_at: None,
            onward_sent: None,
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            motion_scale: Default::default(),
            key_translator: Default::default(),
            pending_jump: None,
            request_rx: channel().1,
            keyboard: Default::default(),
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

    impl CaptureTask {
        fn conn_clients(&self) -> &ClientManager {
            self.conn.client_manager()
        }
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
                task.add_capture(
                    0,
                    Slot::adjacent(mousehole_ipc::Position::Left),
                    CaptureType::Default,
                );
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
                task.add_capture(
                    0,
                    Slot::adjacent(mousehole_ipc::Position::Left),
                    CaptureType::Default,
                );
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
                task.add_capture(
                    handle,
                    Slot::adjacent(mousehole_ipc::Position::Left),
                    CaptureType::Default,
                );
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
                task.add_capture(
                    handle,
                    Slot::adjacent(mousehole_ipc::Position::Left),
                    CaptureType::Default,
                );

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
        task.add_capture(
            0,
            Slot::adjacent(mousehole_ipc::Position::Left),
            CaptureType::Default,
        );
        task.add_capture(
            1,
            Slot::adjacent(mousehole_ipc::Position::Left),
            CaptureType::EnterOnly,
        );
        task.add_capture(
            2,
            Slot::adjacent(mousehole_ipc::Position::Right),
            CaptureType::Default,
        );
        task.create_captures(&mut cap).await.expect("create");
        let mut set_enabled = async |task: &mut CaptureTask, enabled| {
            task.set_switching_enabled(&mut cap, enabled)
                .await
                .expect("set_switching_enabled");
        };

        set_enabled(&mut task, false).await;
        set_enabled(&mut task, false).await;
        // added while switching is suspended
        task.add_capture(
            3,
            Slot::adjacent(mousehole_ipc::Position::Top),
            CaptureType::Default,
        );
        set_enabled(&mut task, true).await;
        set_enabled(&mut task, true).await;
        set_enabled(&mut task, false).await;
        set_enabled(&mut task, true).await;
    }

    /// The next message of the arrangement that a controlled computer receives, ignoring pings
    /// and input. Pings are answered, or the connection would close.
    async fn next_message(listener: &mut PeerListener) -> ProtoEvent {
        let next = async {
            loop {
                let Some(ListenEvent::Msg { event, addr }) = listener.next().await else {
                    continue;
                };
                match event {
                    ProtoEvent::Ping => listener.reply(addr, ProtoEvent::Pong(true)).await,
                    ProtoEvent::Enter(_) | ProtoEvent::Leave(_) | ProtoEvent::Onward(_) => {
                        return event;
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("no message")
    }

    /// A computer with two others in a row to its right, and the one next to it in control.
    struct Chain {
        task: CaptureTask,
        events: Receiver<ICaptureEvent>,
        cap: InputCapture,
        near: PeerListener,
        far: PeerListener,
        near_handle: CaptureHandle,
        far_handle: CaptureHandle,
    }

    impl Chain {
        async fn new() -> Self {
            let mut pair = Pair::connect().await;
            let (far, far_handle) = pair.add_listener().await;
            let Pair {
                listener: mut near,
                conns,
                handle: near_handle,
                ..
            } = pair;
            let (mut task, events) = test_task_with(conns);
            let mut cap = dummy_capture().await;
            task.add_capture(near_handle, Slot::new(1, 0), CaptureType::Default);
            task.add_capture(far_handle, Slot::new(2, 0), CaptureType::Default);
            task.create_captures(&mut cap).await.expect("create");
            // only the near one has a capture at an edge
            assert_eq!(task.installed.keys().collect::<Vec<_>>(), [&near_handle]);

            task.handle_capture_event(&mut cap, (near_handle, CaptureEvent::Begin))
                .await
                .expect("begin");
            assert!(matches!(
                next_message(&mut near).await,
                ProtoEvent::Enter(mousehole_proto::Position::Left)
            ));
            task.handle_client_event(&mut cap, near_handle, ProtoEvent::Ack(0))
                .await
                .expect("ack");
            // there is one more to its right, and this computer is where it was entered from
            assert!(matches!(
                next_message(&mut near).await,
                ProtoEvent::Onward(0b0010)
            ));
            Self {
                task,
                events,
                cap,
                near,
                far,
                near_handle,
                far_handle,
            }
        }

        async fn receive(&mut self, handle: CaptureHandle, event: ProtoEvent) {
            self.task
                .handle_client_event(&mut self.cap, handle, event)
                .await
                .expect("client event");
        }
    }

    #[tokio::test]
    async fn the_pointer_travels_along_a_chain_and_back() {
        tokio::task::LocalSet::new()
            .run_until(async {
                use mousehole_proto::Position::{Left, Right};
                let mut chain = Chain::new().await;
                let (near, far) = (chain.near_handle, chain.far_handle);

                chain.receive(near, ProtoEvent::EdgeReached(Right)).await;
                assert_eq!(chain.task.active_client, Some(far));
                // input still comes from the capture of the near one
                assert_eq!(chain.task.source, Some(near));
                assert!(matches!(
                    next_message(&mut chain.near).await,
                    ProtoEvent::Leave(_)
                ));
                assert!(matches!(
                    next_message(&mut chain.far).await,
                    ProtoEvent::Enter(Left)
                ));
                chain.receive(far, ProtoEvent::Ack(0)).await;
                chain
                    .task
                    .handle_capture_event(&mut chain.cap, (near, KEY_DOWN))
                    .await
                    .expect("input");
                assert!(chain.task.key_translator.release_all(&[]).len() == 1);

                // the far one only knows that the pointer left the way it came
                chain.task.hopped_at = None;
                chain.receive(far, ProtoEvent::Leave(0)).await;
                assert_eq!(chain.task.active_client, Some(near));
                assert!(matches!(
                    next_message(&mut chain.near).await,
                    ProtoEvent::Enter(Right)
                ));
                chain.receive(near, ProtoEvent::Ack(0)).await;
                chain.receive(near, ProtoEvent::EdgeReached(Left)).await;
                assert_eq!(chain.task.active_client, None);
                assert_eq!(chain.task.source, None);
                let Chain { task, events, .. } = chain;
                assert_eq!(clients_left(task, events).await, 3);
            })
            .await;
    }

    #[tokio::test]
    async fn a_computer_that_sleeps_does_not_keep_the_pointer_from_coming_back() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut chain = Chain::new().await;
                let (near, far) = (chain.near_handle, chain.far_handle);
                let right = ProtoEvent::EdgeReached(mousehole_proto::Position::Right);
                chain.receive(near, right).await;
                chain.receive(far, ProtoEvent::Ack(0)).await;

                chain.task.conn_clients().set_alive(near, Some(false));
                chain.receive(far, ProtoEvent::Leave(0)).await;
                assert_eq!(chain.task.active_client, None);
            })
            .await;
    }

    #[tokio::test]
    async fn the_way_back_from_a_corner_works_past_a_computer_that_sleeps() {
        tokio::task::LocalSet::new()
            .run_until(async {
                use mousehole_proto::Position::Top;
                let mut chain = Chain::new().await;
                let (near, far) = (chain.near_handle, chain.far_handle);
                // the far one is above the near one instead
                chain
                    .task
                    .add_capture(far, Slot::new(1, -1), CaptureType::Default);
                chain
                    .task
                    .captures
                    .retain(|&(h, slot, _)| h != far || slot == Slot::new(1, -1));
                chain.receive(near, ProtoEvent::EdgeReached(Top)).await;
                assert_eq!(chain.task.active_client, Some(far));
                chain.receive(far, ProtoEvent::Ack(0)).await;

                chain.task.conn_clients().set_alive(near, Some(false));
                chain.task.hopped_at = None;
                chain.receive(far, ProtoEvent::Leave(0)).await;
                assert_eq!(chain.task.active_client, None);
            })
            .await;
    }

    #[tokio::test]
    async fn nothing_waits_on_after_a_connection_is_lost() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut chain = Chain::new().await;
                let (near, far) = (chain.near_handle, chain.far_handle);
                let deadline = Instant::now() + HOP_TIMEOUT;
                let entry = Some(mousehole_ipc::Position::Left);
                chain.task.pending_jump = Some((far, deadline, entry));
                chain
                    .task
                    .handle_send_failure(&mut chain.cap, near, ConnectionError::Connecting)
                    .await
                    .expect("release");
                assert!(chain.task.pending_jump.is_none());
                chain
                    .task
                    .continue_jump(&mut chain.cap)
                    .await
                    .expect("continue");
                assert_eq!(chain.task.active_client, None);
            })
            .await;
    }

    /// The backends ignore a jump while a mouse button is held.
    #[tokio::test]
    async fn a_jump_that_never_began_does_not_redirect_a_later_crossing() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut pair = Pair::connect().await;
                let (_far, far) = pair.add_listener().await;
                let near = pair.handle;
                let (mut task, _events) = test_task_with(pair.conns);
                let mut cap = dummy_capture().await;
                task.add_capture(near, Slot::new(1, 0), CaptureType::Default);
                task.add_capture(far, Slot::new(2, 0), CaptureType::Default);
                task.create_captures(&mut cap).await.expect("create");
                task.jump = Some(Jump {
                    source: near,
                    target: far,
                    entry: mousehole_ipc::Position::Left,
                    asked_at: Instant::now() - JUMP_BEGIN,
                });
                task.handle_capture_event(&mut cap, (near, CaptureEvent::Begin))
                    .await
                    .expect("begin");
                assert_eq!(task.active_client, Some(near));
            })
            .await;
    }

    #[tokio::test]
    async fn control_stays_when_the_next_computer_cannot_take_it() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut chain = Chain::new().await;
                let (near, far) = (chain.near_handle, chain.far_handle);
                let right = ProtoEvent::EdgeReached(mousehole_proto::Position::Right);
                chain.task.conn_clients().set_alive(far, Some(false));
                chain.receive(near, right).await;
                assert_eq!(chain.task.active_client, Some(near));

                // nor during a drag
                chain.task.conn_clients().set_alive(far, Some(true));
                chain.task.held_buttons.insert(input_event::BTN_LEFT);
                chain.receive(near, right).await;
                assert_eq!(chain.task.active_client, Some(near));

                // an edge without anything behind it does nothing
                chain.task.held_buttons.clear();
                let top = ProtoEvent::EdgeReached(mousehole_proto::Position::Top);
                chain.receive(near, top).await;
                assert_eq!(chain.task.active_client, Some(near));

                // removing the computer that the input comes from ends the control
                chain.receive(near, right).await;
                assert_eq!(chain.task.active_client, Some(far));
                chain
                    .task
                    .handle_request(&mut chain.cap, CaptureRequest::Destroy(near))
                    .await
                    .expect("destroy");
                assert_eq!(chain.task.active_client, None);
            })
            .await;
    }

    /// Another computer controls this one and says where its pointer goes.
    #[tokio::test]
    async fn a_driven_computer_does_not_move_on_to_its_own_clients() {
        let (mut task, events) = test_task();
        let mut cap = dummy_capture().await;
        task.add_capture(0, Slot::new(1, 0), CaptureType::Default);
        task.driven = true;
        task.handle_capture_event(&mut cap, (0, CaptureEvent::Begin))
            .await
            .expect("begin");
        assert_eq!(task.active_client, None);
        assert_eq!(clients_left(task, events).await, 0);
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
