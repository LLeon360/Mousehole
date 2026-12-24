//! Several computers in one process, each running the whole daemon on its own thread and talking
//! to the others over real connections on localhost. Their screens and input devices are
//! simulated, so that control can be followed through a chain of computers, which otherwise takes
//! three of them on a desk.
//!
//! A screen behaves like the real ones in what matters here: an edge with a capture on it takes
//! the input when the pointer is pushed against it, emulated movement does that just like a hand
//! does, and while the input is captured, emulated input is captured with it. That is what makes
//! computers that pass control around able to get it wrong.

use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use input_capture::{CaptureEvent, Position, scripted::Script};
use input_emulation::scripted::Sink;
use input_event::{
    BTN_LEFT, Event, KeyboardEvent, PointerEvent,
    scancode::Linux::{
        self, Key1, Key3, KeyA, KeyB, KeyC, KeyD, KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta,
        KeyLeftShift, KeyS,
    },
    shortcut::{Modifiers, Shortcut},
};
use mousehole_ipc::{FrontendEvent, FrontendRequest, Slot};
use mousehole_proto::ProtoEvent;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use webrtc_dtls::crypto::Certificate;

use crate::{
    config::Config,
    crypto,
    service::Service,
    testing::faults::{self, Fate, Filter},
};

/// width and height of every screen
const SIZE: i32 = 200;
/// how far one push of the hand moves the pointer
const STEP: i32 = 30;

/// How a system notices that the pointer is at an edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Os {
    /// reports the edge when the pointer gets there, not while it stays
    Windows,
    /// reports every movement against the edge, and moves the cursor inwards on release
    Mac,
    /// like Windows, and also when a capture appears under the pointer
    Linux,
}

#[derive(Default)]
struct State {
    x: i32,
    y: i32,
    /// edges that the last movement went beyond
    beyond: HashSet<Position>,
    barriers: HashSet<Position>,
    captured: Option<Position>,
    events: Option<UnboundedSender<(Position, CaptureEvent)>>,
    /// keys that the programs on this computer received as pressed, in order
    typed: Vec<u32>,
    /// keys and buttons that are down for the programs on this computer
    held: HashSet<u32>,
    /// how often the input was taken
    takeovers: u32,
    shortcuts: Vec<Shortcut>,
    shortcut_tx: Option<UnboundedSender<Shortcut>>,
    /// modifiers that are down on the keyboard
    modifiers: Modifiers,
}

pub(crate) struct Screen {
    os: Os,
    state: Mutex<State>,
}

impl Screen {
    fn new(os: Os) -> Arc<Self> {
        let state = State {
            x: SIZE / 2,
            y: SIZE / 2,
            ..Default::default()
        };
        Arc::new(Self {
            os,
            state: Mutex::new(state),
        })
    }

    fn take(state: &mut State, pos: Position) {
        state.captured = Some(pos);
        state.takeovers += 1;
        if let Some(events) = &state.events {
            let _ = events.send((pos, CaptureEvent::Begin));
        }
    }

    fn input(state: &State, event: Event) {
        if let (Some(pos), Some(events)) = (state.captured, &state.events) {
            let _ = events.send((pos, CaptureEvent::Input(event)));
        }
    }

    /// The pointer is moved, by the hand of the user or by emulation.
    fn motion(&self, dx: i32, dy: i32) {
        let state = &mut *self.state.lock().unwrap();
        if state.captured.is_some() {
            let (dx, dy) = (dx as f64, dy as f64);
            let motion = PointerEvent::Motion { time: 0, dx, dy };
            return Self::input(state, Event::Pointer(motion));
        }
        let (x, y) = (state.x + dx, state.y + dy);
        let beyond: HashSet<Position> = [
            (x < 0, Position::Left),
            (x >= SIZE, Position::Right),
            (y < 0, Position::Top),
            (y >= SIZE, Position::Bottom),
        ]
        .into_iter()
        .filter_map(|(over, pos)| over.then_some(pos))
        .collect();
        state.x = x.clamp(0, SIZE - 1);
        state.y = y.clamp(0, SIZE - 1);
        let crossed = beyond.iter().copied().find(|pos| {
            state.barriers.contains(pos) && (self.os == Os::Mac || !state.beyond.contains(pos))
        });
        state.beyond = beyond;
        // Without a button held: the backends report no crossing during a drag on a Mac.
        if let Some(pos) = crossed {
            if self.os != Os::Mac || !state.held.contains(&BTN_LEFT) {
                Self::take(state, pos);
            }
        }
    }

