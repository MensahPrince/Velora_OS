# Velocity, Velora's desktop: the plan

Windows on the screen, a pointer, and programs from Linux and Windows side by side. Nothing of it is built yet. Branch `feat/velocity`.

## How it would work

    Linux program ----------------------> Velocity -> the screen
    Windows program -> user32, gdi32 --->    ^
                                             |
                                  mouse and keyboard

- **Velocity is an ordinary program,** in Rust, not part of the kernel. If it crashes, Velora goes on, and the text screen comes back.
- **The kernel gives it three things:** the screen's pixels, the mouse and keyboard as events, and memory it can share with other programs.
- **Each program draws its own window** in shared memory. Velocity puts the windows together, and sends each its clicks and keys.
- **Programs talk to it in Wayland,** the language Linux's desktops use. Linux programs made for Wayland could then run as they are, once the rest of what they need is there. Velora's own `user32.dll` and `gdi32.dll` would speak it too, so there's one desktop for both systems. The other way, a language of our own, is less work at first, but every Linux program would then have to be adapted.

## What's there already

- A screen made of pixels, from a BIOS or UEFI. Velora draws on it without the graphics card's help, which is enough for windows but not for games.
- Unix sockets that can pass descriptors, `epoll`, ptys for a terminal window, threads, and all the processor's cores.
- Rust programs built for Linux (musl) run.

## What's missing in the kernel

- **The mouse.** The ThinkPad's touchpad and TrackPoint are on PS/2, so they come first. A mouse in a USB port needs a driver, and the hubs from `feat/usb-cores`. The HP's touchpad hasn't been looked at.
- **The screen for a program,** and handing it back to the text console, also after a crash.
- **Key presses and releases** as events. Today only characters reach programs.
- **Shared memory without a file** (`memfd_create`).

## Steps

1. **The pointer:** the PS/2 mouse, events for programs, and the screen for one program. A small test program moves an arrow about. To try on the ThinkPad.
2. **Windows:** Velocity shows windows that can be moved, resized, closed and put in front, for its own test programs.
3. **A terminal in a window,** so that everything Velora runs today can be used from the desktop.
4. **The desktop itself:** a bar with a clock and the open windows, a way to start programs, a background, settings.
5. **Linux programs** made for Wayland, small ones first.
6. **Windows programs with windows:** the first `user32.dll` and `gdi32.dll`. Exceptions and `LoadLibrary` probably come before that.

## Not decided

- How it looks.
- Whether Velora starts in the desktop or in the shell. The shell until the desktop is solid, with `velocity` to start it.
- For the Windows side: writing those DLLs or adapting Wine's (see `notes.md`).
