<p align="center">
  <img src="assets/mousehole-banner.png" alt="Mousehole" width="100%">
</p>

# Mousehole

Mousehole lets you use one keyboard and mouse for several computers on your desk. Move the pointer
past the edge of the screen, and you control the computer next to it. The clipboard goes with you,
and you can send files from one computer to another.

It runs on Linux, Windows and macOS, in any combination. Everything stays on your local network and
is encrypted. There is no account and no server.

<p align="center">
  <img src="screenshots/connections.png" alt="The Mousehole window, with a second computer placed to the right of this one" width="720">
</p>

- **Keyboard and Mouse Sharing:** cross to another computer at any edge of the screen, and from there
  on to the next one, so that the computers on your desk work like one large arrangement of screens.
- **Native Hotkey Translation:** use your PC hotkeys on a Mac, and your Mac hotkeys on a PC. Ctrl+C on
  a PC keyboard copies on the Mac, and with system shortcuts turned on under **Keyboard**, Alt+Tab
  switches apps there too.
- **Computer Switching Hotkeys:** move control without moving the mouse there. Under **Keyboard** you
  choose what they are bound to:
  - a computer (the default): every computer has a number, and Ctrl+Alt and the number goes to it,
    wherever it is in the arrangement;
  - a position: Ctrl+Alt and an arrow goes to whichever computer is on that side of the middle, and
    Ctrl+Alt+1 to the middle. All computers then share one map of the desk, unless you turn that off.

  **Game mode** (Ctrl+Alt+0) keeps your mouse on this computer, keeps other computers from
  controlling it, and leaves the other shortcuts to the game. You can change all shortcuts or turn
  them off. A shortcut that Mousehole uses does not reach other programs, so change it if you need
  the keys for something else.
- **Shared Clipboard and History:** what you copy on one computer is shared with the others
  automatically. Save items to the shelf to keep a history that all your computers can use.
- **Drag & Drop File Sharing:** drop files on a computer under **Connections**, and paste them in the
  file manager of that computer. They are also saved in `Mousehole` in its download folder. On macOS
  and Windows, you can also drag files to the Mousehole icon in the menu bar or next to the clock,
  which sends them to all connected computers.
- **Easy Pairing:** computers find each other on the network and are paired with a 6-digit code.

> [!NOTE]
> This is the first release of Mousehole. It is mainly tested on Windows and macOS, and much less on
> Linux. If something does not work for you, please open an issue.

## Install