    fn key(&self, key: u32, down: bool) {
        let state = &mut *self.state.lock().unwrap();
        let linux = Linux::try_from(key).expect("key");
        if let Some(modifier) = Modifiers::of_key(linux) {
            state.modifiers = if down {
                state.modifiers.with(modifier)
            } else {
                state.modifiers.without(modifier)
            };
        }
        // Linux backends only see the keyboard while they capture, so this is left to the daemon.
        let pressed = state
            .shortcuts
            .iter()
            .find(|s| self.os != Os::Linux && down && s.matches(state.modifiers, linux));
        if let (Some(&shortcut), Some(tx)) = (pressed, &state.shortcut_tx) {
            let _ = tx.send(shortcut);
            return;
        }
        // The programs here saw it being pressed, so they see the release as well, also while
        // the input is captured. The Windows and Mac backends let it through, and on Linux the
        // programs lose the keyboard.
        if !down {
            state.held.remove(&key);
        }
        if state.captured.is_some() {
            let event = KeyboardEvent::Key {
                time: 0,
                key,
                state: down.into(),
            };
            return Self::input(state, Event::Keyboard(event));
        }
        if down && state.held.insert(key) {
            state.typed.push(key);
        }
    }

    fn button(&self, down: bool) {
        let state = &mut *self.state.lock().unwrap();
        if !down {
            state.held.remove(&BTN_LEFT);
        }
        if state.captured.is_some() {
            let event = PointerEvent::Button {
                time: 0,
                button: BTN_LEFT,
                state: down.into(),
            };
            return Self::input(state, Event::Pointer(event));
        }
        if down {
            state.held.insert(BTN_LEFT);
        }
    }
}

impl Script for Screen {
    fn start(&self, events: UnboundedSender<(Position, CaptureEvent)>) {
        let state = &mut *self.state.lock().unwrap();
        state.events = Some(events);
        state.barriers.clear();
        state.captured = None;
    }

    fn create(&self, pos: Position) {
        let state = &mut *self.state.lock().unwrap();
        state.barriers.insert(pos);
        let under_pointer = match pos {
            Position::Left => state.x == 0,
            Position::Right => state.x == SIZE - 1,
            Position::Top => state.y == 0,
            Position::Bottom => state.y == SIZE - 1,
        };
        if self.os == Os::Linux && under_pointer && state.captured.is_none() {
            Self::take(state, pos);
        }
    }

    fn destroy(&self, pos: Position) {
        let state = &mut *self.state.lock().unwrap();
        state.barriers.remove(&pos);
        if state.captured == Some(pos) {
            state.captured = None;
        }
    }

    fn release(&self) {
        let state = &mut *self.state.lock().unwrap();
        let Some(pos) = state.captured.take() else {
            return;
        };
        if self.os == Os::Mac {
            match pos {
                Position::Left => state.x = state.x.max(24),
                Position::Right => state.x = state.x.min(SIZE - 24),
                Position::Top => state.y = state.y.max(24),
                Position::Bottom => state.y = state.y.min(SIZE - 24),
            }
        }
    }

    fn set_shortcuts(&self, shortcuts: Vec<Shortcut>, tx: UnboundedSender<Shortcut>) -> bool {
        let state = &mut *self.state.lock().unwrap();
        state.shortcuts = shortcuts;
        state.shortcut_tx = Some(tx);
        self.os != Os::Linux
    }

    fn enter(&self, pos: Position) -> bool {
        let state = &mut *self.state.lock().unwrap();
        let possible = self.os != Os::Linux
            && state.captured.is_none()
            && !state.held.contains(&BTN_LEFT)
            && state.barriers.contains(&pos);
        if possible {
            Self::take(state, pos);
        }
        possible
    }
}

impl Sink for Screen {
    fn consume(&self, event: Event) {
        match event {
            Event::Pointer(PointerEvent::Motion { dx, dy, .. }) => {
                self.motion(dx as i32, dy as i32)
            }
            Event::Pointer(PointerEvent::Button { state, .. }) => self.button(state != 0),
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => self.key(key, state != 0),
            _ => {}
        }
    }
}

enum Command {
    /// stop doing anything, like a suspended computer
    Sleep(Duration),
    /// end without closing any connection, like a computer that loses power
    Stop,
}

struct Running {
    commands: UnboundedSender<Command>,
    thread: thread::JoinHandle<()>,
}

/// What a computer is set up with.
pub(crate) struct Setup {
    pub(crate) os: Os,
    /// its place on the desk
    pub(crate) place: (i8, i8),
}

pub(crate) const fn at(os: Os, x: i8, y: i8) -> Setup {
    Setup { os, place: (x, y) }
}

struct Computer {
    screen: Arc<Screen>,
    dir: PathBuf,
    faults: Arc<Mutex<Option<Filter>>>,
    running: Option<Running>,
}

pub(crate) struct Desk {
    computers: Vec<Computer>,
    dir: PathBuf,
}

/// Tests that use ports are run one after the other, or two could be given the same one.
/// Ports that a test has taken, which another one running at the same time must not get.
static PORTS: Mutex<Vec<u16>> = Mutex::new(Vec::new());

fn free_port() -> u16 {
    loop {
        let udp = std::net::UdpSocket::bind("0.0.0.0:0").expect("free port");
        let port = udp.local_addr().expect("address").port();
        // the data connection listens on the same number
        let mut taken = PORTS.lock().unwrap();
        if !taken.contains(&port) && std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            taken.push(port);
            return port;
        }
    }
}

