# Velocity, Velora's desktop: the plan

Windows on the screen, a pointer, and programs from Linux and Windows side by side. Steps 1 to 4, the pointer, windows, a terminal and the desktop itself, are built, and a file manager and a text editor. The rest isn't.

## How it would work

    Linux program ----------------------> Velocity -> the screen
    Windows program -> user32, gdi32 --->    ^
                                             |
                                  mouse and keyboard

- **Velocity is an ordinary program,** in Rust, not part of the kernel. If it crashes, Velora goes on, and the text screen comes back.
- **The kernel gives it three things:** the screen's pixels, the mouse and keyboard as events, and memory it can share with other programs.
- **Each program draws its own window** in shared memory. Velocity puts the windows together, and sends each its clicks and keys.
- **Programs talk to it in Wayland,** the language Linux's desktops use. Linux programs made for Wayland could then run as they are, once the rest of what they need is there. Velora's own `user32.dll` and `gdi32.dll` would speak it too, so there's one desktop for both systems. The other way, a language of our own, is less work at first, but every Linux program would then have to be adapted.

The Wayland part is our own, written in Rust from the protocol's description. No code comes from other desktops.

## One look for every window

**Velocity draws the frame of every window itself:** the title bar, circles to close, put away and fill the screen, the corners and the shadow. A program fills in only the inside.

