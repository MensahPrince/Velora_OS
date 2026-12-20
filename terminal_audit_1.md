# Terminal audit 1

The first audit's terminal reviewer compared Velora's terminal, pipes and job control with Linux's (`drivers/tty/n_tty.c`, `drivers/tty/tty_jobctrl.c`, `fs/pipe.c`, `fs/select.c`, `fs/ioctl.c`, `fs/file.c`). It found no memory-safety bug, and made 10 findings about behaviour that differs from Linux. Three were fixed in an earlier round (`crashes_audit_1.md`, list item 1): `ppoll` ignored its signal mask, `select` and `pselect6` were missing, and a `ppoll` timeout overflow could panic the kernel.

This file covers the other seven, all fixed on branch `fix/terminal`. The numbers are the reviewer's. The same branch adds console scrollback (Shift+PageUp and Shift+PageDown), which isn't an audit finding, and fixes `kill` on a zombie, which testing turned up.

## How it was checked

`disk/ttytest.c` has 44 checks in five parts: pipe, poll, ioctl, dup3 and tty. `ttytest NAME` runs one part. The tty part needs the terminal as standard input, in the foreground, and is skipped otherwise. Velora has no `alarm` yet, so where a call might wait for ever on a kernel that gets it wrong, a child process sends the SIGALRM that interrupts it. Ctrl+D needs typed input, so it's checked by unit tests in `src/tty.rs` and by hand.

- **On Linux:** all 44 pass on this machine: run in a pty several times, once pinned to one CPU, and once without a terminal (the tty part skipped).
- **On the old kernel:** 24 of the 31 checks outside the tty part fail: 8 in pipe, 5 in poll, 8 in ioctl and 3 in dup3. In the tty part, the first check, `tcsetpgrp(0, -1)`, succeeds and makes nobody the foreground group. The test is then a background job, and its next terminal call stops it with SIGTTOU.
- **On the fixed kernel:** all 44 pass, three runs in a row. So do the other test programs: proctest (with its new zombie part), polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie, hello, signaltest, vmtest and fstest. `cargo test` passes too, with four new terminal unit tests.
- **In the shell:** Ctrl+Z stops `cat` (`jobs` then shows it Stopped), `fg` brings it back, Ctrl+C ends it, Ctrl+D on an empty line ends `cat` and then the shell, and pipelines work. With `abc`, Ctrl+D, `def`, Ctrl+D typed ahead while `sleep` runs, one `dd count=1` read gets 3 bytes, `abc`, and the shell then reads `def`. On the old kernel that read got 62 bytes: both pieces and the command line typed after them.

## Ctrl+Z (from the processes round)

The processes round found that Ctrl+Z didn't stop a foreground `sleep`. That turned out to be right. This BusyBox runs `sleep` inside the shell itself (a "NOFORK" applet), so Ctrl+Z reaches only the shell, which ignores it. The same BusyBox does the same on Linux, checked in a pty. A command the shell forks, `cat` or `/bin/sleep`, stops on Ctrl+Z on Velora as on Linux.

## 4. No PIPE_BUF atomicity, and 4 KiB pipes

- **Before:** a pipe held 4096 bytes, and a write put in whatever fit, then waited for room for the rest. Two writers sending records could have them interleaved mid-record. A program that wrote 8 KiB into its own pipe before reading it waited for ever. With O_NONBLOCK, a write got a partial count where Linux gives EAGAIN.
- **Now** (`src/file.rs`): a pipe holds 64 KiB, Linux's default (`PIPE_CAPACITY`). A write of up to 4096 bytes (`PIPE_BUF`) goes in whole or not at all. Without room for all of it, it waits, or returns EAGAIN with O_NONBLOCK, and writes nothing. A longer write puts in what fits, as on Linux. The buffer grows as bytes arrive and gives its memory back once drained, so an idle pipe holds little, as Linux allocates a pipe's pages as needed.
- Linux counts room in pages, so a page that was only partly read still takes up its slot. Velora counts bytes. A program can see the difference only by filling a pipe exactly and then writing into the bytes a reader freed. `ttytest` checks only what holds either way.