impl Desk {
    /// Computers that all know each other, arranged as `setups` places them.
    pub(crate) fn new(name: &str, setups: &[Setup]) -> Self {
        Self::with_config(name, setups, |_, _| String::new())
    }

    /// `extra(i, j)` adds lines to what computer `i` says about computer `j`, and `extra(i, i)`
    /// to what it says about itself.
    pub(crate) fn with_config(
        name: &str,
        setups: &[Setup],
        extra: impl Fn(usize, usize) -> String,
    ) -> Self {
        let dir = std::env::temp_dir().join(format!("mh-sim-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let identities: Vec<(PathBuf, u16, String)> = (0..setups.len())
            .map(|i| {
                let dir = dir.join(i.to_string());
                std::fs::create_dir_all(&dir).expect("directory");
                let cert: Certificate =
                    crypto::load_or_generate_key_and_cert(&dir.join("cert.pem")).expect("cert");
                (dir, free_port(), crypto::certificate_fingerprint(&cert))
            })
            .collect();
        let computers = setups
            .iter()
            .enumerate()
            .map(|(i, setup)| {
                let (dir, port, _) = &identities[i];
                let mut config =
                    format!("port = {port}\n{}[authorized_fingerprints]\n", extra(i, i));
                for (j, (_, _, fp)) in identities.iter().enumerate() {
                    if i != j {
                        config += &format!("\"{fp}\" = \"computer {j}\"\n");
                    }
                }
                for (j, (_, port, fp)) in identities.iter().enumerate() {
                    if i == j {
                        continue;
                    }
                    let x = setups[j].place.0 - setup.place.0;
                    let y = setups[j].place.1 - setup.place.1;
                    config += &format!(
                        "[[clients]]\nslot = [{x}, {y}]\nips = [\"127.0.0.1\"]\nport = {port}\n\
                         fingerprint = \"{fp}\"\nactivate_on_startup = true\n{}",
                        extra(i, j)
                    );
                }
                std::fs::write(dir.join("config.toml"), config).expect("config");
                Computer {
                    screen: Screen::new(setup.os),
                    dir: dir.clone(),
                    faults: Default::default(),
                    running: None,
                }
            })
            .collect();
        let mut desk = Self { computers, dir };
        for i in 0..setups.len() {
            desk.start(i);
        }
        desk.until("every computer captures its edges", |desk| {
            desk.computers
                .iter()
                .all(|c| !c.screen.state.lock().unwrap().barriers.is_empty())
        });
        desk
    }

    pub(crate) fn start(&mut self, i: usize) {
        let computer = &mut self.computers[i];
        assert!(computer.running.is_none());
        let screen = computer.screen.clone();
        let dir = computer.dir.clone();
        let faults = computer.faults.clone();
        let (commands, mut command_rx) = unbounded_channel();
        let thread = thread::Builder::new()
            .name(format!("computer {i}"))
            .spawn(move || {
                input_capture::scripted::install(screen.clone());
                input_emulation::scripted::install(screen);
                faults::install(Arc::new(move |event: &ProtoEvent| {
                    let filter = faults.lock().unwrap().clone();
                    filter.map_or(Fate::Deliver, |f| f(event))
                }));
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                let config = dir.join("config.toml");
                let cert = dir.join("cert.pem");
                let service = async move {
                    let config = Config::from_command_line(&[
                        "mousehole",
                        "--config",
                        config.to_str().expect("path"),
                        "--cert-path",
                        cert.to_str().expect("path"),
                        "--capture-backend",
                        "dummy",
                        "--emulation-backend",
                        "dummy",
                        "daemon",
                    ])
                    .expect("config");
                    let mut service = Service::new(config).await.expect("service");
                    service.run().await.expect("run");
                };
                let commands = async move {
                    loop {
                        match command_rx.recv().await {
                            Some(Command::Sleep(duration)) => thread::sleep(duration),
                            Some(Command::Stop) | None => return,
                        }
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&runtime, async {
                    tokio::select! {
                        _ = service => {}
                        _ = commands => {}
                    }
                });
            })
            .expect("thread");
        computer.running = Some(Running { commands, thread });
    }

    /// Computer `i` loses power.
    pub(crate) fn stop(&mut self, i: usize) {
        if let Some(running) = self.computers[i].running.take() {
            let _ = running.commands.send(Command::Stop);
            running.thread.join().expect("computer");
        }
        let state = &mut *self.computers[i].screen.state.lock().unwrap();
        state.captured = None;
        state.barriers.clear();
        state.held.clear();
    }

    pub(crate) fn sleep(&self, i: usize, duration: Duration) {
        let running = self.computers[i].running.as_ref().expect("running");
        let _ = running.commands.send(Command::Sleep(duration));
    }

    /// Lose or delay what computer `i` sends from now on.
    pub(crate) fn faults(
        &self,
        i: usize,
        filter: impl Fn(&ProtoEvent) -> Fate + Send + Sync + 'static,
    ) {
        *self.computers[i].faults.lock().unwrap() = Some(Arc::new(filter));
    }

    pub(crate) fn no_faults(&self) {
        for computer in &self.computers {
            *computer.faults.lock().unwrap() = None;
        }
    }

    /// Ask the daemon of computer `i` for something, as its window does.
    pub(crate) fn request(&self, i: usize, request: FrontendRequest) {
        let socket = self.computers[i].dir.join("config.sock");
        let mut stream = UnixStream::connect(socket).expect("daemon");
        let mut lines = BufReader::new(stream.try_clone().expect("socket")).lines();
        for request in [request, FrontendRequest::Ping(1)] {
            let line = serde_json::to_string(&request).expect("request");
            writeln!(stream, "{line}").expect("send");
        }
        let done = serde_json::to_string(&FrontendEvent::Pong(1)).expect("event");
        assert!(lines.any(|line| line.expect("event") == done), "no answer");
    }

    /// Where computer `i` has computer `j`, as saved in its configuration.
    pub(crate) fn place_of(&self, i: usize, j: usize) -> String {
        let config =
            std::fs::read_to_string(self.computers[i].dir.join("config.toml")).expect("config");
        let config: toml::Table = config.parse().expect("toml");
        let port = |dir: &PathBuf| {
            let text = std::fs::read_to_string(dir.join("config.toml")).expect("config");
            let table: toml::Table = text.parse().expect("toml");
            table["port"].as_integer()
        };
        let port = port(&self.computers[j].dir);
        let client = config["clients"]
            .as_array()
            .expect("clients")
            .iter()
            .find(|c| c.get("port").and_then(|p| p.as_integer()) == port)
            .expect("client");
        match client.get("slot") {
            Some(slot) => slot.to_string().replace(' ', ""),
            None => client["position"].as_str().expect("position").to_string(),
        }
    }

    pub(crate) fn motion(&self, i: usize, dx: i32, dy: i32) {
        self.computers[i].screen.motion(dx, dy);
    }

    pub(crate) fn key(&self, i: usize, key: Linux, down: bool) {
        self.computers[i].screen.key(key as u32, down);
    }

    pub(crate) fn button(&self, i: usize, down: bool) {
        self.computers[i].screen.button(down);
    }

    pub(crate) fn captured(&self, i: usize) -> bool {
        self.computers[i]
            .screen
            .state
            .lock()
            .unwrap()
            .captured
            .is_some()
    }

    pub(crate) fn takeovers(&self, i: usize) -> u32 {
        self.computers[i].screen.state.lock().unwrap().takeovers
    }

    pub(crate) fn put_pointer(&self, i: usize, x: i32, y: i32) {
        let mut state = self.computers[i].screen.state.lock().unwrap();
        (state.x, state.y) = (x, y);
        state.beyond.clear();
    }

    /// The keys that are down on each computer.
    pub(crate) fn held(&self) -> Vec<Vec<u32>> {
        self.computers
            .iter()
            .map(|c| {
                c.screen
                    .state
                    .lock()
                    .unwrap()
                    .held
                    .iter()
                    .copied()
                    .collect()
            })
            .collect()
    }

    pub(crate) fn nothing_held(&mut self) {
        self.until("no key is left down", |desk| {
            desk.held().iter().all(Vec::is_empty)
        });
    }

    /// The computer on which a key typed on the keyboard of `from` arrives. `None` if it goes
    /// nowhere.
    pub(crate) fn typing_goes_to(&self, from: usize) -> Option<usize> {
        let count = |key: u32| -> Vec<usize> {
            self.computers
                .iter()
                .map(|c| {
                    let state = c.screen.state.lock().unwrap();
                    state.typed.iter().filter(|&&k| k == key).count()
                })
                .collect()
        };
        for _ in 0..3 {
            let key = KeyS as u32;
            let before = count(key);
            self.computers[from].screen.key(key, true);
            pause(40);
            self.computers[from].screen.key(key, false);
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(150) {
                let after = count(key);
                if let Some(i) = (0..after.len()).find(|&i| after[i] > before[i]) {
                    return Some(i);
                }
                pause(5);
            }
        }
        None
    }

    pub(crate) fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting until {what}"
            );
            pause(10);
        }
    }

