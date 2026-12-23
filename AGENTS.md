# Instructions for coding agents

## What Mousehole is for

Mousehole lets one keyboard and mouse control several computers on a local network, and shares the
clipboard and files between them. Its users have computers with different operating systems on one
desk, often a Mac next to a Windows or Linux computer, and want to use them as if they were one.

They depend on it for every key they press. A failure does not stay inside the program: it can leave
someone with a mouse that does not respond, a key that stays pressed on another computer, or a
password typed into the wrong one. Judge a change by what happens to that person when the network
drops, the other computer sleeps or a permission is missing, and not only by whether it works when
everything is fine.

## What to read

- If you were only asked to install or build Mousehole, follow
  [Building from source](README.md#building-from-source) and change no code. The permissions that macOS
  asks for have to be given by the user.
- Before you change code, read the section of [DOC.md](DOC.md) about that part. It has the reasons
  behind the design. Several of them are not visible in the code, and a change that looks like a
  simplification can break them.
- Before you test or add a backend, read [CONTRIBUTING.md](CONTRIBUTING.md). It explains how to test
  on one computer, and [TESTING.md](TESTING.md) has the checklist for two.
- [README.md](README.md) is for users, and [config.toml](config.toml) describes every option.

## Principles

These are the reasons that decide most questions about a change. They do not cover every case. If a
principle does not fit yours, go by the reason it gives and say so.

- **Control must always come back to the user.** While another computer is controlled, the local
  keyboard and mouse do nothing. If that state does not end, the user cannot even close Mousehole.
  Every new way to wait, fail or lose a connection needs a way back.
- **Input and clipboard go only to computers the user has authorized.** They contain passwords. Do not
  send anything before the certificate of the other side has been checked, and never fall back from
  one chosen computer to all of them.
- **Do not block the daemon's thread.** It forwards mouse movement, so a file or clipboard operation
  on it makes the pointer stutter.
- **Different versions have to work together.** People update their computers one at a time. Only add
  to the messages between computers, as described in
  [DOC.md](DOC.md#compatibility-between-versions).
- **Do not guess how an operating system behaves.** Capture, emulation, permissions and the clipboard
  differ between Windows, macOS, X11 and the Wayland desktops, and most of that code cannot run on the
  computer you are working on. Look for documentation, ask if a requirement depends on it, and say
  which systems you have tested and which you have not.
- **Keep the structure of `input-capture`, `input-emulation` and `input-event`.** They come from
  the project that Mousehole is based on (see the README), and its fixes are still merged. Moving or
  renaming code there makes every later merge harder. All other code can be restructured.
- **Do what was asked.** Report other problems you notice instead of fixing them in the same change,
  so that the change can be reviewed.

## Writing

Write comments, documents and commit messages for a developer who has just cloned the repository and
knows nothing about the conversation you are in. State facts and their consequences in plain, complete
sentences.

- A comment is useful if a maintainer would otherwise get something wrong. Do not repeat the code,
  describe what it used to be, justify your change, or mention issue numbers without saying what they
  are about.
- Documents explain purpose and reasons. Do not list functions or fields that the code shows, because
  such lists become wrong without anyone noticing.
- If your change makes a sentence in a document wrong, correct it in the same change.
- Commit subjects have the form `type(scope): what changes`, for example
  `feat(windows tray): send files dropped on the icon`. The type is `feat`, `fix`, `docs`, `test`,
  `refactor` or another usual one, and the scope names the part in a word or two. The reader can then
  tell from the list of commits what kind of change each one is and where it is.
- Texts in the window are for people who are not developers. They say what happened and what to do
  next.

## Before you finish

```sh
scripts/ci.sh             # format check, clippy with warnings as errors, all tests; scripts/ci.ps1 on Windows
scripts/check-macos.sh    # on Linux, if you changed code for macOS
```

After a change to the clipboard, files, authorization or the command line, also run
`scripts/clipboard-e2e.sh` and `scripts/file-transfer-e2e.sh` on Linux.

`cargo run`, `test-capture` and `test-emulation` take over the real keyboard and mouse of the computer
they run on. Ask before you start them. `--capture-backend dummy --emulation-backend dummy` avoids
this, and the scripts above use it.

In your report, name the steps of the checklist in [TESTING.md](TESTING.md) that someone has
to try on real computers, because the tests do not cover them.