## 5. poll's revents for pipes

- **Before:** a write end with no readers reported POLLHUP, where Linux reports POLLERR. An empty read end with no writers reported POLLIN and POLLHUP, where Linux reports only POLLHUP. A list of more than 64 entries was EINVAL.
- **Now** (`file::poll_status`, `process::revents_of`), as Linux's `pipe_poll` and `do_pollfd`:
  - A read end is POLLIN only with data in it, and POLLHUP once its writers have gone.
  - A write end is POLLOUT while there's room, and POLLERR once its readers have gone.
  - POLLERR, POLLHUP and POLLNVAL are reported whether or not they were asked for. POLLRDNORM and POLLWRNORM come with POLLIN and POLLOUT when asked for.
  - `poll` reads the program's array 64 entries at a time each pass, and writes back only each entry's revents, so a list can be as long as Linux allows. That's RLIMIT_NOFILE, which Velora reports as unlimited, so the limit is `fs.nr_open`'s default of 1048576. `nfds` is read as an unsigned int.
  - `select` gets the same revents, so a write end with no readers is now in the write set through POLLERR, as on Linux.

## 6. TIOCSPGRP's checks

- **Before:** any value was taken. `tcsetpgrp(0, 9999)` sent Ctrl+C to nobody, and `tcsetpgrp(0, 0)` turned job control off.
- **Now** (`linux_ioctl`), as Linux's `tiocspgrp`:

  | Case | Error |
  |---|---|
  | the caller is in an orphaned background group | ENOTTY |
  | a negative group | EINVAL |
  | the terminal isn't the caller's session's | ENOTTY |
  | no process is in the group | ESRCH |
  | the group is in another session | EPERM |

  A background caller still stops with SIGTTOU first, as before.
- **The controlling terminal:** for the third check, the terminal now records the session it belongs to (`tty::session`). A program Velora's `spawn` starts, the shell among them, is a session leader, and gets the terminal with its group in the foreground (`tty::give_to_session`). That's what a session leader opening a terminal gets on Linux.
- **TIOCSCTTY**, which did nothing, now follows Linux's `tiocsctty`. It's EPERM unless the caller is a session leader, and EPERM while the terminal is another session's that still has processes, unless the argument is 1 (root may take it). Otherwise the terminal becomes the caller's.

## 7. FIONBIO did nothing, and FIONREAD failed on pipes