    /// Move the mouse of `from` in one direction until its keyboard types on `target`.
    pub(crate) fn push(&self, from: usize, dx: i32, dy: i32, target: usize) {
        let start = Instant::now();
        let mut at = self.typing_goes_to(from);
        while at != Some(target) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "typing on computer {from} goes to {at:?}, not to {target}; {}",
                self.describe()
            );
            // a user who does not get across pulls back and pushes again
            for _ in 0..12 {
                self.motion(from, dx * STEP, dy * STEP);
                pause(20);
                if self.typing_is_at(from, target) {
                    break;
                }
            }
            pause(100);
            at = self.typing_goes_to(from);
            if at != Some(target) {
                self.motion(from, -dx * STEP, -dy * STEP);
                pause(300);
                at = self.typing_goes_to(from);
            }
        }
    }

    fn typing_is_at(&self, from: usize, target: usize) -> bool {
        self.typing_goes_to(from) == Some(target)
    }

    pub(crate) fn describe(&self) -> String {
        self.computers
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let s = c.screen.state.lock().unwrap();
                format!(
                    "computer {i}: pointer {},{} captured {:?} barriers {:?} held {:?}; ",
                    s.x, s.y, s.captured, s.barriers, s.held
                )
            })
            .collect()
    }

    /// Press the shortcut that returns control, which has to work in every state.
    pub(crate) fn release_shortcut(&self, i: usize) {
        let chord = [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];
        for key in chord {
            self.key(i, key, true);
            pause(10);
        }
        pause(50);
        for key in chord {
            self.key(i, key, false);
        }
        pause(50);
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        for i in 0..self.computers.len() {
            if thread::panicking() {
                // a failed computer must not turn the failure of the test into an abort
                if let Some(running) = self.computers[i].running.take() {
                    let _ = running.commands.send(Command::Stop);
                }
            } else {
                self.stop(i);
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn pause(millis: u64) {
    thread::sleep(Duration::from_millis(millis));
}

fn log_to_test_output() {
    let _ = env_logger::builder().is_test(true).try_init();
}

/// three computers in a row: 0, 1, 2
fn row(name: &str, os: [Os; 3]) -> Desk {
    Desk::new(name, &[at(os[0], 0, 0), at(os[1], 1, 0), at(os[2], 2, 0)])
}

const OSES: [[Os; 3]; 4] = [
    [Os::Windows, Os::Windows, Os::Windows],
    [Os::Mac, Os::Windows, Os::Linux],
    [Os::Windows, Os::Mac, Os::Mac],
    [Os::Linux, Os::Linux, Os::Windows],
];

#[test]
fn control_travels_along_a_row_and_back() {
    log_to_test_output();
    for (n, os) in OSES.into_iter().enumerate() {
        let mut desk = row(&format!("row{n}"), os);
        for _ in 0..2 {
            desk.push(0, 1, 0, 1);
            desk.push(0, 1, 0, 2);
            desk.push(0, -1, 0, 1);
            desk.push(0, -1, 0, 0);
        }
        desk.nothing_held();
        assert!(!desk.captured(0), "{os:?}: {}", desk.describe());
    }
}

/// Once the pointer has arrived, it stays: nothing sends it back and forth on its own.
#[test]
fn control_does_not_bounce() {
    log_to_test_output();
    for (n, os) in OSES.into_iter().enumerate() {
        let desk = row(&format!("bounce{n}"), os);
        for (dx, target) in [(1, 1), (1, 2), (-1, 1), (-1, 0)] {
            desk.push(0, dx, 0, target);
            let before: Vec<u32> = (0..3).map(|i| desk.takeovers(i)).collect();
            // the hand rests, and then trembles away from the edge it came over
            for _ in 0..5 {
                desk.motion(0, dx * 2, 1);
                pause(100);
                desk.motion(0, dx * 2, -1);
            }
            assert_eq!(
                desk.typing_goes_to(0),
                Some(target),
                "{os:?}: {}",
                desk.describe()
            );
            let after: Vec<u32> = (0..3).map(|i| desk.takeovers(i)).collect();
            assert_eq!(before, after, "{os:?} at {target}: {}", desk.describe());
        }
    }
}

#[test]
fn keys_held_across_a_move_do_not_stay_down() {
    log_to_test_output();
    let mut desk = row("held", [Os::Windows, Os::Mac, Os::Windows]);
    desk.push(0, 1, 0, 1);
    desk.key(0, KeyLeftShift, true);
    desk.key(0, KeyA, true);
    desk.until("the keys are down on the middle one", |d| {
        d.held()[1].len() == 2
    });
    for _ in 0..30 {
        desk.motion(0, STEP, 0);
        pause(30);
    }
    assert_eq!(desk.typing_goes_to(0), Some(2), "{}", desk.describe());
    desk.until("they are released there", |d| d.held()[1].is_empty());
    desk.key(0, KeyA, false);
    desk.key(0, KeyLeftShift, false);
    desk.nothing_held();
    desk.push(0, -1, 0, 0);
    desk.nothing_held();
}

#[test]
fn a_drag_stays_on_its_computer_and_the_release_shortcut_works_from_the_end_of_the_row() {
    log_to_test_output();
    let mut desk = row("drag", [Os::Windows, Os::Windows, Os::Windows]);
    desk.push(0, 1, 0, 1);
    desk.button(0, true);
    pause(100);
    for _ in 0..30 {
        desk.motion(0, STEP, 0);
        pause(20);
    }
    assert_eq!(desk.typing_goes_to(0), Some(1), "{}", desk.describe());
    desk.button(0, false);
    pause(100);
    desk.push(0, 1, 0, 2);
    desk.nothing_held();
    desk.release_shortcut(0);
    assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
    desk.nothing_held();
}

#[test]
fn computers_around_a_corner() {
    log_to_test_output();
    let mut desk = Desk::new(
        "corner",
        &[
            at(Os::Windows, 0, 0),
            at(Os::Mac, 1, 0),
            at(Os::Linux, 1, -1),
        ],
    );
    desk.push(0, 1, 0, 1);
    desk.push(0, 0, -1, 2);
    desk.push(0, 0, 1, 1);
    desk.push(0, -1, 0, 0);
    // past the one in between while it is off
    desk.push(0, 1, 0, 1);
    desk.push(0, 0, -1, 2);
    desk.stop(1);
    pause(2500);
    // away from the edge that the pointer still rests at from the visit before
    desk.motion(0, 0, -STEP);
    let start = Instant::now();
    while desk.captured(0) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{}",
            desk.describe()
        );
        desk.motion(0, 0, STEP);
        pause(50);
    }
    assert_eq!(desk.typing_goes_to(0), Some(0));
}

#[test]
fn a_computer_that_disappears_does_not_keep_the_keyboard() {
    log_to_test_output();
    // the one in the middle of the way, and the one at its end
    for (n, gone) in [1, 2].into_iter().enumerate() {
        let mut desk = row(&format!("gone{n}"), [Os::Windows, Os::Windows, Os::Mac]);
        desk.push(0, 1, 0, 1);
        desk.push(0, 1, 0, 2);
        desk.stop(gone);
        pause(2500);
        let start = Instant::now();
        while desk.captured(0) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{}",
                desk.describe()
            );
            desk.motion(0, -STEP, 0);
            pause(50);
        }
        assert_eq!(desk.typing_goes_to(0), Some(0));
    }
}

