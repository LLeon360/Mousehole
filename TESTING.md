# Testing with two computers

Capture, emulation, the clipboard and permissions behave differently on every operating system, and
automated tests cannot cover them. Changes to this code have to be tried on real computers. Run the
steps that your change can affect, on each operating system that it affects. Before a release, run all
of them with every pair of operating systems.

Both computers need the same build and must be on the same network. Computer A is the one whose
keyboard and mouse you use. B is the other one. Where a step does not say which of them is which, do
it once in each direction.

[CONTRIBUTING.md](CONTRIBUTING.md) covers building and testing on one computer, and says what to include
if a step fails.

To get a detailed log, set `MOUSEHOLE_LOG_LEVEL=debug` and start Mousehole from a terminal. At this
level the log contains every key you press while controlling another computer. Do not type passwords
meanwhile, and look through a log before you post it.

## Setup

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

## Pairing and authorization

| Step | Expected result |
| --- | --- |
| Open Mousehole on both computers, which have not authorized each other. | Each lists the other one under "Nearby computers". |
| Choose "Pair" on A. On B, select a code that A does not show. | B says that the codes did not match. A is not under "Authorized computers" on B. |
| Let the firewall of B block Mousehole, and choose "Pair" on A. Allow it again afterwards. | After about five seconds, the dialog says that B does not answer. |
| Choose "Pair" on A again, select the right code on B, then confirm on A. | Each lists the other one under "Authorized computers". B is a client on A and is turned off. |
| Turn on the client on A. Remove A from the authorized computers on B, then move the pointer on A against the edge towards B. | The pointer stays on A. Nothing moves or is typed on B. B says that A wants to connect. |
| Authorize A on B again. Remove B from the authorized computers on A, and move the pointer against the edge again. | The pointer stays on A. A says that it is not connected because B is not authorized, and offers to pair. |

## Keyboard and mouse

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
| With a third computer C that A has as a client, put C to the right of B under "Arrangement" on A. Move the pointer from A through B and on past the right edge of B. | It appears at the left edge of C, and the keyboard types on C. Nothing is left pressed on B. |
| Move back past the left edge of C, and on past the left edge of B. | It goes to B, then to A. |
| Cross to C again, then disconnect B from the network and move past the left edge of C. | Control returns to A. |
| Drag a window on B to its right edge, with the button held. | The pointer stays on B. |
| Put B on the right of A and C above B. Press the shortcut of C. | A controls C, and the pointer leaves C past its bottom edge to B. |
| Turn B off on A, with C two places to the right. Move past the right edge of A. | The pointer goes to C. |
| Let B have C as a client on its right. Control B from A and move past the right edge of B while A has nothing there. | The pointer stays on B. Nothing is typed on C. |
| Turn on the shared desk map on A (`shared_desk_map = true` under `[shortcuts]` in `config.toml`), with B and C set up on each other too. Move C under "Arrangement" on B. | A, B and C show C in the same place relative to each other. |
| On A, set the pointer speed of B to 200, and cross to B. Set it to 50 and move the mouse very slowly. | The pointer on B is twice as fast, then half as fast, and also follows slow movement. "Pointer speed of this computer" in the settings of B shows the same number. |
| Leave the speed of B at 50 and cross from B to A with the mouse of B. | The pointer on A is twice as fast as it is with a speed of 100. |
| Choose "Game mode" in the menu of A and move the pointer against the edge. Turn it off again. | The pointer stays on A while game mode is on, and crosses afterwards. |
| While B controls A, turn on game mode on A with the keyboard of A. | The pointer of B is back on B at once, and B says that A is in game mode. No key stays pressed on A. |
| Try to cross from B to A, with the pointer and with the shortcut. Turn game mode off on A, and try again. | Both are refused, and the entry of A in the window of B says "In game mode". Afterwards both work. |
| **Game mode at the icon.** Turn game mode on with its shortcut, with the menu of the window, and with the menu of the icon (right click). | Each time, the icon shows a game controller, its tooltip says how to turn game mode off, and "Game mode" is checked in both menus. All of it goes back when game mode is off. |
| **Note at the icon.** With A running macOS or Windows, type in an editor on A, close the Mousehole window, and cross to B. | A note opens next to the icon of A with the name of B and the shortcut. It closes when control returns. The editor on A still has the focus. |
| Turn off "Show how to return" in the settings of A, and cross to B. | No note opens. |
| On Windows, repeat the first step with the icon behind the arrow (^), with the taskbar on another side if Windows allows it, and with a second screen that has a different scale. | The note is completely visible next to the icon or the arrow, and its text has the size of other texts. It is not in the taskbar or in Alt+Tab. |

