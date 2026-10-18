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
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_ipc::DeviceLostReason;
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::connect::{LanMouseConnection, LanMouseConnectionError};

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
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// the active (controlled) client became unavailable and capture was
    /// released automatically — i.e. an input send failed because the peer
    /// disconnected or reported it can no longer emulate input. Distinct from
    /// a deliberate release (edge-cross / release-bind), which does not emit
    /// this. Surfaced to the user as a desktop notification.
    ActiveClientLost(CaptureHandle, DeviceLostReason),
    /// Control returned to this machine: the capture was released for the
    /// currently-active client (edge-cross back, a peer taking over, the
    /// release bind, or a send error). Emitted only when a client was
    /// actually active, so the frontend can clear its control-location
    /// indicator. Counterpart to [`ICaptureEvent::ClientEntered`].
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
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// enable/disable edge switching (suspend = `false`)
    SetSwitchingEnabled(bool),
    /// set the dedicated snap-back / return bind
    SetReturnBind(Vec<scancode::Linux>),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        return_bind: Vec<scancode::Linux>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            return_bind: Rc::new(RefCell::new(return_bind)),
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
        pos: lan_mouse_ipc::Position,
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

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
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
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnection,
    /// per-client instant until which we refuse to (re)cross onto a client
    /// that just failed to accept input (unreachable / unresolved / dropped
    /// mid-handshake). Without this, the pointer hitting the edge of an
    /// unreachable client spins enter->send-fails->release->enter hundreds of
    /// times a second. We instead back off for `CROSS_RETRY_COOLDOWN`
    /// and let the pointer stay local, retrying only once per interval so a
    /// client that comes back online is picked up again.
    cross_cooldown: HashMap<CaptureHandle, Instant>,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    return_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    state: State,
    /// when `false`, edge switching is suspended: no barriers are created, so
    /// local input is never captured at the screen edges.
    switching_enabled: bool,
    /// when the current capture entered `WaitingForAck`, i.e. the pointer has
    /// crossed onto a client and grabbed local input but the client hasn't
    /// acknowledged the handshake yet. The watchdog auto-releases if this
    /// exceeds `ACK_TIMEOUT` so a client that never acks (transport up but
    /// emulation wedged / packets dropped) can't trap the cursor at the edge
    /// with only the release-bind to recover. `None` once acked or
    /// released.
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

    fn get_pos(&self, handle: CaptureHandle) -> Position {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .1
    }

    fn get_type(&self, handle: CaptureHandle) -> CaptureType {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .expect("no such capture")
            .2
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
                        CaptureRequest::Release => { /* nothing to do */ }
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

        let r = self.do_capture_session(&mut capture).await;

        // A capture session can end (backend error or stream close) while
        // control is still on a remote client. Emit ClientLeft + clear the
        // per-task state so (a) the ClientEntered/ClientLeft pairing stays
        // balanced and the frontend clears its control-location indicator
        // rather than leaving a stuck toast, and (b) a stale
        // active_client / state doesn't survive into the next session — which
        // would otherwise drop events from other handles and suppress the next
        // ClientEntered for the same handle.
        if let Some(handle) = self.active_client.take() {
            self.state = State::default();
            self.waiting_since = None;
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
        }

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // while switching is suspended we keep the configured captures but do
        // not install any barriers, so the local edges never grab input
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

    /// Suspend or resume edge switching at runtime. Suspending releases the
    /// pointer and tears down every barrier so local input is no longer
    /// captured at the screen edges; resuming reinstalls the barriers for the
    /// configured captures. No-op if the state is unchanged.
    async fn set_switching_enabled(
        &mut self,
        capture: &mut InputCapture,
        enabled: bool,
    ) -> Result<(), CaptureError> {
        if self.switching_enabled == enabled {
            return Ok(());
        }
        let captures = self.captures.clone();
        if enabled {
            log::info!("resuming edge switching");
            // Install the barriers *before* flipping `switching_enabled`, and
            // roll back any partial creation on error. Otherwise a mid-loop
            // `create` failure would leave the backend's `id_map` half-populated
            // with `switching_enabled == true`; the task would terminate and, on
            // its next start, `create_captures` would re-create the already-known
            // handles and trip `InputCapture::create`'s `assert!` (panic).
            let mut created: Vec<CaptureHandle> = Vec::new();
            for (handle, pos, _type) in captures {
                let r = tokio::select! {
                    r = capture.create(handle, pos) => r,
                    _ = self.cancellation_token.cancelled() => {
                        Self::rollback_creates(capture, &created).await;
                        return Ok(());
                    }
                };
                match r {
                    Ok(()) => created.push(handle),
                    Err(e) => {
                        Self::rollback_creates(capture, &created).await;
                        return Err(e);
                    }
                }
            }
            self.switching_enabled = true;
        } else {
            log::info!("suspending edge switching");
            self.switching_enabled = false;
            self.release_capture(capture).await?;
            // Destroy *every* barrier even if one fails (rather than bailing on
            // the first `?`), so the backend's `id_map` is cleared as fully as
            // possible before we surface the error. The first error is still
            // returned once the loop finishes — that propagates up through
            // `do_capture_session`, which terminates and recreates the
            // `InputCapture`; the fresh instance starts from an empty `id_map`,
            // so this is the intended recovery path, not a swallowed error.
            let mut first_err = None;
            for (handle, _pos, _type) in captures {
                if let Err(e) = capture.destroy(handle).await {
                    log::warn!("suspend: failed to destroy capture {handle}: {e}");
                    first_err.get_or_insert(e);
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
        }
        Ok(())
    }

    /// Destroy a set of just-created captures (in reverse order) after a failed
    /// or cancelled resume, so the backend's `id_map` doesn't keep entries the
    /// wrapper state no longer reflects. Best-effort: destroy errors are logged
    /// and ignored since we're already unwinding.
    async fn rollback_creates(capture: &mut InputCapture, created: &[CaptureHandle]) {
        for &handle in created.iter().rev() {
            if let Err(e) = capture.destroy(handle).await {
                log::warn!("rollback: failed to destroy capture {handle}: {e}");
            }
        }
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        let mut watchdog = tokio::time::interval(WATCHDOG_TICK);
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                _ = watchdog.tick() => self.check_ack_watchdog(capture).await?,
                (handle, event) = self.conn.recv() => {
                    if let Some(active) = self.active_client {
                        if handle != active {
                            // we only care about events coming from the client we are currently connected to
                            // only `Ack` and `Leave` are relevant
                            continue
                        }
                    }

                    match event {
                        // connection acknowlegded => set state to Sending
                        ProtoEvent::Ack(_) => {
                            log::info!("client {handle} acknowledged the connection!");
                            self.state = State::Sending;
                            // handshake completed: disarm the trap watchdog
                            self.waiting_since = None;
                            // a healthy handshake clears any prior cross backoff
                            // so a client that recovered isn't held off
                            self.cross_cooldown.remove(&handle);
                        }
                        // client disconnected
                        ProtoEvent::Leave(_) => {
                            log::info!("releasing capture: left remote client device region");
                            self.release_capture(capture).await?;
                        },
                        _ => {}
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Reenable => { /* already active */ },
                    CaptureRequest::Release => self.release_capture(capture).await?,
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p, t);
                        if self.switching_enabled {
                            capture.create(h, p).await?;
                        }
                    }
                    CaptureRequest::Destroy(h) => {
                        // If we're destroying the client control is currently
                        // on (deactivate/remove while crossed), release first so
                        // the pointer returns local, the peer gets key-up/Leave,
                        // and ClientLeft is emitted — otherwise the barrier just
                        // vanishes with active_client left set, stranding the
                        // control-location indicator.
                        if self.active_client == Some(h) {
                            self.release_capture(capture).await?;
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
                },
                _ = self.cancellation_token.cancelled() => break,
            }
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

        let release_pressed = {
            let release_bind = self.release_bind.borrow();
            bind_triggered(&release_bind, |b| capture.keys_pressed(b))
        };
        if release_pressed {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        // Dedicated snap-back / return bind: a separate, opt-in
        // convenience shortcut that returns control home.
        let snap_back = {
            let return_bind = self.return_bind.borrow();
            bind_triggered(&return_bind, |b| capture.keys_pressed(b))
        };
        if snap_back {
            log::info!("releasing capture: return-bind (snap-back) pressed");
            return self.release_capture(capture).await;
        }

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(self.get_pos(handle)) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            // Belt-and-suspenders: refuse to cross onto a client we have
            // already confirmed cannot emulate input (last `Pong(false)`),
            // instead of activating it and grabbing the pointer for one event
            // until the first `send` bounces. A never-pinged client is allowed
            // through so the lazy connect + first Ping/Pong can happen.
            if self.conn.known_unusable(handle) {
                debounce!(
                    PREV_LOG_UNUSABLE,
                    Duration::from_millis(500),
                    log::warn!(
                        "not crossing onto client {handle}: it reports input \
                         emulation is unavailable"
                    )
                );
                return self.release_capture(capture).await;
            }
            // Back off from a client that just failed to accept input
            // (unreachable / unresolved / dropped mid-handshake). Without
            // this the pointer pinned against its edge spins
            // enter->send-fails->release->enter hundreds of times a second
            //. We stay local until the cooldown elapses, then retry
            // once — so a client that comes back online is picked up again.
            if in_cross_cooldown(&self.cross_cooldown, handle, Instant::now()) {
                debounce!(
                    PREV_LOG_COOLDOWN,
                    Duration::from_millis(500),
                    log::debug!(
                        "not crossing onto client {handle}: backing off after a \
                         recent failed connection attempt"
                    )
                );
                return self.release_capture(capture).await;
            }
            // Direct edge-to-edge switch (A→B) with no intervening release:
            // clean up the outgoing client first (drain held keys as key-ups +
            // zero modifiers + Leave + ClientLeft) so it isn't left with
            // phantom-held modifiers until its watchdog times out. We
            // keep the local capture held — control moves straight to B — so
            // this is `cleanup_active_client`, not `release_capture`. A no-op
            // when nothing was active (the plain local→B cross).
            self.cleanup_active_client(capture).await;
            self.state = State::WaitingForAck;
            // start the dead-man's-switch clock: if the client doesn't ack
            // within `ACK_TIMEOUT`, the watchdog auto-releases the grab.
            self.waiting_since = Some(Instant::now());
            self.active_client.replace(handle);
            self.event_tx
                .send(ICaptureEvent::ClientEntered(handle))
                .expect("channel closed");
        }

        let opposite_pos = to_proto_pos(self.get_pos(handle).opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter(opposite_pos),
                State::Sending => ProtoEvent::Input(e),
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            let reason = match e {
                LanMouseConnectionError::TargetEmulationDisabled => {
                    DeviceLostReason::EmulationUnavailable
                }
                // The handshake hadn't been acknowledged yet — usually the peer
                // is offline / unreachable (wrong address, powered off), though
                // it can also be a reachable peer dropping mid-handshake. We
                // label it "couldn't reach" since that's the common case and
                // only affects the notification wording.
                _ if self.state != State::Sending => DeviceLostReason::Unreachable,
                _ => DeviceLostReason::Disconnected,
            };
            // debounce both the log and the user-facing notification so a
            // burst of failing sends produces at most one of each per window
            debounce!(PREV_LOG, DUR, {
                log::warn!("releasing capture: {e}");
                self.event_tx
                    .send(ICaptureEvent::ActiveClientLost(handle, reason))
                    .expect("channel closed");
            });
            // Clear the active client so a subsequent barrier-cross restarts
            // the handshake cleanly (re-emitting `ClientEntered`). We
            // deliberately use the bare `release()` + clear rather than
            // `release_capture()`: the send just failed, so pushing key-ups /
            // `Leave` down the same broken connection would only fail again.
            // Reset `state` explicitly too: the next activation guard already
            // forces `WaitingForAck`, but resetting here keeps the field from
            // being observably left in `Sending` after the client is gone.
            let was_active = self.active_client.take();
            self.state = State::WaitingForAck;
            self.waiting_since = None;
            // arm the cross backoff so we don't immediately re-enter this
            // client on the next edge hit
            self.cross_cooldown
                .insert(handle, Instant::now() + CROSS_RETRY_COOLDOWN);
            // `ActiveClientLost` drives the desktop notification; the
            // control-location indicator instead listens for
            // `ClientLeft`, so emit that too — directly rather than via
            // `release_capture()` to avoid pushing key-ups / `Leave` down the
            // just-failed connection. Emitted once (not debounced) and only if
            // a client was actually active, keeping it paired with the prior
            // `ClientEntered`.
            if let Some(handle) = was_active {
                self.event_tx
                    .send(ICaptureEvent::ClientLeft(handle))
                    .expect("channel closed");
            }
            capture.release().await?;
        }
        Ok(())
    }

    /// Dead-man's switch: if the pointer has been grabbed and waiting for
    /// the client's handshake ack longer than `ACK_TIMEOUT`, release the grab
    /// locally so a client that never acks — transport up but emulation wedged,
    /// or its ack silently dropped — can't confine the cursor at the screen
    /// edge and swallow all input until the user hunts for the release-bind.
    /// The client is backed off (`cross_cooldown`) like an unreachable one so
    /// the next edge hit doesn't immediately re-trap the pointer, and reported
    /// lost so the frontend/notification reflects it.
    async fn check_ack_watchdog(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        if !ack_watchdog_expired(self.state, self.waiting_since, Instant::now()) {
            return Ok(());
        }
        if let Some(handle) = self.active_client {
            log::warn!(
                "releasing capture: client {handle} did not acknowledge within \
                 {ACK_TIMEOUT:?}; auto-releasing so the cursor isn't trapped at the \
                 screen edge"
            );
            self.cross_cooldown
                .insert(handle, Instant::now() + CROSS_RETRY_COOLDOWN);
            self.event_tx
                .send(ICaptureEvent::ActiveClientLost(
                    handle,
                    DeviceLostReason::Unreachable,
                ))
                .expect("channel closed");
        }
        // release_capture clears `waiting_since`, drains held keys, and emits
        // `ClientLeft` (balancing the earlier `ClientEntered`).
        self.release_capture(capture).await
    }

    /// Drain the held-key/modifier state and notify the currently-active
    /// client (if any) that control is leaving it: synthesized key-ups for
    /// every still-pressed key, a zeroed modifier mask, a `Leave`, and a
    /// `ClientLeft` for the frontend. Takes the client out of `active_client`.
    ///
    /// This is the cleanup half of [`release_capture`], split out so it can
    /// also run on a *direct* edge-to-edge switch (A→B) where the pointer never
    /// returns local: the outgoing client must still be cleaned up, but
    /// the local capture stays held for the incoming client. Callers that want
    /// the pointer back on this machine must call `capture.release()` after.
    async fn cleanup_active_client(&mut self, capture: &mut InputCapture) {
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook and clear the control-location
            // indicator. Sent before the network teardown below so we
            // never race against the peer disappearing.
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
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
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // whatever the reason for releasing, we're no longer waiting on an ack
        self.waiting_since = None;
        self.cleanup_active_client(capture).await;
        capture.release().await
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
    static PREV_LOG_UNUSABLE: Cell<Option<Instant>> = const { Cell::new(None) };
    static PREV_LOG_COOLDOWN: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// how long to wait before retrying a cross onto a client that just failed to
/// accept input, so an unreachable/unresolved client doesn't busy-loop the
/// pointer at its screen edge.
const CROSS_RETRY_COOLDOWN: Duration = Duration::from_secs(1);

/// dead-man's switch: how long the pointer may stay grabbed in `WaitingForAck`
/// (crossed onto a client but not yet acknowledged) before we auto-release it
/// locally. Without this, a client whose transport is up but whose emulation is
/// wedged (or whose ack is silently dropped) confines the cursor and swallows
/// all input until the user finds the release-bind.
const ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// how often the capture watchdog checks the `WaitingForAck` dwell time.
const WATCHDOG_TICK: Duration = Duration::from_millis(200);

/// whether `handle` is still within its cross-retry backoff window at `now`.
fn in_cross_cooldown(
    cooldown: &HashMap<CaptureHandle, Instant>,
    handle: CaptureHandle,
    now: Instant,
) -> bool {
    cooldown.get(&handle).is_some_and(|&until| now < until)
}

/// whether the ack watchdog should fire: we're still `WaitingForAck` and the
/// pointer has been grabbed without an ack for at least `ACK_TIMEOUT`.
/// Once acked (`state == Sending`) or released (`waiting_since == None`) it
/// never fires.
fn ack_watchdog_expired(state: State, waiting_since: Option<Instant>, now: Instant) -> bool {
    state == State::WaitingForAck
        && waiting_since.is_some_and(|since| now.duration_since(since) >= ACK_TIMEOUT)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

/// Whether a release-style key bind (the emergency `release_bind` or the
/// dedicated snap-back `return_bind`) should fire and return control
/// home.
///
/// An empty bind means the shortcut is disabled — this must be treated as
/// "never fire" rather than delegated to the key check, because the underlying
/// `keys_pressed(&[])` is vacuously `true` (every key in an empty set is
/// pressed) and would otherwise release capture on *every* input event.
fn bind_triggered(
    bind: &[scancode::Linux],
    keys_pressed: impl FnOnce(&[scancode::Linux]) -> bool,
) -> bool {
    !bind.is_empty() && keys_pressed(bind)
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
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
    use crate::client::ClientManager;
    use input_capture::{Backend, Position};
    use input_event::scancode::Linux::{KeyHome, KeyLeftAlt, KeyLeftCtrl};
    use webrtc_dtls::crypto::Certificate;

    /// A minimal [`CaptureTask`] with no active client and no real peers, used
    /// to drive the suspend/resume state machine against the dummy backend. The
    /// channels and connection are kept inert: the methods under test
    /// (`create_captures` / `set_switching_enabled`) only touch the configured
    /// captures and the [`InputCapture`] wrapper, and `release_capture` is a
    /// no-op while `active_client` is `None`.
    fn test_task() -> CaptureTask {
        test_task_with_events().0
    }

    fn test_task_with_events() -> (CaptureTask, Receiver<ICaptureEvent>) {
        let (event_tx, event_rx) = channel();
        let (_req_tx, request_rx) = channel();
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert");
        let (alive_tx, _alive_rx) = channel();
        let conn = LanMouseConnection::new(
            cert,
            ClientManager::default(),
            Default::default(),
            channel().0,
            alive_tx,
        );
        let task = CaptureTask {
            active_client: None,
            backend: Some(Backend::Dummy),
            cancellation_token: CancellationToken::new(),
            captures: Vec::new(),
            conn,
            cross_cooldown: Default::default(),
            event_tx,
            request_rx,
            release_bind: Rc::new(RefCell::new(Vec::new())),
            return_bind: Rc::new(RefCell::new(Vec::new())),
            state: State::default(),
            switching_enabled: true,
            waiting_since: None,
        };
        (task, event_rx)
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
                let (mut task, events) = test_task_with_events();
                let mut cap = InputCapture::new(Some(Backend::Dummy))
                    .await
                    .expect("dummy");
                task.active_client = Some(0);
                task.release_capture(&mut cap).await.expect("release");
                task.release_capture(&mut cap).await.expect("release");
                assert_eq!(clients_left(task, events).await, 1);

                // crossing onto a peer that cannot be reached
                let (mut task, events) = test_task_with_events();
                task.add_capture(0, Position::Left, CaptureType::Default);
                task.handle_capture_event(&mut cap, (0, CaptureEvent::Begin))
                    .await
                    .expect("handle event");
                assert_eq!(clients_left(task, events).await, 1);
            })
            .await;
    }

    /// Resuming after a suspend (and resuming with a capture added while
    /// suspended) must reinstall barriers without tripping
    /// `InputCapture::create`'s `assert!(!id_map.contains_key(..))`. This pins
    /// the invariant the resume rollback protects: the wrapper's installed set
    /// always matches the backend's `id_map`, so a create is never issued for a
    /// handle that is already present.
    #[tokio::test]
    async fn suspend_resume_reinstalls_without_double_create() {
        let mut task = test_task();
        let mut cap = InputCapture::new(Some(Backend::Dummy))
            .await
            .expect("dummy capture");

        // two configured captures at distinct edges, installed while enabled
        task.add_capture(0, Position::Left, CaptureType::Default);
        task.add_capture(1, Position::Right, CaptureType::Default);
        task.create_captures(&mut cap)
            .await
            .expect("initial install");

        // suspend: every barrier is torn down
        task.set_switching_enabled(&mut cap, false)
            .await
            .expect("suspend");

        // a capture added while suspended must be installed on resume; resuming
        // must also re-create the two that suspend tore down — without panicking
        task.add_capture(2, Position::Top, CaptureType::Default);
        task.set_switching_enabled(&mut cap, true)
            .await
            .expect("resume");

        // a second cycle is the regression case: previously a half-populated
        // id_map could survive a resume and double-create on the next start
        task.set_switching_enabled(&mut cap, false)
            .await
            .expect("suspend 2");
        task.set_switching_enabled(&mut cap, true)
            .await
            .expect("resume 2");

        // redundant transitions are no-ops, not errors
        task.set_switching_enabled(&mut cap, true)
            .await
            .expect("resume no-op");

        cap.terminate().await.expect("terminate");
    }

    /// Multiple captures sharing one screen edge must each be tracked across a
    /// suspend/resume cycle: the shared position is created once but only torn
    /// down when the last handle there is removed, so resume re-creates exactly
    /// what was configured.
    #[tokio::test]
    async fn suspend_resume_handles_shared_edge() {
        let mut task = test_task();
        let mut cap = InputCapture::new(Some(Backend::Dummy))
            .await
            .expect("dummy capture");

        task.add_capture(0, Position::Left, CaptureType::Default);
        task.add_capture(1, Position::Left, CaptureType::Default);
        task.create_captures(&mut cap)
            .await
            .expect("initial install");

        task.set_switching_enabled(&mut cap, false)
            .await
            .expect("suspend");
        task.set_switching_enabled(&mut cap, true)
            .await
            .expect("resume");

        cap.terminate().await.expect("terminate");
    }

    #[test]
    fn bind_disabled_when_empty() {
        // an empty bind is "disabled" and must never fire, even though the
        // underlying key check is vacuously true for an empty set. This guards
        // both release_bind and return_bind against `release_bind = []`.
        assert!(!bind_triggered(&[], |_| true));
        assert!(!bind_triggered(&[], |_| false));
    }

    #[test]
    fn bind_fires_only_when_all_keys_pressed() {
        let bind = [KeyLeftCtrl, KeyLeftAlt, KeyHome];
        // the bind is forwarded verbatim to the key check
        assert!(bind_triggered(&bind, |b| {
            assert_eq!(b, bind);
            true
        }));
        assert!(!bind_triggered(&bind, |_| false));
    }

    #[test]
    fn cross_cooldown_gates_reentry() {
        let now = Instant::now();
        let mut cooldown = HashMap::new();

        // no entry -> may cross
        assert!(!in_cross_cooldown(&cooldown, 0, now));

        // arm the backoff for handle 0
        cooldown.insert(0, now + CROSS_RETRY_COOLDOWN);
        assert!(in_cross_cooldown(&cooldown, 0, now));
        // an unrelated client is unaffected
        assert!(!in_cross_cooldown(&cooldown, 1, now));
        // still blocked just before expiry, free once it elapses
        assert!(in_cross_cooldown(
            &cooldown,
            0,
            now + CROSS_RETRY_COOLDOWN - Duration::from_millis(1)
        ));
        assert!(!in_cross_cooldown(
            &cooldown,
            0,
            now + CROSS_RETRY_COOLDOWN + Duration::from_millis(1)
        ));
    }

    #[test]
    fn ack_watchdog_fires_only_after_timeout_while_waiting() {
        let start = Instant::now();

        // not grabbed / not waiting on an ack -> never fires
        assert!(!ack_watchdog_expired(State::WaitingForAck, None, start));
        assert!(!ack_watchdog_expired(
            State::Sending,
            Some(start),
            start + ACK_TIMEOUT * 2
        ));

        // grabbed and waiting: blocked until the timeout elapses, then fires
        assert!(!ack_watchdog_expired(
            State::WaitingForAck,
            Some(start),
            start
        ));
        assert!(!ack_watchdog_expired(
            State::WaitingForAck,
            Some(start),
            start + ACK_TIMEOUT - Duration::from_millis(1)
        ));
        assert!(ack_watchdog_expired(
            State::WaitingForAck,
            Some(start),
            start + ACK_TIMEOUT
        ));

        // once acked (Sending) the same dwell time no longer trips it
        assert!(!ack_watchdog_expired(
            State::Sending,
            Some(start),
            start + ACK_TIMEOUT
        ));
    }
}