#[test]
fn a_computer_that_sleeps_does_not_keep_the_keyboard() {
    log_to_test_output();
    let mut desk = row("sleep", [Os::Windows, Os::Windows, Os::Windows]);
    desk.push(0, 1, 0, 1);
    desk.push(0, 1, 0, 2);
    desk.key(0, KeyB, true);
    desk.until("the key is down", |d| !d.held()[2].is_empty());
    desk.sleep(2, Duration::from_secs(6));
    pause(2800);
    desk.motion(0, 1, 0);
    pause(100);
    assert!(!desk.captured(0), "{}", desk.describe());
    desk.key(0, KeyB, false);
    pause(4000);
    desk.nothing_held();
    // and it can be reached again once it is awake
    desk.push(0, 1, 0, 1);
    desk.push(0, 1, 0, 2);
    desk.push(0, -1, 0, 1);
    desk.push(0, -1, 0, 0);
}

#[test]
fn the_pointer_stays_in_front_of_a_computer_that_is_off() {
    log_to_test_output();
    let mut desk = row("off", [Os::Windows, Os::Mac, Os::Windows]);
    desk.stop(2);
    desk.push(0, 1, 0, 1);
    for _ in 0..30 {
        desk.motion(0, STEP, 0);
        pause(50);
    }
    assert_eq!(desk.typing_goes_to(0), Some(1), "{}", desk.describe());
    desk.push(0, -1, 0, 0);
}