## Shortcuts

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
| Under **Keyboard** on A, choose "A shortcut for each position", with B to the right. Press Ctrl+Alt+Right, then Ctrl+Alt+1. | A row "Shared desk map" appears, turned on. Control moves to B and back. The number of B does nothing now. |
| Also choose positions on B, keep the shared map on, and press the same position shortcuts with the keyboard of each. | Each shortcut leads to the same computer from both. Moving a computer in the arrangement of one moves it on the other. |
| Move B to the left edge and press Ctrl+Alt+Right in a program that uses it, then Ctrl+Alt+Left. | The program gets Ctrl+Alt+Right. Ctrl+Alt+Left goes to B. |
| With positions chosen, on each system try Ctrl+Alt and the arrows with a computer on that side: on Windows with the graphics driver installed, on macOS with a window manager if you use one, and from Linux while controlling a GNOME computer. | Control moves. The screen does not turn and no window or workspace moves. |
| Choose "A shortcut for each computer" again. | The numbers work again, and Ctrl+Alt and the arrows reach programs. |
| Start the new version with a `config.toml` of an older one that sets `left` under `[shortcuts]`. | Positions are chosen, the shortcut for the left edge works as before, and the shared desk map is off. |
| Press Ctrl+Alt+0 while another program is in front, then the number of B. Press Ctrl+Alt+0 again. | A message says that game mode is on and how to end it. The number of B reaches the program, and the pointer does not cross. Both work again afterwards. |
| On Linux, cross to B with the pointer and press the number of this computer. | Control returns. |

## Key translation

A and B are a Mac and a PC. Do each step with the keyboard of each.

| Step | Expected result |
| --- | --- |
| Copy and paste in an editor on B with the keys you use on A. | They work. No modifier stays pressed afterwards. |
| Switch browser tabs with Ctrl+Tab (Control+Tab), then close one. | The tabs switch and the tab closes. |
| Change a switch under **Mac keyboard controlling a PC** on the PC, and one under **PC keyboard controlling a Mac** on the Mac. Look at **Keyboard** on both. | Both computers show both changes. The other section does not change with either. |
| Under **Shortcuts for both keyboards**, turn on **Quit a program** with everything off. Press Alt+F4 on the PC to the Mac, and Command+Q on the Mac to the PC. | Each quits the program. The other switches of both sections are still off. |
| With system shortcuts on, open two windows of one program on the Mac and press Alt+` on the PC keyboard. Then press Ctrl+` in a code editor. | The windows switch. The editor opens its terminal. |
| Under **Keyboard** on A, turn on **System shortcuts** for that keyboard. Hold Alt (Command), press Tab twice, then add Shift. | The program switcher of B stays open while the key is held, and goes back with Shift. |
| Try each of the other switches on the page. | Each does what its row says, and does not when it is off. Note any that A never receives, in particular Command+Space, Command+Tab and Control+arrows on a Mac keyboard. |
| Hold Ctrl and a letter while you cross back to A. | Nothing stays pressed on B. |

## When something goes wrong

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

## Clipboard and files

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
| Give "Lock all computers" a shortcut under Shortcuts, and press it, once on A and once while A controls B. | Both screens are locked, and control is on A after unlocking. |
| Turn on the system shortcut "Lock the screen". While a PC controls a Mac, press Windows+L. | The Mac and the PC are locked. After unlocking, control is on the PC and no key is stuck. |
| Choose "Windows+L" under "Lock all with the usual lock keys" on a Mac, and press Windows+L, once with control on the PC and once on the Mac. | Both are locked. |
| Choose "Both", and press Control+Command+Q on a Mac. | The Mac and the other computers are locked. |
| While a Mac controls a PC, press Control+Command+Q, with that choice off. | The PC is locked and the Mac is not. Control is back on the Mac. |
