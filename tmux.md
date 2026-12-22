# tmux: several terminals in one, that stay when you leave

tmux 3.8a runs on Velora, at the console and over ssh. This is branch `feat/tmux`.

## Trying it

`scripts/build-tmux.sh` builds it, with the two libraries it needs (libevent 2.1.13 and ncurses 6.6). Then, in Velora:

```
~ # tmux
```

Every command starts with Ctrl+B, let go, then a key:

| Key | What it does |
|---|---|
| `%` and `"` | split the window: side by side, and one above the other |
| arrow keys | go to another pane |
| `c`, `n`, `p` | new window, next, previous |
| `[` | scroll back (Page Up, arrows; `q` to stop) |
| `d` | leave it running and go back to the shell |

`tmux attach` comes back to it. Over ssh, what's running survives the connection dropping:

```
$ ssh -t -p 2222 velora@localhost tmux new -A -s work
```

## Bugs it found

- **`writev` could repeat itself forever.** It writes several buffers in one go. If the first went out and then the terminal or pipe was full, it said "try again" when it should have said how much was written, so the program sent the first part again, and again. Neovim froze this way when its window was resized. `writev` now says how much was written, and one of up to 4096 bytes goes into a pipe whole or not at all.
- **A newline always went back to the left edge of the console.** That's a setting of the terminal (ONLCR), and tmux turns it off, so text meant for the right-hand pane landed on the left.

## What's new

- **`flock`**, which tmux uses so that two of them don't both start a server.
- **Line drawing on the console:** the character set programs draw boxes with when they don't use UTF-8 (`ESC ( 0`, SO and SI).
- **`LANG=C.UTF-8`** is set at the console and for ssh logins, so tmux shows more than English.
- **`/usr/share/terminfo`** describes the terminals tmux may meet: Velora's console, xterm, kitty, Alacritty, foot and a few more.

## How it was checked

- **`fstest flock`** (17 checks) and **`ttytest writev`** (10 checks), both new, pass on Linux and Velora.
- **At the console:** panes, windows, Neovim in a pane, scrolling back, leaving and coming back.
- **Over ssh from a PC, as kitty:** the same, with the window resized, the connection cut while Neovim was open, attaching again, two terminals on one session, and 20,000 lines of output.
- **Neovim** resized at four moments while it started and ran.
- **13 windows at once,** and 21 tmux servers started and killed left the free memory as it was.
- **Everything else:** all the other test programs and `cargo test` pass, and `e2fsck` found the disk sound.

## Where it falls short

- **About 240 panes** at most: Velora runs up to 256 threads in all, its own included. (It was 32 when this was written; see `locks.md`.)
- **Colours at the console** were brought down to VGA's 16 when this was written; since `framebuffer.md` they aren't. There's no mouse there. Over ssh, both are up to your own terminal.
- **A terminal it has no description of** is refused ("missing or unsuitable terminal"). Setting `TERM=xterm-256color` gets past that; more can be added to the list in `scripts/build-tmux.sh`.