- **Before:** every ioctl on something other than the console was ENOTTY. On the console, FIONBIO returned 0 and changed nothing, so `ioctl(fd, FIONBIO, &one); read(fd, ...)` waited for ever. FIONREAD gave 1 or 0 for "something to read", not a count. F_GETPIPE_SZ was EINVAL.
- **Now** (`linux_ioctl`, `linux_fcntl`), as Linux's `do_vfs_ioctl` handles them before any driver:
  - FIONBIO sets or clears O_NONBLOCK on any descriptor.
  - FIOCLEX and FIONCLEX set and clear close-on-exec.
  - FIONREAD gives the bytes in a pipe (either end), the bytes ready on the terminal (not counting Ctrl+D's marks), and what's left after the position in a regular file. It's ENOTTY for a directory, `/dev/null` and `/dev/zero`.
  - F_GETPIPE_SZ gives 65536 for a pipe, and EBADF for anything else, as Linux's `pipe_fcntl`.

## 8. VTIME was ignored

- **Before:** with VMIN 0 and VTIME above 0, a read returned 0 at once, so a "wait up to a second" read became a busy loop. With VMIN above 0, the timer between bytes never ran.
- **Now** (`tty::read`, `linux::read_console`), as termios(3) and `n_tty_read` have it, with VTIME in tenths of a second:
  - VMIN 0, VTIME 0: whatever is ready, or 0 at once.
  - VMIN 0, VTIME above 0: whatever is ready, or wait up to VTIME from when the read began for a byte, then 0.
  - VMIN above 0, VTIME 0: wait until VMIN bytes are ready, or as many as fit.
  - VMIN above 0, VTIME above 0: wait for ever for the first byte. After that, return once VMIN bytes are in, or once VTIME passes with no new byte, timed from the last byte's arrival or the read's start, whichever is later.
  - With O_NONBLOCK, a raw read returns what's ready rather than wait for more, or EAGAIN if nothing is. With VMIN 0 and VTIME 0 that's 0, not EAGAIN, as on Linux.
  - `read` on the terminal now has a loop of its own (`read_console`). It re-arms its wait when the deadline moves, because a byte arriving restarts the timer.

## 9. Ctrl+D wasn't a line delimiter

- **Before:** Ctrl+D in the middle of a line handed over the bytes, but the next line could join them in the same read: `abc`, Ctrl+D, `def`, Enter could come back as one read. End of file was a single flag, so it could arrive after later lines, and two Ctrl+Ds in a row counted as one. When the 1 KiB buffer was full, bytes were dropped, newlines included, so two lines could run together.
- **Now** (`src/tty.rs`): each Ctrl+D is a mark of its own in the ready buffer (`EOF_MARK`), as Linux keeps each as a delimiter. A canonical read stops at a newline, which it returns, or at a mark, which it doesn't. A read that meets a mark with nothing before it returns 0. The buffer holds 4096 entries, Linux's N_TTY_BUF_SIZE. Typing stops being taken while there would be no room left for the line's end, so a line that doesn't fit loses its tail, never its newline. Leaving canonical mode drops the marks.

## 10. dup3 ignored unknown flags

- **Before:** any flag other than O_CLOEXEC was ignored.
- **Now** (`process::dup2`): anything but O_CLOEXEC is EINVAL, and nothing is installed, as Linux's `ksys_dup3`.

## Found while testing: kill on a zombie

- **Before:** `kill` on a child that had exited but hadn't been waited for gave ESRCH, and so did `kill` on its group. Linux keeps a zombie's pid until it's waited for, so `kill` finds it, succeeds, and does nothing to it. `kill(-group, 0)` also succeeded for any group, whether or not one existed.
- **Now** (`process::kill`, `scheduler::zombie_exists`): an exit record not yet collected counts, for its pid and for its group. `kill(-group, 0)` is ESRCH when no process is in the group, and `kill(INT_MIN, ...)` is ESRCH, as on Linux. Checked by `proctest zombie`, 6 checks, all passing on Linux. 4 of them fail on the old kernel.

## Console scrollback

This isn't an audit finding: it was asked for in this round. The last 1000 lines that scroll off the top of the screen are kept. Shift+PageUp and Shift+PageDown move through them half a screen at a time, as on the Linux console, and the program reading the terminal doesn't see those keys. Any other key, or new output, goes back to the live screen. Lines that a scrolling region moves (`vi`, `less`) aren't kept, and `clear` (`ESC[3J`) forgets them (`src/vga_buffer.rs`, `vga_buffer::test_scrollback`).

The lines are kept in frames from the frame allocator, reached through the mapping of all physical memory. Output is written under whatever page table is active, a program's included, and those don't map the kernel heap. A first version kept them in a 160 KB static. That pushed the kernel image past 0x400000, where BusyBox is linked, and BusyBox then failed to load.

## Not covered

- Velora has no `alarm`, `setitimer` or `timer_create` yet.
- F_SETPIPE_SZ is EINVAL: a pipe's size is fixed at 64 KiB.
- `setsid` still doesn't detach the caller from the terminal, and a session leader's exit doesn't hang the terminal up. The checks above go by the session the terminal records, which comes to the same thing for the cases tested. TIOCNOTTY returns 0 and does nothing.
- TIOCGPGRP doesn't check that the terminal is the caller's. When no foreground group has been set, it still gives the caller's own group.