There are no ready-made packages yet, so you have to build Mousehole yourself, on each of your
computers. [Building from source](#building-from-source) has the steps for each system.

If you use a coding agent such as Claude Code, you can let it do this. Start it on each computer and
give it this:

```text
Clone https://github.com/LLeon360/Mousehole and install it on this computer. Follow "Building from
source" in README.md. Ask me before you install packages or change firewall or privacy settings.
Then tell me how to connect it to my other computer.
```

On Windows, run the agent in Windows itself and not in WSL. A program built in WSL is a Linux program
and cannot use the keyboard and mouse of Windows.

Install the same version on all your computers.

Closing the window also stops Mousehole on Linux. On macOS it keeps running behind its icon in the menu
bar, and on Windows behind its icon next to the clock. Windows may hide the icon behind the arrow (^)
there. Drag it from there to the taskbar to keep it visible. Right-click it to quit.

To share without a window, start `mousehole daemon` instead, or on Linux the
[service](#start-with-the-desktop-on-linux). The window then connects to the one that is running.

## Connect two computers

1. Start Mousehole on both computers. Each should list the other under **Nearby computers**. If not,
   see [Firewall](#firewall).
2. On one computer, choose **Pair** next to the other one. It shows a 6-digit code.
3. On the other computer, select the same code. Then choose **Confirm** on the first one. Now each
   computer has authorized the other.
4. Under **Arrangement**, drag the other computer to where it sits. Once a place is filled, more places
   appear next to it for further computers.
5. Under **Connections**, turn on its switch, and move the pointer past that edge. The first time, the
   pointer stays, because Mousehole only connects then. Move it against the edge again to cross.

To control the first computer from the second one as well, choose **Add** on the second one and enter
the hostname of the first.

With three or more computers, set them all up on the one whose keyboard and mouse you use. To reach
the third one in a row, move on past the far edge of the second.

Move the pointer back over the same edge to return. If that does not work, press the left Ctrl,
Shift, Super (Windows or Command) and Alt keys together. This brings control back even if the other
computer has crashed.

If the pointer is faster or slower on the other computer, open its entry under **Connections** and
change **Pointer speed**. If Mousehole can estimate a good value, it offers it there and at the top of
the window. Both computers then use the new value, and it applies in both directions.

If a computer is not listed as nearby, choose **Add** and enter its hostname or IP address. If its name
is not found, add `.local` to it, which Macs usually need. Then choose **Authorize** on both computers,
each time with the fingerprint from the Settings page of the other one.

On macOS, Mousehole needs the Accessibility permission to read and control the keyboard and mouse. It
asks for it when it starts. Newer versions of macOS also ask whether Mousehole may find devices on the
local network. Without that, it cannot connect.

## Security

A computer that you authorize can do everything that you can do at your own keyboard. Only authorize
computers that you trust as much as the one in front of you. You can withdraw the authorization at
any time under **Authorized computers**, which also ends open connections.

Every computer has its own certificate, and all connections are encrypted (DTLS and TLS). A connection
is only made if both computers have authorized the certificate of the other one.

The 6-digit code makes sure that you pair with the right computer. On a network you do not trust, such
as public Wi-Fi, choose **Compare fingerprints** instead, which is the stricter check.

With automatic clipboard synchronization, everything you copy is sent to the connected computers,
passwords included. To turn it off, run `mousehole cli clipboard-sync manual`.

## Firewall

Both computers must accept connections on port 4242, over UDP for the keyboard and mouse and over TCP
for the clipboard and files. A firewall that blocks them is the most common reason why two computers
do not connect.

- **Windows** blocks them at first. The window then shows a message with a button that adds the rules
  for you and asks for administrator rights. The rules only apply to networks that are marked as
  private. If the settings of Windows call your home network public, change that first.
- **macOS** asks whether Mousehole may accept connections, if the firewall is turned on.
- **Linux** depends on the distribution. The **Set up…** button on the Settings page knows firewalld
  and ufw.

`mousehole cli doctor` prints the commands for your system, so that you can run them yourself.

## Command line

Most things can also be done with `mousehole cli`. Pairing with a code needs the window, so here each
computer authorizes the fingerprint of the other one:

```sh
mousehole daemon                                 # run Mousehole without a window

# on both computers
mousehole cli fingerprint                        # prints what the other computer has to authorize
mousehole cli authorize-key laptop <fingerprint of the other computer>

# on the computer whose keyboard and mouse you use
mousehole cli add-client --hostname laptop       # prints an id, such as 0
mousehole cli set-position 0 right             # or a column and row, such as 2,0
mousehole cli activate 0
mousehole cli set-pointer-speed 150 --id 0       # if the pointer is too slow there

mousehole cli send-files photo.jpg notes.txt     # to all connected computers
mousehole cli lock-all                           # lock this screen and theirs
```

If `mousehole` is not found, give the path of the program. This is `bin\mousehole.exe` in the
folder of Mousehole on Windows, and `~/Applications/Mousehole.app/Contents/MacOS/mousehole` on macOS.

`mousehole cli help` lists all commands, and `mousehole cli help <command>` explains one of them.

## Configuration

Mousehole saves its settings in `config.toml`:

- Linux and macOS: `~/.config/mousehole/`
- Windows: `%LOCALAPPDATA%\mousehole\`

The window changes the port, the pointer speeds, the shortcuts, the computers and the
authorizations. The other options are set in the file, for example other keys for returning control
(`release_bind`, `return_bind`), a confirmation before files are accepted (`accept_files`), and
commands that run when the pointer enters or leaves a computer. The example
[`config.toml`](config.toml) explains every option.

## Supported systems

| System | Control other computers | Be controlled |
| --- | --- | --- |
| Windows | yes | yes |
| macOS | yes | yes |
| GNOME 45 or newer (Wayland) | yes | yes |
| KDE Plasma 6.1 or newer (Wayland) | yes | yes |
| Sway, Hyprland, Wayfire and other wlroots desktops | yes | yes |
| X11 | no | yes, but the pointer only returns with the keyboard shortcut |

Known problems:

- **Linux:** shortcuts only work while another computer is being controlled. They can return from it
  or go on to a third one, but not start from this computer.
- **macOS:** shortcuts do not work while a password field is selected, because macOS hides the keyboard
  from other programs then.
- **Windows:** the pointer is invisible while the computer is being controlled if no mouse is
  connected to it.
- **macOS:** locking all computers may only turn off the display of a Mac. It is locked if the system
  settings require the password immediately after that.
- **wlroots desktops:** Ctrl, Shift, Alt and Super do not work if the computer that controls them uses
  another way to read its keyboard than the `layer-shell` backend.
- **Wayfire:** add `shortcuts-inhibit` to the list of plugins in its configuration.

Mousehole chooses suitable backends for the desktop on its own. To select others, see
`capture_backend` and `emulation_backend` in [`config.toml`](config.toml).

## Building from source

```sh
git clone https://github.com/LLeon360/Mousehole
cd Mousehole
```

On Linux and macOS, you need [Rust](https://www.rust-lang.org/tools/install) 1.88 or newer, which is
newer than the one in most Linux distributions. On Windows, the steps below install it.

On Linux, install the libraries for your distribution and then run `cargo build --release`. The program
is `target/release/mousehole`. Received files can only be pasted if `wl-copy` (Wayland) or `xclip`
(X11) is installed, so the commands install both.

<details>
<summary>Ubuntu 24.04, Debian 13, or newer</summary>

```sh
sudo apt install build-essential pkg-config libadwaita-1-dev libgtk-4-dev libx11-dev libxtst-dev wl-clipboard xclip
```

</details>

<details>
<summary>Fedora</summary>

```sh
sudo dnf install gcc pkgconf libadwaita-devel gtk4-devel libX11-devel libXtst-devel wl-clipboard xclip
```

</details>

<details>
<summary>Arch Linux</summary>

```sh
sudo pacman -S base-devel libadwaita gtk4 libx11 libxtst wl-clipboard xclip
```

</details>

<details>
<summary>Nix</summary>

`nix develop` opens a shell with everything in it, and `nix-build` builds the package. There is also a
Home Manager module, see [nix/README.md](nix/README.md).

</details>

<details>
<summary>macOS</summary>

```sh
brew install libadwaita adwaita-icon-theme pkg-config imagemagick librsvg
cargo install cargo-bundle
scripts/macos-dev.sh
```

The script builds `Mousehole.app`, installs it to `~/Applications` and starts it. The first time, it
creates a certificate in your login keychain and signs the app with it. If macOS asks whether `codesign`
may use the key, choose **Always Allow**. Then give Mousehole the Accessibility permission when it asks.

Use the script for updates too. An app that is built in another way loses the permission with every
build, see [CONTRIBUTING.md](CONTRIBUTING.md#the-accessibility-permission-on-macos).

</details>

<details>
<summary>Windows</summary>

Install [MSYS2](https://www.msys2.org), which provides the compiler and the libraries. Then open
**MSYS2 MINGW64** from the Start menu, go to the folder of Mousehole, and run:

```sh
scripts/build-windows.sh --install-deps
```

This creates the folder `target\release\windows\Mousehole`, which contains everything the program needs.
Move it to where you want to keep it, and start `Mousehole.vbs` in it. You can also copy the folder to
another Windows computer.

The same can be started from PowerShell, for example by a coding agent:

```powershell
$env:MSYSTEM = "MINGW64"; $env:CHERE_INVOKING = "1"
C:\msys64\usr\bin\bash.exe -lc "scripts/build-windows.sh --install-deps"
```

</details>

### Start with the desktop on Linux

Copy the program, the icon and the menu entry:

```sh
sudo install -Dm755 target/release/mousehole /usr/local/bin/mousehole
sudo install -Dm644 dev.leonliu.Mousehole.desktop -t /usr/local/share/applications
sudo install -Dm644 mousehole-gtk/resources/dev.leonliu.Mousehole.svg -t /usr/local/share/icons/hicolor/scalable/apps
```

To run Mousehole in the background after you log in, use the systemd service. It expects the program
in `/usr/bin`, so change `ExecStart` in the copied file first:

```sh
install -Dm644 service/mousehole.service -t ~/.config/systemd/user
sed -i 's|/usr/bin/mousehole|/usr/local/bin/mousehole|' ~/.config/systemd/user/mousehole.service
systemctl --user daemon-reload
systemctl --user enable --now mousehole.service
```

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build, test and change Mousehole, and
[DOC.md](DOC.md) explains how it works. Reports about systems that work or do not work are very
welcome.

## Acknowledgements

Mousehole is a fork of [Lan Mouse](https://github.com/feschber/lan-mouse). The core of it, sharing a
keyboard and mouse between Windows, macOS and Linux over an encrypted connection, is the work of the
Lan Mouse maintainers and contributors. Mousehole adds clipboard sharing, file sending including drag
and drop, shortcut translation between Mac and PC, a redesigned window and tray icon, and other
personal quality of life features.
