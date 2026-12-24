# Open files and CPU affinity

Two small gaps found on the way to Neovim:
- **Descriptors:** Velora gave each process 32 descriptors, and reported RLIMIT_NOFILE as unlimited, so C libraries that size things by it (`sysconf(_SC_OPEN_MAX)`) saw no limit at all. Neovim, libuv and a few plugins or language servers can pass 32 descriptors.
- **CPU affinity:** `sched_getaffinity`, which libuv calls to size its thread pool, was ENOSYS.

This branch, `feat/fds-affinity`, fixes both. It was written against Linux's `fs/file.c`, `fs/fcntl.c`, `fs/select.c`, `kernel/sys.c` and `kernel/sched/syscalls.c`, read as reference only.

New syscalls: `setrlimit` (160), `sched_setaffinity` (203) and `sched_getaffinity` (204). `getrlimit` (97) and `prlimit64` (302) now work for real.

## How it was checked

`disk/fdtest.c` has 93 checks in five parts: limits, emfile, many, share and affinity. `fdtest NAME` runs one part. It expects to start with Linux's default limit (1024 soft, 4096 hard). Run it by its full path (`/fdtest`), since it runs itself again to check `execve`.

- **On Linux:** all 93 pass, four runs, one pinned to one CPU. They ran under `prlimit --nofile=1024:4096`, since this machine's limits are raised by systemd. Without that, the three checks of the default fail, as they should. The first run had one mistake in the test itself (a byte left in a pipe), which was fixed.
- **On the old kernel:** limits, share and affinity fail 50 of their 53 checks. emfile and many don't finish within 60 seconds. Their output only comes back when the program ends, so where they stop wasn't seen.
- **On the fixed kernel:** all 93 pass, three full runs plus one run of each part. So do all 21 other test programs, sockettest included, and `cargo test`.

## How it works

- **One table per process.** Each thread used to hold its own copy of the table, and every change was copied to the others. Now the threads share one table, as Linux's `files_struct`, and `fork` copies it. A thread that exits lets go of it; the descriptors close when the last thread does.
- **It grows as Linux's does.** It starts at 64 slots and grows in powers of two of 128-slot blocks (`alloc_fdtable`). A `fork` child's copy is sized to the highest descriptor open (`dup_fd`). `select` reads no further than the table goes, and ignores bits past it, as Linux does.
- **RLIMIT_NOFILE is real.**
  - It starts at 1024 soft and 4096 hard, inherited by `fork`, kept by `execve`, and shared by a process's threads.
  - A new descriptor must be below the soft limit, else EMFILE. That covers `open`, `dup`, `pipe`, `socket`, `socketpair`, `accept`, `epoll_create`, `eventfd` and descriptors received by `recvmsg`.
  - `dup2`/`dup3` to the limit or past it is EBADF, and `F_DUPFD` from there is EINVAL.
  - `poll` takes at most that many entries (EINVAL).
  - Lowering the limit leaves descriptors past it open.
- **`getrlimit`, `setrlimit` and `prlimit64`** follow Linux's `do_prlimit`:
  - The new value is read first (EFAULT), then the process is found (ESRCH).
  - A resource number of 16 or more is EINVAL, and so is soft above hard.
  - RLIMIT_NOFILE's hard limit can't pass `nr_open` (2^20, EPERM).
  - `prlimit64` works on other processes too.
  - Only root can raise a hard limit (since `users.md`; before, everybody was root).
- **Affinity.** Velora ran on one CPU then, so the mask was CPU 0, 8 bytes. (It's real since `cores.md`.)
  - `sched_getaffinity` checks the length (EINVAL for one too small or not a multiple of 8) and the pid or thread id (ESRCH), and returns the bytes it wrote.
  - `sched_setaffinity` reads the mask first (EFAULT), zero-filling a short one, then checks the pid. It's EINVAL unless the mask names CPU 0, and changes nothing.

## Where it differs from Linux

- `select` reads at most 1024 descriptors (FD_SETSIZE). Linux reads as far as the table goes, which a raised limit can take further.
- A table the heap can't grow to gives EMFILE (or EBADF from `dup2`), where Linux gives ENOMEM.
- Resource limits other than RLIMIT_NOFILE are still reported as unlimited (the stack as 8 MiB), and setting them changes nothing.
- A thread made without CLONE_FILES still shares its process's table.

## Still missing for Neovim

Next is to build Neovim itself, statically with musl, put it on a bigger disk image, and run it to see what's still missing. Possibly `timerfd`/`signalfd`, `inotify`, and more terminal ioctls.
