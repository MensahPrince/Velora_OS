# epoll and eventfd

Event loops (libuv, which Neovim is built on, Python's asyncio, most servers) wait on many descriptors at once through epoll, and wake each other up through eventfd. Velora had neither, so every such program failed at its first `epoll_create1`. This branch, `feat/epoll`, adds both, written against Linux's `fs/eventpoll.c`, `fs/eventfd.c` and `fs/pipe.c` (read as reference only).

New syscalls: `epoll_create` (213), `epoll_create1` (291), `epoll_ctl` (233), `epoll_wait` (232), `epoll_pwait` (281), `epoll_pwait2` (441), `eventfd` (284) and `eventfd2` (290).

## How it was checked

`disk/epolltest.c` has 108 checks in eight parts: create, ctl, wait, edge, close, nest, eventfd and block. `epolltest NAME` runs one part. A ninth part, `epolltest tty`, has 9 more checks: it watches the terminal and waits for a typed line, so it runs only when named.

- **On Linux:** all 108 pass on this machine, four runs in a row, one of them pinned to one CPU. The tty part passes in a pty with a line typed, and is skipped without a terminal. The first run there showed three expectations of mine were wrong, and the kernel follows what Linux did:
  - `lseek` on an epoll fd or an eventfd succeeds and gives 0 (Linux's `noop_llseek`); it isn't ESPIPE.
  - An eventfd write must be exactly 8 bytes: 16 is EINVAL. A read only needs room for 8.
  - With the signal blocked by `epoll_pwait`'s mask, the wait times out with 0, and the handler runs as the call returns.
- **On the old kernel:** 106 of the 108 fail, since every call is ENOSYS.
- **On the fixed kernel:** all 108 pass, four runs, and the tty part passes with a line typed through QEMU. So do the other test programs: elftest, proctest, ttytest, polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie, hello, signaltest, vmtest and fstest. `cargo test` passes too.

## How it works

An epoll instance is an open file, a new kind in `file::Object`. It holds the interest list: each entry has a description, the descriptor number it was added with, the events asked for and the program's 64 bits of data.

Linux keeps a ready list that wakeup callbacks fill in. Velora's wakeups are channel numbers with no callbacks (`scheduler::Wait`), so `epoll_wait` works like `poll`. It gathers the wait channels of everything watched, plus the instance's own channel, which `epoll_ctl` wakes. Then it arms the wait, looks at every entry, and sleeps if nothing's ready. Gathering and arming come before the look, so nothing that happens in between is missed.

- **Level-triggered** (the default): an entry is reported whenever it's ready. A reported entry moves to the end of the list, so with a small `maxevents`, ready entries take turns, as Linux re-queues them at the tail of its ready list.
- **Edge-triggered** (EPOLLET): reported once, then again only after something new has happened. Pipes, eventfds and the terminal count how many times they've had new data and new room (`file::EventCounts`), and an entry remembers the counts it last saw. The two counts are kept apart because Linux's wakeups are filtered by event: a read wakes writers, not readers. They follow Linux's pipe rules:
  - every write counts as new data (Linux wakes readers on every write once an edge-triggered watcher has polled the pipe);
  - a read counts as new room only when it frees space in a full pipe;
  - a close counts as both.
- **One-shot** (EPOLLONESHOT): after one report the entry asks for nothing until EPOLL_CTL_MOD. EPOLL_CTL_MOD also re-checks an edge-triggered entry, as Linux's `ep_modify` does.
- **EPOLLERR and EPOLLHUP** are always added to what's asked for, as on Linux.
- **Keys:** an entry is keyed by description and descriptor number, as Linux's (file, fd), and holds the description weakly. It goes away when the last descriptor for the description is closed. If only the number it was added with is closed while a `dup` lives on, it stays, reported under its old data, and EPOLL_CTL_DEL by that number is EBADF. That's Linux's behaviour, a well-known surprise.
- **Nesting:** an epoll instance can watch another, which is readable when it has something to report. Adding one that would make a loop, or a chain of more than five, is ELOOP, by Linux's `ep_loop_check` rules. A global lock and a list of every instance stand in for Linux's `epnested_mutex` and reverse links.
- **`epoll_ctl`'s checks** come in Linux's order: EFAULT for the event, EBADF for either descriptor, EPERM for something that can't be watched (a regular file, a directory, a device file), then EINVAL (the instance itself or a `dup` of it, a non-epoll `epfd`, an unknown op, EPOLLEXCLUSIVE misuse), ELOOP, EEXIST and ENOENT.
- **`epoll_wait`** returns EINTR on a signal even under SA_RESTART, as on Linux. `maxevents` must be 1 to INT_MAX / 12. The array only has to be in user memory up front (Linux's `access_ok`). A page that isn't mapped is found when an event is written there, and if none could be written the result is EFAULT, with nothing marked reported.
- **`poll` and `select`** on an epoll fd work too: they sleep on everything it watches.

eventfd is another kind of open file, a 64-bit counter (`file::EventFd`), as Linux's `eventfd_ctx`:
- A read takes the count (or 1 with EFD_SEMAPHORE), and waits or gives EAGAIN at 0.
- A write adds to it, waiting while the sum would reach 2^64 − 1. Writing 2^64 − 1 itself is EINVAL.
- It's readable when the count isn't 0, and writable below 2^64 − 2.
- EFD_CLOEXEC and EFD_NONBLOCK work, and `fstat` shows an anonymous inode, with no file type in its mode.

## Where it differs from Linux

- `epoll_wait` looks at every watched descriptor each time, so its cost grows with the interest list rather than with what's ready. Velora allows 32 descriptors a process (`scheduler::MAX_OPEN_FILES`), which keeps lists short.
- A wait on more than 8 distinct channels (`scheduler::MAX_WAIT_CHANNELS`) checks again every 10 ms instead of sleeping until woken. `epolltest` watches 12 pipes to cover it.
- EPOLLEXCLUSIVE is accepted, and every waiter wakes as usual (Linux wakes just one). EPOLLWAKEUP is accepted and does nothing, since Velora doesn't suspend.
- Linux also limits how many wakeup paths lead to one file through nested instances (`reverse_path_check`). Velora checks only loops and depth.
- A pipe counts as full in bytes (more than 60 KiB), where Linux counts its 16 pages.

## Still missing for Neovim

epoll and eventfd were the first of the gaps found for Neovim. Still to do: Unix sockets and `socketpair`, `signalfd`/`timerfd` if libuv's build wants them, `sched_getaffinity`, `inotify`, more than 32 descriptors a process, a static musl build of Neovim itself, and room for it on the disk image.

## timerfd

`timerfd_create` (283), `timerfd_settime` (286) and `timerfd_gettime` (287): timers that are descriptors, so a program can wait for one along with everything else. `src/timerfd.rs`.

- Nothing runs when a timer is due. It's worked out from the clock when somebody looks, and `PollStatus::due` tells `poll`, `select`, `epoll_wait` and `read` until when to sleep at most.
- One that repeats wakes its program once, and again only after it was read. The times in between are counted, as on Linux.
- `TFD_TIMER_CANCEL_ON_SET` is taken but does nothing: the wall clock can't be set in Velora.

`disk/timertest.c` checks it in five parts: make, set, read, wait and share. All pass on Linux and on Velora, also six at once on four cores.
