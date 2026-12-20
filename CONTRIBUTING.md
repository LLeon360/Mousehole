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

Capture, emulation, the clipboard and permissions behave differently on every operating system, and
automated tests cannot cover them. Changes to this code have to be tried on real computers. Run the
steps that your change can affect, on each operating system that it affects. Before a release, run all
of them with every pair of operating systems.

Both computers need the same build and must be on the same network. Computer A is the one whose
keyboard and mouse you use. B is the other one. Where a step does not say which of them is which, do
it once in each direction.

To get a detailed log, set `MOUSEHOLE_LOG_LEVEL=debug` and start Mousehole from a terminal. At this
level the log contains every key you press while controlling another computer. Do not type passwords
meanwhile, and look through a log before you post it.

### Setup

| Step | Expected result |
| --- | --- |
| **Windows firewall.** Start Mousehole on a Windows computer that has no firewall rule for it. | The Connections page says that the firewall does not allow Mousehole yet, or that it is blocking it. |
| Choose "Allow Mousehole through the firewall" and refuse the administrator prompt. | A message says that the setup was cancelled or failed. The warning stays. |
| Choose it again and accept the prompt. | The warning disappears. `mousehole cli doctor` says that the firewall has a rule that allows Mousehole. |
| **Windows tray icon.** Close the window on a Windows computer. | The icon next to the clock stays, possibly behind the arrow (^). A click on it opens the window again. |
| Close the window and start Mousehole again. | The same window opens. There is still one icon, also after crossing to another computer and back. |
| Restart the Explorer in the Task Manager. | The icon comes back. |
| Right-click the icon and choose "Quit Mousehole". | The icon disappears, and no `mousehole.exe` is left in the Task Manager. |
| **macOS permission.** Build the app bundle and open it from the Finder on a Mac where Mousehole has no Accessibility permission. Started from a terminal, it would use the permission of the terminal. | macOS asks for the permission. The Connections page says that input capture is off. |
| Grant the permission in the system settings. | The page offers to relaunch Mousehole. After the relaunch, the warning is gone. |
| Take the permission away again while Mousehole runs. | Mousehole quits within a few seconds. The mouse and keyboard of the Mac work normally. |
| **Linux permission.** On a desktop that asks for permission to capture or control input, refuse it. | The Connections page says that capture or emulation is off. "Turn on" asks again. |
| **Port in use.** Start Mousehole while another program uses the same port. | The window opens. The Connections page says that other computers can't connect. |
| Quit that program and choose "Try again". | The warning disappears. |
| While the window is open, end the `mousehole` process that has `daemon` in its command line. | A message says that Mousehole has stopped. "Quit" closes the window. |

### Pairing and authorization

| Step | Expected result |
| --- | --- |
| Open Mousehole on both computers, which have not authorized each other. | Each lists the other one under "Nearby computers". |
| Choose "Pair" on A. On B, select a code that A does not show. | B says that the codes did not match. A is not under "Authorized computers" on B. |
| Let the firewall of B block Mousehole, and choose "Pair" on A. Allow it again afterwards. | After about five seconds, the dialog says that B does not answer. |
| Choose "Pair" on A again, select the right code on B, then confirm on A. | Each lists the other one under "Authorized computers". B is a client on A and is turned off. |
| Turn on the client on A. Remove A from the authorized computers on B, then move the pointer on A against the edge towards B. | The pointer stays on A. Nothing moves or is typed on B. B says that A wants to connect. |
| Authorize A on B again. Remove B from the authorized computers on A, and move the pointer against the edge again. | The pointer stays on A. A says that it is not connected because B is not authorized, and offers to pair. |

### Keyboard and mouse

Authorize both computers again for these steps, and open a text editor on B.