/// The connection to a computer can be replaced while nothing is typed, for example because
/// Mousehole was restarted there. It must not go on taking input it never agreed to, which its
/// user could not send back over the edge.
#[test]
fn a_restart_of_the_controlled_computer_returns_control() {
    log_to_test_output();
    for restarted in [1, 2] {
        let mut desk = row(&format!("restart{restarted}"), [Os::Windows; 3]);
        desk.push(0, 1, 0, 1);
        if restarted == 2 {
            desk.push(0, 1, 0, 2);
        }
        desk.stop(restarted);
        desk.start(restarted);
        pause(3000);
        // Either control has come back, or the restarted computer still is controlled properly,
        // and the pointer can leave it over its edge.
        for _ in 0..40 {
            desk.motion(0, -STEP, 0);
            pause(50);
        }
        assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
        desk.nothing_held();
    }
}

/// A computer that someone else controls still can be taken back by its own user.
#[test]
fn the_user_of_a_controlled_computer_can_get_to_the_others() {
    log_to_test_output();
    let mut desk = row("driven", [Os::Windows, Os::Mac, Os::Windows]);
    desk.push(0, 1, 0, 1);
    pause(700);
    // Its own edge to the right leads nowhere while another computer's pointer is there. Pushing
    // there only tells that computer, which moves its pointer on.
    desk.push(1, -1, 0, 0);
    pause(200);
    assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
    desk.put_pointer(1, SIZE / 2, SIZE / 2);
    desk.push(1, 1, 0, 2);
    desk.push(1, -1, 0, 1);
    desk.nothing_held();
}

