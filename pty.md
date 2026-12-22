# ptys: more than one terminal

Velora had one terminal, the console. Programs can now make their own (pseudo-terminals, or ptys) and run other programs on them. This is branch `feat/ptys`.

```
~ # script -q /dev/null
~ # tty
/dev/pts/0
```

## What works with it

- **Neovim's `:terminal`:** a shell inside the editor, with its own size, Ctrl+C and Ctrl+Z.
- **`script`:** records a session to a file.
- **`telnetd` and `telnet`:** logging in over the network, tried from Velora to itself. Telnet isn't encrypted, so it's for trying things out only.

## What's new for programs

- `/dev/ptmx` makes a pty, and its terminal appears as `/dev/pts/N`, belonging to whoever made it.
- `/dev/tty` is now the process's own controlling terminal, whichever that is, and ENXIO if it has none. It was always the console.
- A session leader that opens a terminal without O_NOCTTY gets it as its controlling terminal. When the leader exits, the foreground job gets SIGHUP. This holds for the console too.
- `/proc/<pid>/fd` has a link for each open descriptor. The C library needs it to name a terminal, so `tty` works on the console as well.
- `/proc/<pid>/stat` gives each process's real terminal.
- **Ctrl+S and Ctrl+Q** stop and restart output, on the console too.
- A typed line can be 4095 characters long. It was 255.
- Backspace can erase a whole UTF-8 character (IUTF8).

## How it works

- `src/tty.rs` had one global terminal. It now has a `Terminal` type: one static one for the console, and one on the heap for each pty. Line editing, echo and job control are the same code for both.
- `src/pty.rs` is the connection between the two ends, and what happens when either closes.
- A terminal knows which session it controls. A process's controlling terminal is found from its session.
- `/dev/pts` isn't on the disk. It's made up when looked at, as `/proc` is.

## How it was checked

- **`ptytest`** (new): 115 checks, all passing on Linux and Velora. Linux corrected my idea of two things: what's typed before anybody opens the terminal is kept, and a read that's waiting when the other end hangs up gets EIO.
- **At the console:** `script` and Neovim's `:terminal`, with Ctrl+C in both and Ctrl+Z and `fg` in `script`.
- **Leaks:** 6,000 ptys made and closed, and 120 shells hung up on, left the free memory as it was.
- **Everything else:** all the other test programs and `cargo test` pass, and `e2fsck` found the disk sound.

## Where it falls short

- **At most 64 ptys** at once (Linux's default is 4096).
- **No packet mode** (TIOCPKT), which `rlogind` and the like use.
- **TIOCNOTTY** by a process that doesn't lead its session does nothing. On Linux that one process loses the terminal.
- **`/proc/<pid>/fd`:** opening a link works for things with a path, not for pipes and sockets. A file renamed while it's open keeps its old name there.
- **When the console's shell exits,** programs it left running keep the console. Linux cuts them off.