| Step | Expected result |
| --- | --- |
| Move the pointer on A against the edge towards B. If nothing happens, wait a second and do it again: the first attempt only connects. | The pointer appears at the opposite edge of B. A shows that it is controlling B and which keys bring control back. |
| Click, drag, scroll and type on B, with capital letters and shortcuts such as copy and paste. | Everything happens on B and nothing on A. The Windows or Super key acts as Command on a Mac. |
| Move the pointer back over the edge it came from. | It returns to A. The keyboard types on A again. |
| Cross to B again and press the release shortcut (by default the left Ctrl, Shift, Super and Alt keys). | Control returns to A at once. Typing on the keyboard of B produces normal letters, so no modifier key is stuck there. |
| Hold a letter key while controlling B, and press the release shortcut without letting go of it. | B does not go on typing the letter. |
| Move B to another edge under "Arrangement" on A. B must have A as a client for this; add it with "Add". | The pointer crosses at the new edge. On B, A has moved to the opposite edge. |
| Move B to another edge on A while B is closed, then open B. | Once they are connected, B shows A at the opposite edge, without anything being done on B. |
| On A, set the pointer speed of B to 200, and cross to B. Set it to 50 and move the mouse very slowly. | The pointer on B is twice as fast, then half as fast, and also follows slow movement. "Pointer speed of this computer" in the settings of B shows the same number. |
| Leave the speed of B at 50 and cross from B to A with the mouse of B. | The pointer on A is twice as fast as it is with a speed of 100. |
| Choose "Game mode" in the menu of A and move the pointer against the edge. Turn it off again. | The pointer stays on A while game mode is on, and crosses afterwards. |
| While B controls A, turn on game mode on A with the keyboard of A. | The pointer of B is back on B at once, and B says that A is in game mode. No key stays pressed on A. |
| Try to cross from B to A, with the pointer and with the shortcut. Turn game mode off on A, and try again. | Both are refused, and the entry of A in the window of B says "In game mode". Afterwards both work. |
| **Game mode at the icon.** Turn game mode on with its shortcut, with the menu of the window, and with the menu of the icon (right click). | Each time, the icon shows a game controller, its tooltip says how to turn game mode off, and "Game mode" is checked in both menus. All of it goes back when game mode is off. |
| **Note at the icon.** With A running macOS or Windows, type in an editor on A, close the Mousehole window, and cross to B. | A note opens next to the icon of A with the name of B and the shortcut. It closes when control returns. The editor on A still has the focus. |
| Turn off "Show how to return" in the settings of A, and cross to B. | No note opens. |
| On Windows, repeat the first step with the icon behind the arrow (^), with the taskbar on another side if Windows allows it, and with a second screen that has a different scale. | The note is completely visible next to the icon or the arrow, and its text has the size of other texts. It is not in the taskbar or in Alt+Tab. |

### Shortcuts

A has to run macOS or Windows for the first steps. The numbers are shown under "Arrangement", and are
the same on A and B.

| Step | Expected result |
| --- | --- |
| With the pointer in the middle of the screen of A, press Ctrl+Alt and the number of B. Type in the editor on B. | Control moves to B at once. The letters are typed normally, so neither Ctrl nor Alt is stuck. |
| Press Ctrl+Alt and the number of A. Type on A, and click something. | The pointer is back where it was. Neither Ctrl nor Alt is stuck on A or on B. |
| Hold Ctrl and Alt, and press the numbers of B, A and B one after the other without letting go. | Control follows each number. |
| Quit and open Mousehole on B, and press the number of B on A once. | Control moves to B as soon as the connection is there. |
| With a third computer C, press the number of C while controlling B. | Control goes from B to C. The keys pressed then arrive only on C. |
| Press Ctrl+Alt and the number of B while dragging a window on A. | Nothing happens, and the window can be dropped. |
| On Windows with a keyboard that has AltGr, type `@` and `{` with it. | The characters are typed, and control does not move. |
| In the settings of A, give B another number. | B shows it too, and it works on both. |
| In the settings of A, open "Screen edges" and choose a shortcut for the edge of B. Move B to another edge and press it. | It goes to B, and after the move to nobody. |
| Press Ctrl+Alt+0 while another program is in front, then the number of B. Press Ctrl+Alt+0 again. | A message says that game mode is on and how to end it. The number of B reaches the program, and the pointer does not cross. Both work again afterwards. |
| On Linux, cross to B with the pointer and press the number of this computer. | Control returns. |