/// A `Leave` that is lost must not keep the edges of the other computer from working for good.
/// Builds without chaining do not list their neighbors, so nothing else tells it either.
#[test]
fn a_lost_leave_does_not_block_the_other_computer() {
    log_to_test_output();
    for (n, old_build) in [false, true].into_iter().enumerate() {
        let desk = row(&format!("lostleave{n}"), [Os::Windows; 3]);
        desk.faults(0, move |event| match event {
            ProtoEvent::Onward(_) if old_build => Fate::Lose,
            ProtoEvent::Leave(_) => Fate::Lose,
            _ => Fate::Deliver,
        });
        desk.push(0, 1, 0, 1);
        pause(300);
        desk.release_shortcut(0);
        assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
        desk.no_faults();
        pause(2500);
        // the user of computer 1 goes to their other computer
        desk.put_pointer(1, SIZE / 2, SIZE / 2);
        let start = Instant::now();
        while desk.typing_goes_to(1) != Some(2) {
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "old build {old_build}: {}",
                desk.describe()
            );
            // try the edge to the other one, and the one back to the computer that left
            for dx in [1, -1] {
                for _ in 0..8 {
                    desk.motion(1, dx * STEP, 0);
                    pause(20);
                    if desk.typing_goes_to(1) == Some(2) {
                        break;
                    }
                }
                if desk.typing_goes_to(1) == Some(2) {
                    break;
                }
                pause(1500);
                desk.release_shortcut(1);
                desk.put_pointer(1, SIZE / 2, SIZE / 2);
            }
        }
    }
}

/// Messages between computers can be lost or arrive late. Whatever happens then, control has to
/// come back, and no key may stay down.
#[test]
fn control_recovers_after_a_bad_network() {
    log_to_test_output();
    let seeds: u64 =
        std::env::var("MOUSEHOLE_SIM_SEEDS").map_or(2, |v| v.parse().expect("a number"));
    let first: u64 =
        std::env::var("MOUSEHOLE_SIM_FIRST").map_or(0, |v| v.parse().expect("a number"));
    for seed in first..first + seeds {
        bad_network(seed);
    }
}

fn random(state: &mut u64, below: u64) -> u64 {
    // xorshift, so that a run can be repeated
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % below
}

fn bad_network(seed: u64) {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let os = OSES[random(&mut state, 4) as usize];
    let corner = random(&mut state, 2) == 1;
    let third = if corner { (1, -1) } else { (2, 0) };
    let desk = Desk::new(
        &format!("bad{seed}"),
        &[
            at(os[0], 0, 0),
            at(os[1], 1, 0),
            at(os[2], third.0, third.1),
        ],
    );
    let lose = random(&mut state, 25);
    let delay = random(&mut state, 40);
    for i in 0..3 {
        let rng = Mutex::new(state ^ (i as u64 + 1));
        desk.faults(i, move |_| {
            let rng = &mut *rng.lock().unwrap();
            if random(rng, 100) < lose {
                Fate::Lose
            } else if random(rng, 100) < delay {
                Fate::Delay(Duration::from_millis(random(rng, 300)))
            } else {
                Fate::Deliver
            }
        });
    }
    // the user of computer 0 moves about, and now and then the others touch their mice
    let keys = [
        KeyA,
        KeyB,
        KeyC,
        KeyD,
        KeyLeftCtrl,
        KeyLeftShift,
        KeyLeftAlt,
    ];
    for _ in 0..random(&mut state, 60) + 40 {
        let who = if random(&mut state, 10) == 0 {
            1 + random(&mut state, 2) as usize
        } else {
            0
        };
        match random(&mut state, 20) {
            0 => desk.key(0, keys[random(&mut state, 7) as usize], true),
            1 | 2 => desk.key(0, keys[random(&mut state, 7) as usize], false),
            3 => desk.button(0, true),
            4 | 5 => desk.button(0, false),
            6 if random(&mut state, 4) == 0 => desk.sleep(
                1 + random(&mut state, 2) as usize,
                Duration::from_millis(random(&mut state, 3000)),
            ),
            _ => {
                let (dx, dy) = [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 0), (-1, 0)]
                    [random(&mut state, if corner { 6 } else { 2 }) as usize];
                for _ in 0..random(&mut state, 10) + 1 {
                    desk.motion(who, dx * STEP, dy * STEP);
                    pause(15);
                }
            }
        }
        pause(random(&mut state, 80));
    }
    desk.no_faults();
    let context = format!("seed {seed}, {os:?}, corner {corner}, lose {lose}%, late {delay}%");
    // everybody lets go
    for i in 0..3 {
        for key in keys {
            desk.key(i, key, false);
        }
        desk.button(i, false);
    }
    pause(3500);
    for i in 0..3 {
        desk.release_shortcut(i);
    }
    pause(1500);
    for i in 0..3 {
        assert_eq!(
            desk.typing_goes_to(i),
            Some(i),
            "{context}: {}",
            desk.describe()
        );
    }
    pause(1000);
    assert!(
        desk.held().iter().all(Vec::is_empty),
        "keys left down, {context}: {}",
        desk.describe()
    );
    // and everything works as before
    for i in 0..3 {
        desk.put_pointer(i, SIZE / 2, SIZE / 2);
    }
    pause(1200);
    desk.push(0, 1, 0, 1);
    if corner {
        desk.push(0, 0, -1, 2);
        desk.push(0, 0, 1, 1);
    } else {
        desk.push(0, 1, 0, 2);
        desk.push(0, -1, 0, 1);
    }
    desk.push(0, -1, 0, 0);
}

/// Ctrl, Alt and a number, typed on the keyboard of `from`.
fn shortcut(desk: &Desk, from: usize, number: Linux) {
    for (key, down) in [
        (KeyLeftCtrl, true),
        (KeyLeftAlt, true),
        (number, true),
        (number, false),
        (KeyLeftAlt, false),
        (KeyLeftCtrl, false),
    ] {
        desk.key(from, key, down);
        pause(20);
    }
    pause(400);
}

