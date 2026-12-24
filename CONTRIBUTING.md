# Contributing to Mousehole

Bug reports, fixes and features are welcome. Before a larger change, please open an issue and
describe what you have in mind, so that nobody builds something that does not fit.

[DOC.md](DOC.md) explains how Mousehole works and why it is built this way. Read the section about
the part you want to change first.

## Building

Install the libraries for your system as described in the README under
[Building from source](README.md#building-from-source). Then:

```sh
cargo build --workspace
cargo run
```

The environment variable `MOUSEHOLE_LOG_LEVEL` sets how much is logged, for example to `debug`.

On Windows, run these commands in the MSYS2 MINGW64 shell. Mousehole can also be built with the Visual
Studio Build Tools and the libraries from [gvsbuild](https://github.com/wingtk/gvsbuild/releases),
which have to be in `PATH`. The release workflow does that.

If you do not work on the window, you can leave out GTK. `mousehole` then runs the daemon, and you control it with `mousehole cli`:

```sh
cargo build --no-default-features --features layer_shell_capture,libei_capture,wlroots_emulation,libei_emulation,rdp_emulation,x11_emulation
```

The features other than `gtk` select Linux backends and do nothing on Windows and macOS.

### The Accessibility permission on macOS

macOS ties this permission to the signature of the app. `cargo bundle` signs without a certificate, so
macOS identifies the app by the hash of the exact build, and each new build loses the permission
without a message. The entry under Privacy & Security → Accessibility stays switched on, but it belongs
to the old build. The new one shows "Input capture is off", and other computers show that it does not
accept input. Switching the entry off and on does not help. Remove it with the minus button, add the
new `Mousehole.app`, and restart Mousehole.

`scripts/macos-dev.sh` avoids this, because it signs every build with the same local certificate.

To build only the bundle:

```sh
scripts/makeicns.sh            # creates the icon
cargo bundle --release         # creates target/release/bundle/osx/Mousehole.app
scripts/copy-macos-dylib.sh "target/release/bundle/osx/Mousehole.app/Contents/MacOS/mousehole"
```

## Checks

Run the same checks as the continuous integration before you open a pull request:

```sh
scripts/ci.sh                                              # Linux and macOS
powershell -ExecutionPolicy Bypass -File scripts\ci.ps1     # Windows
```

They check the formatting, run clippy with warnings treated as errors, and run all tests. You can
also run them before every commit with the git hook in this repository:

```sh
git config core.hooksPath .githooks
```

The hook formats the code and stops the commit if any file has changes that are not staged. Check
and stage them, then commit again.

Code for another operating system is not compiled on yours, so these checks can pass although you
have broken it. On Linux, `scripts/check-macos.sh` checks the types in the macOS code of the window
and of both input crates. Windows code is only compiled on Windows.

## Testing without a second computer

### Automated tests with two daemons

Two scripts start two daemons on one Linux computer, let them connect, and check the result. They use
the `dummy` backends, which neither read nor control your keyboard and mouse.

```sh
cargo build --workspace
scripts/clipboard-e2e.sh        # needs Xvfb, xclip, openssl, and python3 with Pillow
scripts/file-transfer-e2e.sh    # needs Xvfb, openssl and sha256sum
```

Quit your own Mousehole first, because the first script uses the default port 4242. Run them after a
change to the data connection, the clipboard, files, authorization or the command line.

One test is not part of `cargo test`, because it needs a network that supports multicast. Run it
after a change to `src/discovery.rs`:

```sh
cargo test -p mousehole -- --ignored
```

### Several computers in one process

Three computers are hard to try by hand, so [`src/simulation.rs`](src/simulation.rs) runs that many
daemons inside one test, connected over localhost. Each has a virtual screen in place of the capture
and emulation backends, which behaves at the edges as Windows, macOS or the Wayland layer shell do.
The tests move the pointer across them, lose and delay messages, and stop computers. They are part of
`cargo test` on Linux. They show that the daemons act correctly on what a backend reports,
not that a real backend reports it.

One of them moves the pointer at random on a bad network. Run more of it after a change to how
control moves between computers:

```sh
MOUSEHOLE_SIM_SEEDS=40 cargo test -p mousehole --lib bad_network -- --nocapture
```

### A second daemon that only logs input

On Linux, you can cross to a second daemon on your own computer. It uses the `dummy` emulation
backend, which writes every event to the log instead of acting on it. This is enough to work on
capture, on how control returns, and on authorization.

```sh
cargo build --workspace
mkdir -p /tmp/mousehole-b/run && chmod 700 /tmp/mousehole-b/run

# the second daemon has its own configuration, certificate, socket and port, and no clipboard
second() {
  env -u XDG_CONFIG_HOME -u DISPLAY -u WAYLAND_DISPLAY \
    HOME=/tmp/mousehole-b XDG_RUNTIME_DIR=/tmp/mousehole-b/run \
    target/debug/mousehole --port 4243 --capture-backend dummy --emulation-backend dummy "$@"
}
second daemon
```

Start your own Mousehole as usual. In a third terminal, define `second` again and authorize your own
computer, with the fingerprint from its Settings page. Then add the second daemon as a client. It is
placed on the left.

```sh
second cli authorize-key first <fingerprint>
target/debug/mousehole cli add-client --ips 127.0.0.1 --port 4243
target/debug/mousehole cli activate <id>
```

Move the pointer against the left edge. The window reports that the second daemon is not authorized
and offers to authorize it. Afterwards, moving against the edge again crosses over, and your input
appears in the log of the second daemon. Use the release shortcut to come back, since the second
daemon has no screen edge that could bring the pointer back.

### One backend alone

These commands need no configuration and no connection. Both really take over your input, so save your
work first.

```sh
cargo run -- test-capture      # logs what is captured at all four edges; Escape returns the pointer
cargo run -- test-emulation    # moves the pointer until you press Ctrl+C
```

To test a certain backend, put `--capture-backend` or `--emulation-backend` before the command. The
possible values are in `cargo run -- --help`.

## Testing with two computers

Automated tests cannot cover capture, emulation, the clipboard or permissions, so changes to them have
to be tried on real computers. [TESTING.md](TESTING.md) has the steps and what to expect.

## Reporting a problem

Please include the operating system and version of both computers, the desktop on Linux, the commit
(`mousehole --version`), the step in [TESTING.md](TESTING.md) if there is one, what happened instead
of the expected result, and the log of both computers. TESTING.md also says how to get a detailed log.

## Code and comments

- The reader to write for is a developer who has just cloned the repository and wants to fix one
  thing. A comment should tell them what they cannot see in the code, such as a quirk of an operating
  system, an order that matters, or why the simpler solution fails. Leave out what the code already
  says and how it used to be. Git keeps the history. Say what the code does, and mention what it
  does not do only if a reader would otherwise expect it or try to change it.
- `input-capture`, `input-emulation` and `input-event` still receive fixes from the
  project that Mousehole is based on (see the README). Keep their files and structure, and keep
  changes there small, so that these merges stay possible. A fix that is not specific to Mousehole
  also helps if it is offered there.
- Messages between computers must stay compatible with older versions. The rules are in
  [DOC.md](DOC.md#compatibility-between-versions).
- A change to what users see belongs in the [README](README.md), and a new option also in
  [`config.toml`](config.toml). A change to how the parts work together, or to a reason given in
  [DOC.md](DOC.md), belongs there.

### Adding a backend

A new backend needs a module and a `Backend` variant in `input-capture` or `input-emulation`, and a
place in the order in which backends are tried. For Linux it also needs a feature in the `Cargo.toml`
of that crate and in the one at the root. The `build.rs` next to each of them turns the feature into a
`cfg` that is only set on systems where the backend can work. Finally, add its name to
`CaptureBackend` or `EmulationBackend` in `src/config.rs`, so that users can select it.
