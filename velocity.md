# Velocity, Velora's desktop: the plan

Windows on the screen, a pointer, and programs from Linux and Windows side by side. Step 1, the pointer, is built, on branch `feat/velocity`. The rest isn't.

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

**Velocity draws the frame of every window itself:** the title bar, round buttons to close, minimize and maximize, the corners and the shadow. A program fills in only the inside.

- **Linux programs** are told that the desktop draws the frame (Wayland's `xdg-decoration`).
- **Windows programs** get theirs from our `user32.dll`, which leaves the frame to Velocity. Message boxes and the windows to open and save files come from our DLLs too, in the same look.
- **The exception:** programs that insist on drawing their own title bar, such as many of GNOME's, and Chrome. Velocity must not add a second one. Where they let the desktop choose the buttons' order, it does.

It starts out like a Mac's, and gets a character of its own in step 4.

## What's there already

- A screen made of pixels, from a BIOS or UEFI. Velora draws on it without the graphics card's help, which is enough for windows but not for games.
- Unix sockets that can pass descriptors, `epoll`, ptys for a terminal window, threads, and all the processor's cores.
- Rust programs built for Linux (musl) run.

## What's missing in the kernel

- **Shared memory without a file** (`memfd_create`).

## Steps

1. **The pointer** (built): the PS/2 mouse, events for programs, and the screen for one program. `pointer` moves an arrow about. To try on the ThinkPad.
2. **Windows:** Velocity shows windows that can be moved, resized, closed and put in front, for its own test programs.
3. **A terminal in a window,** so that everything Velora runs today can be used from the desktop.
4. **The desktop itself:** a bar with a clock and the open windows, a way to start programs, a background, settings.
5. **Linux programs** made for Wayland, small ones first.
6. **Windows programs with windows:** the first `user32.dll` and `gdi32.dll`. Exceptions and `LoadLibrary` probably come before that.

## Not decided

- How it looks beyond the frame.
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