- **Linux programs** are told that the desktop draws the frame (Wayland's `xdg-decoration`).
- **Windows programs** get theirs from our `user32.dll`, which leaves the frame to Velocity. Message boxes and the windows to open and save files come from our DLLs too, in the same look.
- **The exception:** programs that insist on drawing their own title bar, such as many of GNOME's, and Chrome. Velocity must not add a second one. Where they let the desktop choose the buttons' order, it does.

The look is Velocity's own: the title is on a tab whose end leans like Velora's V, in the accent colour for the window in front. The rules for everything that's drawn are in `design.md`.

## What's there already

- A screen made of pixels, from a BIOS or UEFI. Velora draws on it without the graphics card's help, which is enough for windows but not for games.
- Unix sockets that can pass descriptors, `epoll`, ptys for a terminal window, threads, and all the processor's cores.
- Shared memory without a file (`memfd_create`).
- Rust programs built for Linux (musl) run.

## Steps

1. **The pointer** (built): the PS/2 mouse, events for programs, and the screen for one program. `pointer` moves an arrow about. To try on the ThinkPad.
2. **Windows** (built): Velocity shows windows that can be moved, resized, closed and put in front, for its own test programs.
3. **A terminal in a window** (built), so that everything Velora runs today can be used from the desktop.
4. **The desktop itself** (built): islands with a clock and how busy the PC is, a dock with the programs, a menu, a background, settings.
5. **Linux programs** made for Wayland, small ones first.
6. **Windows programs with windows:** the first `user32.dll` and `gdi32.dll`. Exceptions and `LoadLibrary` probably come before that.

## Not decided

- Whether Velora starts in the desktop or in the shell. The shell until the desktop is solid, with `velocity` to start it.
- For the Windows side: writing those DLLs or adapting Wine's (see `notes.md`).

## The pointer, step 1

Type `pointer` at the shell. The left button draws, the right one wipes the screen, the wheel changes the brush, and Esc ends it. The corner shows what comes from the mouse and the keyboard.

- **`src/mouse.rs`** gets the mouse on the keyboard controller going, and reads it: movements, up to five buttons, and a wheel. Touchpads speak the same language when nobody asks for more, so they work as plain mice: one finger, and no gestures. Mice in a USB port (`usb.md`) and touchpads on I2C (`touchpad.md`) have drivers of their own, and end up in the same events.
- **`src/input.rs`** gives programs every press, release and movement, in `/dev/input/event0` (keyboard) and `event1` (mouse), as Linux does. `event2` is for what says where it is on the screen, not how far it moved: tablets, touch screens, and the mouse that virtual machines give.
- **`src/display.rs`** lends the screen to one program, through `/dev/fb0`. The program has the pixels in its own memory.
- **`disk/velocity`** is Velocity's own code, in Rust. So far it has the devices, drawing in memory, and `pointer`.

**The screen always comes back** when the program ends, also when it crashes or is killed. If it hangs, **Ctrl+Alt+Backspace** ends it. On Linux the text screen stays dark in those cases unless some other program puts it right.

All of it is for root only, since who reads the keyboard reads passwords.

### Tests

- **`/inputtest`** checks the devices: what they say about themselves, who may have them alone, mapping the screen and sharing it with a child, that no memory is lost, and that the text comes back after an exit, a crash and a kill. `inputtest watch 20` prints events as they come. The numbers in it were compared with Linux's headers.
- **In QEMU,** with a pretend mouse: drawing, buttons and wheel, checked in pictures; 400 movements in a row with one core and two other programs keeping it busy; a display in text mode, where `pointer` says there's no screen for it; and a crash of the kernel itself, whose message shows over the program's picture.
- **`cargo test`** checks the packets, also cut short and out of step, and the keys' codes.
- **From the stick,** under UEFI in QEMU, and in VirtualBox (where the mouse was found, but nothing could move it).
- **Not tried yet:** a real touchpad.

`timetest` failed once in the suite ("writing through a shared mapping"), with another project compiling on the PC, and never in 6,500 more runs. It now prints the times it saw. `sigtest` could fail on a busy machine because two signals became one, which is allowed: the test was wrong, and is fixed.

## Windows, step 2

Type `velocity` at the shell. It opens a terminal, or the programs named after it: `velocity /bin/drawpad /bin/drawpad` gives two windows to draw in.

| To | Do this |
| --- | --- |
| Move a window | Pull its title bar |
| Change its size | Pull an edge or a corner |
| Fill the screen, and back | The green circle, or click the title bar twice |
| Put it away | The yellow circle, or click its program on the dock. Another click there brings it back |
| Close it | The red circle, or Alt+F4 |
| Go to the next window | Alt+Tab |
| Open another terminal | The right button, on the background |
| Start a program | Click it on the dock. For the others, the V on the dock or the Windows key, then click it, or type some of its name and press Enter |
| Start one that's open once more | The middle button on the dock, or the menu |
| Leave the desktop, restart, turn off | The power button at the top right, twice to be sure. Typing "turn off" in the menu works too. Ctrl+Alt+Backspace leaves at once |

If a program doesn't answer, the second click on its cross, at least two seconds after the first, shuts it out.

- **`src/memfile.rs`**, in the kernel: memory that programs share through a descriptor, with Linux's seals.
- **`disk/velocity/src/server`** is the desktop: `requests.rs` does what programs ask for, `windows.rs` knows where windows are and what the mouse and the keys do to them, `look.rs` draws the frames.
- **`disk/velocity/src/client.rs`** is for our own programs: a window with a picture to draw on, and events. `drawpad` uses it.

**Programs can't harm the desktop.** It copies what they draw with ordinary reads, so memory that a program takes away again is an error for that program, not a crash. A program that breaks Wayland's rules is told so and disconnected.

### Not there yet

- Menus that move along when their window changes its size while they're open.
- Keyboards other than the US one.
- Copy and paste, a program's own pointers, and drawing with the graphics card's help.

### Tests

- **On Linux, without a screen:** the server ran with windows from a C program that uses the real Wayland library, `libwayland-client`: moving, changing the size at two corners, filling the screen four ways, the shelf, keys, closing, and three kinds of misbehaving programs.
- **12,000 random steps** with the mouse and keys, comparing the screen drawn bit by bit with one drawn afresh. This found two mistakes, both fixed: a title bar left behind when going from full screen to maximized, and signs left on the round buttons.
- **5,800 messages of nonsense** from badly behaved connections: no crash, and nothing left open.
- **On Velora in QEMU:** the same actions with a mouse, checked in pictures, and programs that end or are killed.
- **`/sharetest`** checks the shared memory. It passes on Linux too.
- **On a real PC:** the HP (2026-12-25).

## The terminal, step 3

`terminal` is a window with a shell in it, or with the program named after it: `terminal /bin/nvim notes.md`. Everything that runs in Velora's shell runs there. When the program ends, the window closes, and closing the window ends the program.

- **Looking back:** the wheel, or Shift+PageUp and Shift+PageDown, through the last 5,000 lines.
- **The mouse** goes to programs that ask for it, such as Neovim.
- **Changing the window's size** changes the terminal's, and programs are told. Long lines are wrapped anew for the new width, as in Linux's terminals, and what's typed stays.
- **`clear`** empties the window and what one could scroll back to, as on Linux. Ctrl+L empties only the window.
- **Choosing text:** pull the mouse over it, or click twice for a word and three times for a line. Beyond the top or bottom edge, the text moves along. In a program that uses the mouse itself, such as Neovim, hold Shift.
- **Copying and pasting:** Ctrl+Shift+C and Ctrl+Shift+V, because Ctrl+C ends programs here, as on Linux. Ctrl+Insert and Shift+Insert do the same. Lines that were too long for the window are copied as one.
- **What it says it is:** `xterm-256color`, with any colour. Neovim, tmux and machines reached with `ssh` know that kind. The text screen is still a `linux` terminal.

**The shell had a part in this.** BusyBox took the signal that the window's size changed for an interruption, so each step of pulling a window dropped what was typed and began a new prompt. Its `clear` also left what had scrolled away. `disk/busybox.patch` mends both, and `scripts/build-busybox.sh` applies it.

How it's built, in `disk/velocity/src/terminal`: `mod.rs` is the screen of characters, `read.rs` understands what programs write, `keys.rs` knows what keys and the mouse send, and `paint.rs` draws only what changed. `bin/terminal.rs` joins them to a window and a pty.

### Not there yet

- Keyboards other than US ones, italics, and other letter sizes. Letters the font lacks, such as Chinese ones, show as ■.

### Tests

- **900 random mixtures of text and escape sequences,** each also given to tmux, comparing the screens. The 22 that differ were looked at: they come from how tmux stores tabs, or are rare cases where this follows xterm.
- **83 MB of garbage** with random sizes: no crash.
- **Changing the size:** 200 commands of random length, half typed, each with the window pulled through 12 random widths. Nothing was lost, doubled or eaten.
- **On Velora in QEMU,** checked in pictures: colours, Neovim (also with its window pulled larger and filling the screen), tmux, Ctrl+C on a program that never stops, a held key, the wheel, and that nothing is left running after the window is closed. `cat` of 29,000 lines takes 0.03 s.
- **On a real PC:** the HP (2026-12-25).

## The desktop itself, step 4

- **The long island,** at the top left, has the date and the time, and how busy the processor, the memory, the disk and the network are. On a narrow screen the last ones are left out.
- **The short island,** at the top right, has Wi-Fi (if Velora can use the PC's: see `wifi.md`), the battery (if there is one: see `battery.md`) and the power button.
- **The dock,** at the bottom, has the button for the menu and five programs that are always there, then any others that are open. An open program has a line under it, longer and in the accent colour for the one in front. All windows of a program are in one place: a click goes on to the next. The pointer on a program shows its window's title, or how many it has.
- **While a window fills the screen the dock is away.** It slides in when the pointer goes to the bottom edge, and with the menu. A window that has the whole screen for itself, as a film would, covers the islands too, and only the Windows key brings them back.
- **The menu** opens over the dock and has the programs that can be started, with their icons. Typing searches them, the arrows and Enter pick, and Esc closes it. The field at the top is one like all others: see "Copying and pasting".
- **`settings`** has a light and a dark look, six backgrounds, six colours, how solid the islands, the dock and the menu are, the dock's size, and the clock: 12 or 24 hours, and the time zone. A change counts at once. What's chosen is in `/etc/velocity/settings`, which can be edited by hand too. When Velora runs from a stick, it's gone when the PC is turned off, as all files are.

**To add a program to the menu,** put a file that ends in `.desktop` in `/usr/share/applications`, as on Linux. The desktop sees it without a restart:

    [Desktop Entry]
    Type=Application
    Name=Notes
    Exec=/bin/nvim /home/velora/notes.md
    Terminal=true
    Icon=drawing

`Icon` is one of `folder`, `equinox`, `terminal`, `settings`, `drawing`, `nvim`, `activity` and `computer`. Without one it's the name's first letter.

How it's built: `server/panels.rs` works out before each picture what the islands, the dock and the menu show (`islands.rs`, `dock.rs` and `menu.rs`), and draws them again only if that has changed. `monitor.rs` reads how busy the PC is every two seconds, from the files that Linux has for it. `programs.rs` reads the `.desktop` files, `settings.rs` and `clock.rs` do what they're called, and `bin/velocity.rs` starts what was chosen.

### Not there yet

- Pictures as backgrounds, and icons from picture files, which Linux programs bring along.
- Choosing a network on the desktop, choosing which programs are always on the dock, and a warning when the battery is nearly empty.
- Summer time: the time zone is a fixed difference. It's for the desktop's clock only, and `date` in a shell still says UTC.
- Windows side by side by pulling them to an edge, and other keys of one's own.

### Tests

- **On Linux, without a screen:** the islands, the dock and the menu by mouse and by keys, and that programs hear nothing of what's done there; turning off only after asking; the dock sliding away and back, also halfway; full screen; several windows of one program; 40 programs in the menu.
- **About 23,000 random steps,** comparing the screen drawn bit by bit with one drawn afresh. With the test before, this found two mistakes, both fixed: the button's light and the menu's colour stayed as they were. With the islands and the dock, 8,900 more (2026-12-25) found a third: a window kept its old icon when the list of programs changed.
- **On Velora in QEMU,** checked in pictures: starting programs, all of the settings, a made-up battery, leaving, coming back and turning off; and from the stick's image, by UEFI.
- **Not tried yet:** a real PC. The version before this, with steps 1 to 3, works on the HP (2026-12-25).

## The look, step 4b

Everything is drawn after `design.md` since then: smooth letters, line icons, light and dark, and our own window frame. It was tested as step 4 was, and besides:

- **Letters:** a test draws every letter shape in the four fonts. A full-HD screen of terminal text takes about 6 ms on the ThinkPad under Linux, where the old font took 3.
- **About 10,500 random steps** on screens of 400x300, 1024x768 and 1920x1080, with no differences.
- **On Velora in QEMU,** from the disk and from the stick's image: the menu, light and dark, Settings by keyboard, Neovim, turning off.
- **In VirtualBox** it works on the user's own machine (2026-12-25).
- **Not tried yet:** a real PC.

## Programs' menus

A menu, a list to choose from or a hint is a small window that belongs to a larger one (Wayland's `xdg_popup`). Its program says beside what it should be, and what may be done if there's no room: the other side, further along, or smaller. So it stays between the islands and the dock.

- One that was opened by a click gets the keys. A click elsewhere, Velora's own menu, or another window in front closes it.
- Hints leave the mouse to what's under them, if the program says so.
- The program draws all of it, its shadow included.

How it's built: `server/popups.rs`. Tried on Linux with GNOME's calculator (all its menus, choosing, Escape, clicks beside, switching windows), with 9 rounds of random messages, and in QEMU with Alpine's calculator.

## Surfaces inside of others

Some programs put parts of a window on surfaces of their own (Wayland's `wl_subsurface`): `foot` does so with its search field and the labels of links. They change together with the surface that they're in, or on their own, as the program says.

How it's built: `server/layers.rs` puts a window and what's in it together to one picture, so frames, round corners and menus needn't know. What reaches out of the window isn't shown. At most 1,000 for a program, 50 deep.

`target/t/sub.py` (kept with the other test scripts, not in the repo) checks about 40 things: when something is seen, the order, who gets the mouse, and what's refused. There were 4 rounds of random messages too.

## What the keys mean

Programs are given a table of the keys (`server/keymap.rs`), in the language of xkb. It's made from the same list as Velora's own terminal uses: a US keyboard, whose number block always gives numbers. Without the table `foot` can't be typed in, and GNOME's calculator ignored digits after its menu had been closed.

## Copying and pasting

What's copied in one window can be pasted in any other, also after the first has been closed. It's gone when the desktop is left.

**In a field to type in** (so far the menu's search): Ctrl+C, Ctrl+X and Ctrl+V, Ctrl+A for all of it, Shift with the arrows, Home and End to choose, and Ctrl to go by words. The mouse sets the cursor and chooses, and two clicks take everything. In the menu the arrows alone still go through the programs. In the terminal it's with Shift: see step 3.

**For programs** it's Wayland's own way (`wl_data_device`), so Linux programs with windows will find it as they expect. A program only says which kinds it can give, and is asked when somebody pastes. The desktop asks for text at once and keeps it, up to 16 MB, unless a password manager says that it's a password. Only the program in front can copy, and only it is told what there is.

**Programs in a terminal** can copy too, by an escape sequence (OSC 52), also through `ssh`. They can't read what others copied. What's pasted has its control characters taken out, so a text can't press keys, and programs that ask for it get marks around it (bracketed paste).

How it's built: `server/clipboard.rs` is the desktop's side, `client.rs` has `copy` and `paste`, `terminal/select.rs` chooses text in the terminal, and `field.rs` is the field for every program.

### Not there yet

- Pulling text or files from one window to another, and the middle button to paste.
- Copying pictures works between programs, but isn't kept when the first one ends.
- Undo in fields, and keys that repeat while held in the menu.

### Tests

- **On Linux, with the real `wl-copy` and `wl-paste`:** text both ways, 2.5 MB of it, a picture, clearing, and text that outlives its program. 387 kB pasted into a program in the terminal arrived whole.
- **About 7,200 random steps** with copying and pasting among them, on two screen sizes: no differences between the screen drawn bit by bit and drawn afresh.
- **4,700 messages of nonsense** to the new parts: no crash, and nothing left open.
- **On Velora in QEMU:** from the terminal to itself, Neovim, the menu, and another terminal.
- **Not tried yet:** a real PC.

## Equinox, the file manager

Named after the project of the same name that it grew out of; the idea of its operations and its design (redrawn for Velora) come from there. `equinox [FOLDER]`, or from the menu.

- **At the side** are the home folder and what's in it that everybody has, the folders one has pinned, sticks, the whole of Velora, and the Trash. The rest is the folder, as pictures or as a list that can be sorted.
- **What's chosen** brings a small bar with what can be done. The right button has the same as a menu, and the keys work too: Enter, F2, Ctrl+C, Ctrl+X, Ctrl+V, Ctrl+N, Ctrl+H, Ctrl+F, Ctrl+I, Del, Backspace to go up, Alt with the arrows, and letters to find a name.
- **To copy or move** one chooses, goes where it belongs, and presses "Copy here" or "Move here".
- **Nothing is written over, and nothing is lost by a slip.** If a name is taken, it asks: keep both, or replace, and then the old one goes to the Trash. The Trash has "Undo" and "Put back". Only what's in the Trash can be deleted for good, after a question where Enter means no.
- **What Velora needs** can't be moved or thrown away: what's straight in `/`, and the home folder. What's deeper, in `/bin` for example, can: as root, one still has to be careful.
- **To open:** text goes to Meridian (below), programs of Linux and Windows to a terminal. Nothing shows pictures yet, and it says so.
- **To search** (Ctrl+F, or the field at the top) one types a part of the name; of several words, all have to be in it, in any order. It looks in the folder one is in and all that are in it, in a thread of its own, and shows the first 1,000. It doesn't follow links, and leaves out the Trash, `/proc`, `/sys` and `/dev`. What's found can be used like anything else, and "Show in its folder" goes where it is. Esc goes back.
- **Info** (Ctrl+I) is a panel at the right about what's chosen, or about the folder: what it is, its size, when it was changed, what one may do with it, and how a text begins.
- **To pin a folder** to the side, or take it away again, there's the right button. A pinned folder that's renamed or moved in Equinox stays pinned. They're kept in `~/.config/equinox/pins`.
- **It follows** what other programs do in the folder, sticks that come and go, and the look when that's changed.

`src/files.rs` does the work, in a thread of its own, and knows nothing about windows; nor do `src/search.rs` and `src/pins.rs`. `src/bin/equinox` has `draw.rs`, how it looks, and `main.rs`, what the mouse and the keys do. The Trash is where Linux's desktops have it (`~/.local/share/Trash`).

**Root's home folder is `/root` now,** as on Linux. It was `/`, where a person's files would have been among the system's. Programs that the desktop starts begin there.

### Not there yet

- Searching for what's in files, not only for their names.
- Changing the order of the pinned folders.
- Pulling things with the mouse, and choosing several by pulling around them.
- Changing what's on a stick: Velora can't write to them yet.
- Getting to the places at the side with the keyboard.

### Tests

- **`files.rs`:** copies compared with what was copied, with links, odd names and dates; into itself; stopped, and with something that can't be copied; replaced and had back; the Trash and back when the place is taken or gone; that only the Trash is ever deleted from.
- **`search.rs` and `pins.rs`:** names by several words, hidden ones, links in a circle; pinned folders with odd names, renamed and moved.
- **Search, Info and pins, on Linux:** by mouse and keys in light and dark, also in a narrow window, 2,800 random steps, and a search through 60,000 files (110 ms of work for six letters; nothing used at rest). In QEMU too.
- **On Linux:** 15 checks by mouse and keys in light and dark, 10,000 random steps in a sealed-off place without a crash or anything half done, and a folder with 20,000 files (110 ms to open; nothing used at rest).
- **In QEMU:** folders, names, the Trash, Neovim, a Windows program, and copying a stick's files. That showed that `access` said yes to writing on a stick; it says no now, as on Linux.
- **Not tried yet:** a real PC.

## Meridian, the text editor

`meridian [FILE]`, from the dock or the menu, or by opening a text in Equinox. Each file has a window of its own. The drawing is `design/meridian.html`.

- **What's done most** is in one row above the text: undo, redo, find, a menu, and Save, which is in the accent colour only when there's something to save.
- **Notes and code** look different: code has letters that are all as wide, and line numbers. Meridian goes by the file's name; pressing "Text" or "Code" below changes it. Long lines are folded between words, unless one switches that off.
- **Undo** goes back word by word, also past the last time it was saved. What "Replace all" did is undone at once.
- **Finding** marks everything that's found, and capitals don't matter. Enter goes to the next one, Shift+Enter back; Tab goes to "Replace with", where Enter replaces one and Ctrl+Enter all.
- **The keys** are the usual ones: Ctrl with S, O, N, F, G (go to a line), Z, Y, A, C, X, V and W; Ctrl with + and - for the text's size; Shift chooses. Pressing twice chooses a word, three times a line.

**What's written isn't lost:**

- Closing a window with changes asks first.
- A copy of what isn't saved is kept in `~/.local/share/meridian`, for its owner only, a moment after one stops typing. If Meridian or the PC stops, the next time the file is opened it offers the copy. (On a stick that forgets everything when it's turned off, the copies are forgotten too.)
- A file is written beside the old one first, and takes its place only when it's complete, with the same owner and rights. Where that can't be done, because it has several names or its folder can't be written to, it's written over.
- If another program has changed the file, or the name is taken, it asks, and Enter means no.
- How lines end (as Windows has them, or not) stays as it was.

### In the code

- `src/text`: `mod.rs` has the lines, the cursor, undo and finding; `page.rs` folds, scrolls and draws them, and knows the keys and the mouse; `file.rs` reads and saves; `kept.rs` has the copies. Any program can have a text of many lines with it.
- `src/chooser.rs`: the window for opening and saving, for all programs, later those of Windows too.
- `src/bin/meridian`: `draw.rs`, how it looks, and `main.rs`, what's done.

### Not there yet

- Colours for code.
- Files over 8 MB or 500,000 lines, and those that aren't UTF-8: it says so.
- Remembering the text's size and what was open.
- Scrolling sideways with the wheel needs Shift, and only counts when long lines aren't folded.

### Tests

- **`text`:** 12,000 random changes compared with a simpler way of making them, and all undone and done again; 9,000 random keys, presses and sizes, after each of which the layout is what it would be anew and the cursor is in sight; files that stay the same byte by byte; links, rights and second names.
- **On Linux:** some 30 checks by mouse and keys in light and dark, among them killing it and having the text back, and 8,400 random steps in a sealed-off place: no crash, nothing left behind, and no differences between the screen drawn bit by bit and afresh. A file with 100,000 lines takes 50 ms of the processor to open and 15 MB, and each letter typed into it 4 ms; at rest it uses nothing.
- **In QEMU:** writing, saving, opening from Equinox, killing it and having the text back.
- **Not tried yet:** a real PC.