#[test]
fn shortcuts_jump_along_the_row_and_back() {
    log_to_test_output();
    for (n, os) in OSES.into_iter().enumerate() {
        let mut desk = Desk::with_config(
            &format!("jump{n}"),
            &[at(os[0], 0, 0), at(os[1], 1, 0), at(os[2], 2, 0)],
            // every computer has its own number, or they would agree on others between them
            |i, j| match i == j {
                true => format!("shortcuts.home = \"ctrl+alt+{}\"\n", j + 1),
                false => format!("shortcut = \"ctrl+alt+{}\"\n", j + 1),
            },
        );
        // Connect to the one in between first. A jump past a computer that was never connected
        // leads back home over the edge, as past one that cannot be reached.
        desk.push(0, 1, 0, 2);
        desk.push(0, -1, 0, 0);
        desk.put_pointer(0, SIZE / 2, SIZE / 2);
        // from the computer itself, which the Linux backends cannot do
        let can_jump = os[0] != Os::Linux;
        if can_jump {
            shortcut(&desk, 0, Key3);
            assert_eq!(
                desk.typing_goes_to(0),
                Some(2),
                "{os:?}: {}",
                desk.describe()
            );
            desk.push(0, -1, 0, 1);
        } else {
            desk.push(0, 1, 0, 1);
        }
        shortcut(&desk, 0, Key3);
        assert_eq!(
            desk.typing_goes_to(0),
            Some(2),
            "{os:?}: {}",
            desk.describe()
        );
        desk.push(0, -1, 0, 1);
        desk.push(0, 1, 0, 2);
        shortcut(&desk, 0, Key1);
        assert_eq!(
            desk.typing_goes_to(0),
            Some(0),
            "{os:?}: {}",
            desk.describe()
        );
        desk.nothing_held();
    }
}

#[test]
fn a_change_in_the_middle_of_a_row_returns_control() {
    log_to_test_output();
    let mut desk = row("change", [Os::Windows; 3]);
    let to_end = |desk: &Desk| {
        desk.push(0, 1, 0, 1);
        desk.push(0, 1, 0, 2);
    };
    // game mode at the end of the row
    to_end(&desk);
    desk.request(2, FrontendRequest::SetSwitchingEnabled(false));
    pause(300);
    assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
    desk.request(2, FrontendRequest::SetSwitchingEnabled(true));
    pause(1200);
    // the computer that the input comes through is turned off in the window
    to_end(&desk);
    desk.request(0, FrontendRequest::Activate(0, false));
    pause(200);
    assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
    // without it, the next one behind takes its place
    desk.put_pointer(0, SIZE / 2, SIZE / 2);
    desk.push(0, 1, 0, 2);
    desk.push(0, -1, 0, 0);
    desk.request(0, FrontendRequest::Activate(0, true));
    pause(300);
    // moved somewhere else while it is controlled
    to_end(&desk);
    desk.request(0, FrontendRequest::UpdatePosition(1, Slot::new(0, 1)));
    pause(200);
    assert_eq!(desk.typing_goes_to(0), Some(0), "{}", desk.describe());
    desk.nothing_held();
}

/// A build from before chaining ignores the list of neighbors. A row ends there, and the way
/// back works.
#[test]
fn a_computer_that_does_not_report_edges_ends_the_row() {
    log_to_test_output();
    let desk = row("oldmiddle", [Os::Windows; 3]);
    desk.faults(0, |event| match event {
        ProtoEvent::Onward(_) => Fate::Lose,
        _ => Fate::Deliver,
    });
    desk.push(0, 1, 0, 1);
    for _ in 0..30 {
        desk.motion(0, STEP, 0);
        pause(30);
    }
    assert_eq!(desk.typing_goes_to(0), Some(1), "{}", desk.describe());
    desk.push(0, -1, 0, 0);
}

/// Computers that are not connected to the one where a computer was moved hear of it through
/// the others.
#[test]
fn the_shared_desk_map_reaches_all_computers() {
    log_to_test_output();
    let mut desk = row("map", [Os::Windows; 3]);
    pause(1500);
    desk.request(0, FrontendRequest::SetSharedDeskMap(true));
    pause(500);
    // computer 2 goes above computer 1
    desk.request(0, FrontendRequest::UpdatePosition(1, Slot::new(1, -1)));
    desk.until("computer 1 has computer 2 above it", |d| {
        d.place_of(1, 2) == "top"
    });
    desk.until("computer 2 has computer 1 below it", |d| {
        d.place_of(2, 1) == "bottom"
    });
    desk.until("computer 2 has computer 0 at the bottom left", |d| {
        d.place_of(2, 0) == "[-1,1]"
    });
    pause(1000);
    desk.push(0, 1, 0, 1);
    desk.push(0, 0, -1, 2);
    desk.push(0, 0, 1, 1);
    desk.push(0, -1, 0, 0);
}