### When something goes wrong

Control must always come back to A, without anyone touching B.

| Step | Expected result |
| --- | --- |
| While controlling B, disconnect B from the network and keep moving the mouse. | After about two seconds, the pointer is back on A, and A says that it lost the connection. |
| Do the same on a Mac or Windows computer A while its Mousehole window is closed. | The note next to the icon closes when the pointer is back. On Windows, another one says for a few seconds that the connection was lost. |
| Do the same while holding the Shift key on A. | Ten seconds later, the keyboard of B types small letters, so Shift is not stuck there. |
| Connect B to the network again. Move the pointer against the edge, and again after a second. | It crosses to B. |
| While controlling B, quit Mousehole on B with its own mouse, and keep moving the mouse of A. | The pointer is back on A within a few seconds. |
| While controlling B, remove A from the authorized computers on B, using the mouse of B. | Input from A stops on B at once. The pointer is back on A within a few seconds and cannot cross again. Text copied on A does not arrive on B. |
| Pair A with B and with a third computer, then stop Mousehole on B and give its IP address to the third one. Move the pointer on A against the edge towards B. | Nothing moves or is typed on the third computer. A says that a different computer answered. |
| Authorize A again. On A, run `sleep 15; mousehole cli remove-authorized-key <fingerprint of B>`, then cross to B and keep moving the mouse. | When the command runs, the pointer is back on A within about a second. |

### Clipboard and files

Turn the client on for these steps. The pointer does not have to cross.

| Step | Expected result |
| --- | --- |
| Copy text on one computer and paste it on the other. Include letters such as ü or 日. | The same text arrives within about a second. |
| Copy an image, for example a screenshot, and paste it on the other computer. | The same image arrives. |
| Copy cells in a spreadsheet, which offers both text and an image. | The text arrives. |
| Run `mousehole cli clipboard-sync manual`, copy text, and then run `mousehole cli sync-clipboard`. Set the mode back to `auto` afterwards. | The text arrives only after the last command. |
| Send two files with the buttons of the client in the window, and one with `mousehole cli send-files`. | The other computer lists them under "Received files". They are in a new folder in `Mousehole` in the download folder and are identical to the originals. |
| **Drag to the icon.** On macOS or Windows, drag two files to the Mousehole icon and, on Windows, hold them there for a moment. Drop them in the place that opens. | All connected computers receive them. On Windows, the place says that it sends two files and closes after a few seconds. The originals are still there. |
| Do it again, but move the files away without dropping them, and then release them somewhere else. | The place closes after about a second. Nothing is sent. |
| On Windows, do it with the icon behind the arrow (^), and hold the files over the arrow. | The place to drop them opens above the arrow. |
| On Windows, hold a selected piece of text over the icon, then drop it in the place that opens. | The pointer shows that it cannot be dropped. Nothing is sent. |
| On Windows, right-click the icon and choose "Send files…". Click the place that opens. Choose it again and drop a file there. | It closes at the click. The file is sent the second time. |
| Quit Mousehole on the other computers, and drag a file to the icon. | It says that no computer is connected. |
| Copy two files in the file manager, delete one of them, and run `mousehole cli send-clipboard-files`. | The other one arrives. The message names the deleted file. |
| Paste in the file manager right after files have arrived. | The received files are pasted. |
| Copy files in the file manager and run `mousehole cli send-clipboard-files`. | The files arrive. |
| Send a file of several hundred MB, and copy text while it is being sent. | The text arrives before the file is complete. |
| Set `accept_files = "prompt"` on the receiving computer and restart Mousehole there. Send a file and accept it, then send another and dismiss the question. | The first file appears only after it is accepted. Nothing is left of the second one. |
| Choose "Lock all computers" in the menu. | Both screens are locked and need the password. |

### Reporting a problem

Please include the operating system and version of both computers, the desktop on Linux, the commit
(`mousehole --version`), the step, what happened instead of the expected result, and the log of both
computers.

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
