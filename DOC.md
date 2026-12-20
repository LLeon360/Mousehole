# Architecture

This document is for people who change Mousehole. It explains what each part is for, how the parts
work together, and the reasons behind decisions that the code alone does not show. How to use
Mousehole is in the [README](README.md), and how to build and test it is in
[CONTRIBUTING.md](CONTRIBUTING.md).

Contents: [Overview](#overview) ·
[Crates](#crates) ·
[The daemon](#the-daemon) ·
[The input connection](#the-input-connection) ·
[Trust](#trust) ·
[The data connection](#the-data-connection) ·
[Finding and reaching other computers](#finding-and-reaching-other-computers) ·
[Compatibility between versions](#compatibility-between-versions) ·
[Platforms](#platforms)

## Overview

Mousehole shares one keyboard and mouse, the clipboard and files between computers on a local
network. When the pointer reaches the edge of the screen where another computer is placed, the
keyboard and mouse control that computer until the pointer comes back.

Every computer runs one daemon. The window and the command line are frontends: they send requests
to the daemon over a local socket and show what it reports. All computers run the same program, and
each of them can control the others.

```mermaid
flowchart LR
    subgraph A[Computer A]
        GUI[Window] <-->|local socket| DA[Daemon]
        CLI[Command line] <-->|local socket| DA
    end
    subgraph B[Computer B]
        DB[Daemon] <-->|local socket| GUIB[Window]
    end
    DA <-->|"input connection<br>UDP, DTLS"| DB
    DA <-->|"data connection<br>TCP, TLS"| DB
```

Two kinds of connection run between a pair of computers, both on the same port number (4242 unless
configured otherwise):

- The input connection carries keyboard and mouse events over UDP, encrypted with DTLS. A lost
  pointer movement is not worth repeating, because the next one follows within milliseconds. TCP
  would hold back all later events until the lost one had been sent again.
- The data connection carries the clipboard, files and a few settings over TCP, encrypted with TLS.
  Here nothing may be lost, and the contents do not fit into single datagrams.

Both connections identify a computer by the same certificate, so authorizing a computer once covers
both. See [Trust](#trust).

Some words have a fixed meaning in the code:

- A **client** is another computer as it is set up on this one: its address, the edge it is placed
  on, and whether it is turned on ("active"). A `ClientHandle` is its number in the daemon.
- A **peer** is the computer at the other end of a connection. It does not have to be a client: a
  computer that only controls this one needs no entry here, only authorization.
- **Capture** reads the local keyboard and mouse and keeps the local system from reacting to them.
  **Emulation** plays events from another computer into the local system.

## Crates

| Crate | Purpose |
| --- | --- |
| `input-event` | Keyboard and mouse events independent of the operating system, and the key codes of each system |
| `input-capture` | Capture, with one backend per operating system or Linux desktop protocol |
| `input-emulation` | Emulation, with one backend per operating system or Linux desktop protocol |
| `mousehole-proto` | The messages of the input connection |
| `mousehole-share` | The data connection: clipboard, files, shelf |
| `mousehole-ipc` | The local socket between daemon and frontends, and code that several frontends need: firewall commands and pairing codes |
| `mousehole-cli` | The `mousehole cli` commands |
| `mousehole-gtk` | The window, the tray icon on Linux and Windows, and the menu bar icon on macOS |
| `mousehole` (the root, `src/`) | The program itself: command line arguments, configuration, and the daemon that connects all of the above |

`input-event`, `input-capture` and `input-emulation` are shared with the
project that Mousehole is based on (see the README), and fixes made there are still merged.
Their paths and their structure therefore stay as they are. Renaming or splitting their files would
turn each later merge into a conflict.

`mousehole-cli` and `mousehole-gtk` depend on none of the other crates except `mousehole-ipc` and,
for the names of keys, `input-event`. All they can do with the daemon goes through the local socket,
so a feature that the daemon offers there is available to both.

## The daemon

### Processes

Starting `mousehole` without a subcommand opens the window and starts the daemon as a child process,
unless one is already running. Quitting the window stops only a daemon that it started itself. On
Linux the daemon can also run on its own, for example as the systemd user service in
[`service/mousehole.service`](service/mousehole.service). A build without the `gtk` feature has no
window, and `mousehole` runs the daemon directly.

If another program uses the port, the daemon still runs. No other computer can connect to this one
then, but the window can say so and let the user choose another port.

### One thread

The daemon runs on a single-threaded tokio runtime. `Service` (in `src/`) owns all parts and
waits for events from any of them in one loop: requests from frontends, capture, emulation, the data
connection, name resolution, discovery, and changes to the configuration file. Most state can
therefore be shared without locks.

The cost is that anything that blocks this thread also stops the pointer on the computer being
controlled. Work that can block, such as starting a program or asking the clipboard for a large
image, runs in `spawn_blocking` or on its own thread.

### The local socket

Frontends and the daemon exchange one JSON message per line: `FrontendRequest` to the daemon and
`FrontendEvent` back. The socket is a Unix socket that only its owner can open. tokio has no Unix
sockets on Windows, so Windows uses TCP on the loopback address, which every program on the computer
can reach.

- A web page can make a browser send an HTTP request to a loopback port. The daemon closes a
  connection whose first line is not a valid request, so that the body of such a request is never
  read as commands.
- Every event goes to every connected frontend. The answer to a request of the command line also
  reaches the window, so a frontend must be able to ignore events it did not ask for.
- A frontend that does not read its events for a second, for example because it was paused, is
  disconnected. Waiting for it would stop the whole daemon.
- A new frontend first receives the whole current state. The window needs no separate code to load
  its contents, and a window that is opened later shows the same as one that was open all the time.
- The command line exits as soon as its work is done. To be sure that the daemon has read the
  requests, it sends `Ping(n)` last and waits for `Pong(n)`. Closing the connection earlier could
  lose them.

### Configuration

The daemon reads `config.toml`, watches the file, and applies changes while it runs. Only the port,
the backends, the certificate path and `accept_files` are read once at startup. Changes made in a
frontend are written back to the file, which discards comments in it.

Losing this file would mean setting up and authorizing every computer again:

- The new contents are written to another file first, which then replaces `config.toml`. A crash or a
  full disk cannot leave half a file.
- Many editors save in the same way. The daemon therefore watches the folder and not the file, and
  the new contents count, not the kind of change that the system reports.
- If the file cannot be read, for example because of a typo, the settings already in use stay in use,
  and the window says what is wrong. Before the daemon overwrites such a file, it keeps a copy as
  `config.toml.invalid`. The window also says so if the file cannot be written.

### The guided tour

The window explains itself through a tour: a dimmed layer over the real window that outlines one
widget at a time and shows a card with text next to it. It exists because a new user could not tell
from the window alone whether the setup worked. The other computer could show a green icon, which
only meant that the data connection (clipboard, files) was up, while that computer still refused
input. The tour therefore points at the status line of each computer and says what each state means.

It starts by itself the first time the window is shown and can be replayed with "Take the tour" in the
main menu. The first run is remembered in the file `gtk-tour-seen` in the configuration directory,
next to `gtk-theme`; the daemon does not read either. The layer does not take mouse input, so the user
can press Pair while the tour points at it. A step that waits for something (the pairing dialog, the
confirmation, a computer that is Ready, the macOS permission) moves on when the window reports it, and
every step also has Next. Steps whose widget is not on screen are skipped.

The steps, when they apply and when they end are in `mousehole-gtk/src/tour.rs`, with tests. The
overlay and the card are in `mousehole-gtk/src/window/tour.rs`.

## The input connection

### Who connects to whom

The controlling computer connects and the controlled one listens. If two computers control each
other, there are two separate connections, one for each direction. `ClientConnections`
(`src/connect.rs`) holds the outgoing ones, and `PeerListener` (`src/listen.rs`) the incoming ones.

A connection is made when the pointer first crosses to a client, not when the client is turned on.
That first attempt only starts the connection. The pointer stays on this computer instead of waiting
at the edge for an answer that may never come, and can cross once the connection is there. All known
addresses of the client are tried at the same time, and the first that answers with an accepted
certificate is used, see [Which computer a client is](#which-computer-a-client-is).

Any device on the network can begin a handshake with the listener and not finish it. Handshakes
therefore run side by side, with a limit on their number and on the time for each.

`udp_listener` splits the datagrams of the one UDP port by sender. `webrtc_util` offers the same, but
its listener ends at the first error of the socket, and on Windows a reply to a computer that has
closed Mousehole is such an error. It also limits the handshake data accepted from one sender, because
the DTLS library stores it before it knows who sent it.

### From the edge to the other computer and back

```mermaid
sequenceDiagram
    participant A as A (has the keyboard and mouse)
    participant B as B (placed to the right of A)
    Note over A: The pointer reaches the right edge.<br>Capture starts.
    A->>B: Enter(left)
    Note over B: Stops its own capture and<br>watches its left edge.
    B->>A: Ack
    loop while B is being controlled
        A->>B: keyboard and mouse events
        Note over B: Emulates them.
    end
    Note over B: The pointer reaches the left edge.
    B->>A: Leave
    A->>B: key-up for every key still held, then Leave
    Note over A: Capture stops. The pointer is back.
```

1. The capture backend watches the edge of every active client. When the pointer hits one, it starts
   to swallow local input and reports `CaptureEvent::Begin`.
2. `Capture` (in `src/`) sends `Enter` with the edge that the pointer enters on. Until the other
   computer answers with `Ack`, it repeats `Enter` in place of each input event, because UDP may lose
   any of these messages.
3. `Emulation` (`src/emulation.rs`) on the other computer answers with `Ack` and plays the events
   that follow. It also stops its own capture, if that was running. Without this, two computers could
   each send their input to the other, and the events would go around in a circle.
4. The other computer now watches its edge towards the first one. This is a capture of the type
   `EnterOnly`, which never sends input anywhere. When the pointer reaches it, the computer sends
   `Leave` back.

So a computer needs a working capture backend even if it is only ever controlled. Without one, the
pointer can cross to it, but only the release shortcut brings it back.

The pointer can also go from one client directly to another one at a different edge. The first client
then gets the key-up events and `Leave` as in the last step above, while capture continues.

Only one client can be active at each edge, and turning on a second one turns off the first. A client
and an `EnterOnly` capture can still share an edge, which is why `InputCapture` keeps a list of
handles for each edge and sets up one barrier in the backend for all of them.

### How control always returns

While another computer is being controlled, the local system receives no input. If the events then
lead nowhere, the user cannot even reach the window to turn Mousehole off. Avoiding that state
matters more than any feature, so control returns in all of these cases:

- The user presses the release shortcut (`release_bind`, by default the left Ctrl, Shift, Super and
  Alt keys together). It is checked on the controlling computer before anything is sent, so it works
  whatever state the other computer or the network is in. `return_bind` can add an easier shortcut.
  On Windows the keyboard hook also checks the default four keys itself (`input-capture/src/emergency_chord.rs`),
  whatever `release_bind` says. The main loop reads the keys from a queue, so if it is stuck, only
  the hook can still end the capture.
- The other computer sends `Leave`.
- No `Ack` arrives within a second.
- The connection is lost. Each outgoing connection sends a `Ping` every half second and is closed
  after four in a row without an answer, so after about two seconds. The next input event then cannot
  be sent, which ends the capture.
- The other computer answers `Pong(false)`, which means that it cannot emulate input or is in game
  mode. macOS ignores emulated input without an error if the permission for it is missing, so the
  permission is checked again for every `Pong`.
- The user presses the shortcut of this computer, by default Ctrl+Alt and a number (see
  [Shortcuts](#shortcuts)).
- The client is turned off or removed, the user turns on game mode, or the capture backend fails.

After a failed attempt, the same client cannot be entered for one second. Otherwise a pointer that is
held against the edge would enter and leave hundreds of times a second. A client that is connected
and has reported that it cannot emulate input is not entered at all.

If control comes back for a reason the user did not cause, the frontends receive `ActiveDeviceLost`
with the reason and tell the user. Both computers also write to their log each time control ends,
with the name of the other computer and the reason.

### Held keys

When control returns while keys are held, the other computer must be told that they were released. It
would otherwise keep them pressed, because the actual key-up events go to the local system. The
release shortcut itself always leaves four modifier keys held.

Both sides take care of this, because each can fail alone:

- The controlling computer sends a key-up for every key it has sent as pressed, resets the modifiers
  and then sends `Leave`. All of these can be lost on the way.
- The controlled computer remembers the pressed keys and mouse buttons of each peer
  (`InputEmulation` in `input-emulation`). It releases them on `Leave`, when the connection is
  closed, and when nothing has arrived from the peer for four seconds.

A peer that went silent also loses the edge over which its pointer could return. The controlled
computer must therefore wait clearly longer than the controlling one, which would otherwise continue
to send input to a computer that its pointer cannot leave. If input does arrive from a peer that was
given up, for example because the controlled computer itself was suspended, the edge is set up again.

### Shortcuts

The user can move control to a computer with a key combination, such as Ctrl+Alt+2. A shortcut belongs
to one computer, wherever it is in the layout, or to an edge, for whichever computer is there. The
daemon decides what each one does (`src/service/shortcuts.rs`). The capture backends only recognize the
combinations that it gives them.

The shortcut for a computer is the same on all computers. Otherwise Ctrl+Alt+1 would mean this computer
on every one of them, and the user would have to think about whose keyboard they are using. The
shortcuts are exchanged like [pointer speeds](#pointer-speed), with `DataMsg::Shortcut`. All computers
start with number 1, so when two of them meet, the one that has had it for less time takes the next free
number. Shortcuts for edges and for game mode are not exchanged, because every computer has its own
layout.

A jump uses the capture at the edge where the client is:

- If nothing is captured, the backend starts to capture as if the pointer had crossed that edge, but
  leaves the pointer where it is. It comes back there. Nothing happens while a mouse button is held,
  because the program under the pointer would never see its release.
- If another client is controlled, the backend already captures. `InputCapture` then only passes the
  input to the other edge.
- A connection is only made when it is needed. If there is none yet, the jump waits for it for up to
  five seconds, and the input stays where it is until then.

The backends for Windows and macOS see the keyboard at all times. The ones for Linux only see it while
they capture, so `InputCapture` looks for shortcuts itself there, and a jump cannot start from a Linux
computer.

After a jump, Ctrl and Alt are usually still held. The local system saw them being pressed, so their
release has to reach it too, although the input is captured by then. The same is true for every other
key that was held. On Windows, the keyboard hook also has to remember the modifiers that were pressed
while it hid them from the system, or holding Ctrl and Alt while pressing 2 and then 1 would not work.

The right Alt key does not count as Alt on Windows and Linux. On many keyboards it is AltGr, which
Windows reports as Ctrl and Alt together, so typing `@` or `{` would move control to another computer.

Game mode removes the captures at the edges and all shortcuts except the one that ends it. It also
works in the other direction, because a pointer from another computer disturbs a game, and its user
could not leave over the edge any more. A computer in game mode sends `Leave` to whoever controls it,
answers `Enter` with `Leave`, and answers pings with `Pong(false)`, which keeps older versions out too.
`ProtoEvent::GameMode` only tells the other computer the reason, so that its window can name it.

A user who forgot that game mode is on sees a pointer that does not cross and shortcuts that do nothing.
The icon in the menu bar or next to the clock therefore shows a game controller the whole time. Its
tooltip names the shortcut that turns game mode off, and the menu of the icon can do it too.

## Trust

### Certificates and authorization

Each computer creates a self-signed certificate the first time it runs. The SHA-256 hash of the
certificate, called its fingerprint, is the identity of that computer. There is no certificate
authority. A connection is accepted only if the fingerprint of the other side is in
`authorized_fingerprints`.

Both sides check the other one, on both connections, so both computers have to authorize each other.
The controlled computer must know who is typing. The controlling one has to know its peer as well:
another machine may have taken the address, and the user would then type passwords into it.

### Which computer a client is

Being authorized is not enough if several computers are. After the router has given out new
addresses, one authorized computer can answer at an address that belonged to another, and the user
would type into the wrong one. A client that was added by pairing therefore has the `fingerprint` of
that computer in its configuration. Only a computer with this certificate receives input and files
that are meant for the client. If another computer answers, the user is told so
(`DeviceLostReason::DifferentComputer`).

This also happens when the computer itself got a new certificate, because it was reinstalled. The
client then has to be removed and paired again. Accepting the new certificate automatically would
make the check worthless.

A client that was added by hand has no fingerprint, because the user has only given its address. It
is whichever authorized computer answers there.

### What authorization allows

Authorization is all or nothing. An authorized computer can control the keyboard and mouse, replace
the clipboard, send files, add to the shelf, change which edge it is placed on, and lock the screen.
Finer permissions would protect little, since control over the keyboard and mouse already allows
everything the user can do.

Anyone who can read the private key can pretend to be this computer. `src/crypto.rs` restricts the
key file to the current user before it writes the key, and deletes the file if that fails.

### Withdrawing authorization

Removing a computer from the list also has to end the connections that exist, because they could
otherwise stay open for days:

- The data connection is closed at once.
- The controlled computer checks the list for every datagram it receives.
- The controlling computer checks it for every `Pong`, so within about half a second.

The fingerprint must be removed from the list before the connection is closed. A peer whose
connection closes connects again right away, and only the list keeps it out.

TLS session resumption is turned off in both directions for the same reason. A resumed session skips
the certificate check, so a computer whose authorization was withdrawn could come back with an old
session. The test `withdrawn_peer_cannot_reconnect` in `src/crypto.rs` covers this. Resumption would
only make new connections start slightly faster, which hardly matters for connections that stay open.

### Pairing codes

Comparing two fingerprints of 64 digits is tedious, so the window offers a 6-digit code that both
computers derive from the two certificates (`mousehole-ipc/src/sas.rs`). The user starts pairing on
one computer. It connects to the other one once, expecting to be refused, so that the other one
learns its certificate and can ask for the code. This authorizes nothing. If the other one does not
answer, the dialog with the code says so. Each computer authorizes the other only when the user
confirms the code on it.

The code protects against choosing the wrong computer, and against an impostor that has not prepared
for this. It does not protect against a determined attacker on the local network. There are only a
million codes and they depend on nothing but the certificates, so an attacker can generate
certificates until the codes match, which takes seconds. To prevent that, both computers would have
to commit to a random value before revealing it. Comparing the full fingerprints does not have this
weakness, and the window offers it in the same dialogs. Texts for users must not promise more than
this.

On the computer that is asked, the user picks the code out of three, or says that none matches.
People tend to confirm a plain "Do the codes match?" without comparing.

## The data connection

`mousehole-share` handles everything on this connection. `ShareManager` is its interface to the
daemon. The methods pass commands to a task, and results come back as `ShareEvent`s.

### Keeping the connection

Unlike the input connection, the data connection is kept open to every active client, so that a
copied text arrives without delay. All addresses of the client are tried, also those at which it
does not take input at the moment, so that the connection comes back after the client has moved.
Either computer may connect, and one connection serves both directions. If both connect at the same
time, they have to agree on which of the two connections to keep, or each might close the one that
the other kept. Both keep the one started by the computer with the smaller fingerprint.

Failed attempts are repeated with increasing pauses of up to 30 seconds. The pauses also grow after
attempts that seemed to succeed but on which nothing was received. In TLS 1.3, the handshake looks
complete to a computer before the other side has refused its certificate, so a refusal first looks
like a connection that closes immediately.

A computer that loses power or network does not close its connections. Each side therefore sends a
`Ping` every 700 ms and gives up after six seconds of silence.

Clipboard and control messages wait in a different queue than file contents, and the writer takes
them first, so a copied text does not have to wait for a large file. Both queues are limited. A full
file queue pauses reading the file, which keeps a slow peer from filling the memory. A clipboard
message for a full queue is dropped, because the event loop must not wait.

### Clipboard

The daemon looks at the clipboard every 700 ms instead of waiting for a notification. If an
application offers text and an image for one copy, as spreadsheets do, the text is sent.

A clipboard received from a peer looks like a local change at the next check and would be sent back.
`ClipboardSync` remembers hashes of what was last sent or received and skips content it knows.

Automatic synchronization also sends copied passwords to every connected computer. Users who do not
want that can set `clipboard_auto_sync = false` and send the clipboard with
`mousehole cli sync-clipboard`. The setting only affects sending. Changes made in the meantime are
recorded but not sent, so that turning it on again does not reveal them.

### Files

Files sent together form a batch: an offer with names and sizes, the contents in pieces of 64 KiB,
and at the end a SHA-256 hash of each file. The receiver writes to files ending in `.part` and gives
them their final names only after every size and hash is right. A file with its final name is always
complete.

Names from a peer are not trusted. The receiver removes directories from them, so that a file cannot
be written outside the download folder. It also limits the size and number of files in a batch and
the number of batches per peer, so that transfers that never end cannot fill the disk.

Each batch is written by its own task. The connection stays responsive while the disk is busy, and
several batches can arrive at the same time.

With `accept_files = "prompt"`, the files are received and checked first, and keep their temporary
names until the user accepts them. They are deleted if the user declines, does not answer within two
minutes, or the sender disconnects. The sender does not have to wait for the answer this way.

The paths of received files are put on the clipboard, so they can be pasted in a file manager. This
replaces what was on the clipboard before.

Files for one client go only to the connected computer that the client stands for, see [Which
computer a client is](#which-computer-a-client-is). If it is not connected, sending fails. It must
never fall back to sending to everyone, since the user chose who may see the file. Folders are
skipped.

### Shelf

The shelf is a short list of texts and images that the user adds with a button or
`mousehole cli shelf push`. New entries go to every connected computer. Unlike a clipboard history,
it contains only what the user put there, so it does not collect passwords. Entry numbers, pins and
removals are separate on each computer.

### Positions

If A has B on its right, B must have A on its left, or the pointer comes back in the wrong place.

The two computers agree through `DataMsg::PositionClaim`. Each
client stores `pos_changed_at`, the time the user last chose its position. A claim is sent when the
user moves a computer and whenever two computers connect. The receiver keeps the newer choice,
answers with its own if that is newer, and leaves it alone if another computer already uses the
edge. Equal times, which happen for settings from before the field existed, are decided in favour of
the computer with the smaller certificate fingerprint on both sides. The clocks of the two computers
are compared, so a clock that is off by minutes can make an older choice win. The older
`ReciprocalPosition` is still sent and understood for builds without claims. A computer that does not
have the other as a client ignores its claims, so the layout is only synchronized when both list each
other.

### Pointer speed

The same movement of the mouse can move the pointer much further on one computer than on another,
because their screens have different sizes and resolutions. Each computer therefore has one pointer
speed in percent, 100 by default, and every other computer keeps the same number for it. Movement
from A to B is multiplied by the speed of B and divided by the speed of A. The way back then undoes
the way there, and with three computers it is enough to set one number for each, not one for each
pair.

`Capture` multiplies, right before sending. The receiver only plays what it gets, so this also works
with a receiver from before pointer speeds. It sends whole numbers, because a Mac with an older
version drops the fraction of every movement, and keeps the remainder for the next movement
(`src/motion_scale.rs`).

The speeds are exchanged with `DataMsg::PointerSpeed`. As with positions, each one is stored with the
time the user chose it, and the newer choice wins. When two computers connect, both send their own
speed and the one they know for the other. A computer whose speed was changed passes it on to its
other peers, so that all of them agree. Only the computer that a speed belongs to does this, and only
if the change is newer than what it had, which is why a change cannot go around in a circle. At equal
times, the computer that the speed belongs to is right.

### Suggested pointer speed

After crossing to another computer, the same hand movement should move the pointer about as far on
its screen as before. The window offers a pointer speed for the other computer that is meant to
achieve this. It is an estimate, so it is never applied without the user asking for it.

Computers measure movement in different units, Windows in physical pixels and macOS in points. Each
computer sends `DataMsg::PointerScale` with the number of its units in a metre of its main screen,
when it connects and when that changes. The suggestion is the speed at which the distance is the
same on both screens (`src/service/pointer_suggestion.rs`). Sizes that cannot be true, which
projectors, televisions and virtual machines often report, count as unknown, and then there is no
suggestion. Linux reports no size, because Wayland does not tell it to programs and X11 often invents
one.

There is one speed for each computer, and the way back uses the inverse factor. This only fits if a
computer that is told to move the pointer by some distance moves it by exactly that. macOS does,
because Mousehole sets the position itself. Windows multiplies emulated movement by the mouse speed
from its settings, so `input-emulation/src/mouse_speed.rs` divides by the same factor before. The
speed at which other computers move the pointer of a Windows computer therefore does not depend on
the mouse settings there.

With mouse acceleration ("Enhance pointer precision"), Windows has no fixed factor. The movement is
then passed on unchanged, and the suggestion only takes the screens into account, so the user has to
adjust the speed by hand. Mousehole does not measure how far the pointer really goes. The result would
be different each time, and using it would change the speed of the pointer while it is moving.

Suggestions are rounded, so the suggestion for the way back would often be slightly off the speed that
the other computer has. A speed that is already close enough is therefore suggested unchanged.
Otherwise, two users who each accept what their window offers could change the speeds without an end.

### Locking

"Lock all computers" asks every connected computer to lock its screen and then locks this one. The
message has no contents, and each computer runs a fixed command for its system (`src/lock.rs`). A
peer can therefore lock the screen but cannot choose what is run.

## Finding and reaching other computers

### Discovery

`src/discovery.rs` announces the computer on the local network with mDNS and collects the
announcements of others, which the window lists under "Nearby computers". An announcement contains a
name, a fingerprint and a port. Anyone on the network can announce any name, so it only saves
typing, and the user still has to authorize the computer. Mousehole also works on networks that block
mDNS. Clients are then added by hostname or address.

On some networks, announcements arrive but questions do not. Others would then forget a computer two
minutes after it started, because nobody confirms that its address is still valid. Every computer
therefore repeats its announcement before that. The name of the service contains the fingerprint, so
that two computers with the same hostname do not replace each other.

Hostnames are resolved by the operating system instead of a DNS library, because only the system
knows names ending in `.local` and entries in the hosts file. Windows sometimes fails to resolve
`.local` names for a while, or only finds an IPv6 address, which connections do not use. Mousehole
then uses the addresses that an authorized computer of that name announces, and otherwise the last
known ones. An announcement can be forged, but the certificate is checked before any input is sent.

The input connection uses IPv4 only, and both listeners are bound to IPv4 addresses.

### Firewall

The firewall is the most common reason why two computers do not connect. Windows blocks incoming
connections by default. If the user dismisses the question that Windows asks about a new program,
Windows also creates a rule that blocks the program, and that rule wins over every rule that allows
it. The setup therefore deletes the existing rules before it adds new ones.

`mousehole_ipc::firewall` contains the commands for each system. The window and
`mousehole cli doctor` both use it, so that they never give different advice. The commands for all
systems are built and tested on every system, so the Windows commands can be changed and tested on
Linux. Mousehole can detect only on Windows whether the firewall lets other computers in.

## Compatibility between versions

The computers on a network are rarely updated at the same moment, so different versions must be able
to talk to each other. They exchange the commit they were built from, and the window shows when it
differs.

| Format | Used between | Rules |
| --- | --- | --- |
| `ProtoEvent` in `mousehole-proto` | computers | Each message starts with the number of its type. Add types at the end. Never change existing numbers or layouts. Receivers ignore types they do not know. |
| `DataMsg` in `mousehole-share/src/protocol.rs` | computers | `bincode` encodes a variant as its position in the enum. Add variants at the end. Never reorder or remove variants, and never change the fields of an existing one. Receivers skip messages they cannot decode. |
| Pairing code in `mousehole-ipc/src/sas.rs` | computers | Both must calculate the same code. Never change the calculation. |
| `FrontendRequest` and `FrontendEvent` in `mousehole-ipc` | daemon and frontends on one computer | Both come from the same build, so these can change. After an update, a daemon that is still running has to be restarted. |
| `config.toml` | Mousehole and the user | Existing files must keep working after an update. |

Tests check the numbers, the layouts and the pairing code. If one of them fails after a change, the
change breaks connections to computers with another version. Change the code then, not the test.

Older versions ignore a new message, so a feature must not rely on an answer to it. If the sender
has to know whether the other side understands a message, the two sides can negotiate that when they
connect. `DATA_PLANE_ALPN` does this for `Ping` and `Pong` on the data connection.

## Platforms

### Choosing a backend

Cargo features and the target system decide which backends are built. At startup the first one that
works is used, unless the configuration names one. The order is in `InputCapture` and
`InputEmulation`.

- X11 has no working capture backend, so a computer running X11 can be controlled but cannot control
  others. The backend exists in name and reports that it is not implemented.
- If no backend works, capture or emulation is turned off, and the window says so. The `dummy`
  backends are for tests and are only used when they are selected.
- Some Linux desktops ask the user for permission, and the user can refuse. Capture or emulation then
  stays off until it is turned on in the window or with `mousehole cli enable-capture` and
  `mousehole cli enable-emulation`. The remaining backends are not tried, because the user has just
  said no.

### macOS

- Capture and emulation need the Accessibility permission. The daemon can only use it if it had the
  permission when it started, so the window offers to relaunch Mousehole after the user grants it.
- If the permission is withdrawn while Mousehole runs, its event tap can swallow every click and key
  until the process ends. The window checks the permission every second and quits when it is gone.
- A relaunch waits until the old process has ended. The new one would otherwise connect to the old
  daemon, which is about to stop.
- Closing the window does not quit Mousehole, which keeps running behind its menu bar icon.

The reasons for the individual system calls are in `mousehole-gtk/src/macos_privacy.rs`.

### Linux

The tray icon is a StatusNotifierItem. Some desktops, such as GNOME without an extension, do not show
those, so no function may be reachable only through the tray icon.

### Windows

Mousehole does not use desktop notifications on Windows. GIO, which it would use for them, shows none
before GLib 2.88. Since then it cannot withdraw them, and it adds a second Mousehole icon to the
taskbar that does nothing. Whatever the user has to know is shown inside the window, and next to the
tray icon if it matters while the window is hidden: while this keyboard and mouse control another
computer, a note there says how to return. If the connection is lost, another note says that.

That note, and the place to drop files next to the icon, are one small window in
`mousehole-gtk/src/tray/windows/card.rs`. It is a plain Win32 window because GTK activates every
window it shows, cannot position one, and does not know the scale of each screen. The note must never
take the focus: the keys the user types belong to another program.

Windows does not let an icon take dropped files, and does not say that something is dragged over it.
The window therefore looks at the mouse button ten times a second and, while it is pressed, at the
position of the pointer. If a drag stays on the icon, the place to drop files opens.

- Whether the drag contains files is only known once it reaches that place. Holding anything else over
  the icon opens it too, which does nothing, and it closes by itself.
- For an icon behind the arrow (^), Windows returns the position of the arrow, so a drag to the arrow
  works as well. This is how Windows 11 behaves and is not documented. "Send files…" in the menu of the
  icon does not depend on it.
- Windows reports no mouse buttons while a program that runs as administrator has the focus. A drag to
  the icon then opens nothing.

Closing the window leaves Mousehole running behind its tray icon. If Windows does not show the icon at
that moment, for example because the Explorer is not running, closing the window quits instead.
Mousehole would otherwise keep running with no way to open or quit it.
