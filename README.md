# Velora OS

A bare-metal x86-64 operating system kernel implemented in Rust, developed as an independent systems-programming study. The project originated as an implementation of Philipp Oppermann's *[Writing an OS in Rust](https://os.phil-opp.com/)* series and has since been extended substantially beyond that series' scope to include preemptive multitasking, ring-3 execution with genuine address-space isolation, a register-based system-call interface, an ELF64 loader, and disk I/O.

## Abstract

Velora OS is a `no_std`, `no_main` freestanding kernel targeting x86-64 in BIOS long mode. It implements, from first principles, the core subsystems of a conventional monolithic kernel: physical and virtual memory management, interrupt and exception handling, a preemptive round-robin scheduler, cooperative asynchronous task execution, a minimal process model with hardware-enforced memory isolation, a system-call ABI, a loader for a constrained subset of the ELF64 executable format, and a FAT filesystem (read and write, with subdirectories and long filenames) on an actual disk. Every subsystem is implemented without external kernel frameworks; hardware interfacing (paging structures, the GDT/IDT/TSS, the PIC, and the legacy ATA interface) is programmed directly against the relevant Intel/AMD and device specifications.

## Motivation

The project exists to develop a rigorous, from-scratch understanding of the mechanisms an operating system kernel depends on: how a CPU transitions between privilege levels, how virtual memory is constructed and isolated between execution contexts, how preemption is implemented at the instruction level, and how these mechanisms compose into something resembling a real kernel. Bugs encountered during development — several of which manifested only under specific timing or address conditions in QEMU — are treated as primary material for that understanding rather than incidental noise; where instructive, their root causes and fixes are documented in the source itself.

## System Architecture

### Boot and Memory Management

- The kernel is loaded by the [`bootloader`](https://crates.io/crates/bootloader) crate (BIOS boot path), which establishes 64-bit long mode and maps all physical memory at a fixed offset before transferring control to `_start`.
- Virtual memory is managed through a 4-level paging hierarchy accessed via the `x86_64` crate's `OffsetPageTable` abstraction, addressing physical frames through that bootloader-provided offset.
- A fixed-size heap (`linked_list_allocator`) backs all dynamic allocation (`alloc::boxed::Box`, `Vec`, `Rc`, and the kernel's own internal data structures).
- **Isolated address spaces.** `memory::new_address_space` constructs an independent top-level (L4) page table for a process, sharing only the kernel code/data region and the physical-memory offset window with the kernel's own table. No other mapping is inherited, so a process's memory is genuinely unreachable from any other address space, including the kernel's default one — verified directly by querying the kernel's own page tables for a process's memory and confirming no translation exists.

### Interrupts and Exceptions

- A hand-populated Interrupt Descriptor Table handles CPU exceptions (breakpoint, double fault, page fault, general protection fault, divide error, invalid opcode, and the other faults a program can trigger) and all sixteen legacy PIC interrupt lines, preventing an unhandled hardware interrupt from escalating into an unrecoverable triple fault.
- A fault raised by a ring-3 program (the saved code segment's privilege level is 3) kills only that process, through the same `scheduler::kill_current_thread` path as a bad syscall pointer, and prints the fault, its address where there is one, and the faulting `rip`. The shell gets its prompt back. A fault in the kernel itself still panics with the full interrupt frame. `FAULT.ELF` on the filesystem disk triggers each kind on demand: `FAULT.ELF p` (page fault), `u` (invalid opcode), `g` (general protection fault), `d` (divide error).
- The Task State Segment provides a dedicated stack for double-fault handling (via the Interrupt Stack Table) and the privilege-transition stack (`RSP0`) used whenever a ring-3-to-ring-0 transition occurs.

### Concurrency

- **Preemptive scheduling.** A round-robin scheduler switches between kernel threads on every timer interrupt, which is set to 250 Hz (PIT channel 0) so a waiting program sees its input within a few milliseconds. The boot thread doubles as the idle loop: it halts the CPU only when every other thread is waiting, and otherwise gives up its turn. Context switches are implemented as a hand-written, register-preserving routine (`scheduler::context::switch_to`) that also performs the CR3 (address-space) switch as an atomic part of the same operation — necessary because no intervening memory access is safe between changing the active page table and changing the stack pointer.
- **Waiting.** A process that has to wait (for keyboard input, a pipe, a child to exit, a signal or a timeout) sleeps off the ready queue until something wakes it, in the style of Unix's sleep/wakeup. Each thread records up to eight *channels* (opaque keys: a pipe's buffer address, the terminal, "a child of P exited", "P exited") and an optional deadline, all inline in the scheduler's static thread table, since a wakeup can come from an interrupt handler running under any address space. Pipes wake their channel on every read, write and close, the keyboard on every key, exiting wakes the parent and anyone waiting on that pid, the timer interrupt wakes expired deadlines, and a signal always wakes its target. `scheduler::Wait` arms the wait *before* the caller checks whether it can go on and re-arms it after each wakeup, so a wakeup that lands mid-check isn't lost: `sleep` then returns at once. A thread preempted while armed stays on the ready queue, because it might hold a lock its waker needs; only its own `sleep` takes it off. The boot thread never sleeps, so a sleeping thread always has something to switch to, and it halts the CPU when the ready queue is empty. `poll` on more distinct pipes than a thread can watch falls back to checking every 10 ms.
- **Cooperative tasks.** An async/await executor (`task::executor`), driven by `core::task::Waker`, runs as the workload of a single scheduled thread, providing non-blocking I/O multiplexing (e.g. the keyboard input task) without busy-polling.
- Data structures reachable from interrupt context (the scheduler's ready queue, the keyboard input queue) are deliberately implemented as fixed-capacity, statically allocated ring buffers rather than heap-backed collections: an interrupt can be delivered while an isolated process's address space is active, and such an address space does not map the kernel heap.

### Privilege Isolation and System Calls

- The kernel constructs ring-3 (user-mode) GDT segments and transitions execution to CPL 3 via a manually constructed `IRETQ` frame.
- A register-based system-call ABI is exposed through a software interrupt (`int 0x80`), serviced by a hand-written entry stub that preserves the full general-purpose register set. This is necessary because the `x86-interrupt` calling convention cannot expose arbitrary registers to handler code: the compiler's generated prologue relocates them before user code runs. Eight calls are currently implemented: `write(fd, buf, len)`, `read(fd, buf, len)`, `exit()`, `open(path, path_len)`, `close(fd)`, `spawn(path, path_len)`, `wait(pid)`, and `set_echo(enabled)`. `set_echo` turns off the kernel's own screen echo of typed keys (like clearing termios `ECHO`) so a program can draw its input line itself; it's one global switch for the single console. `open` looks a file up by path through `fs::read_file` and buffers its full contents (this filesystem driver has no partial/streaming read of its own) in a per-thread file-descriptor table — capped at a small, fixed number of slots per thread, and reachable only by the thread that opened it — so an isolated process can't see or exhaust another's open files, the same isolation this kernel already enforces for memory; `read` on a returned fd slices out of that buffer, and any files still open at exit are freed automatically alongside the rest of that thread's own state.
- `spawn` is what lets a *running* ring-3 program launch another one by path — every process before it was spawned directly by kernel boot code (`main.rs` calling `elf::load`/`scheduler::spawn_isolated` itself), never by another running program. It loads the named file through `fs::read_file` and `elf::load` and starts it as a new isolated thread (`scheduler::spawn_user`), returning a `Pid` a caller can pass to `wait` to block until that thread exits (the caller sleeps until that thread's exit wakes it; see *Waiting* above). Not real `fork()`: it never duplicates the calling process's own memory the way a true fork would, only ever loading and running a *different* program from a path — closer to `posix_spawn`, and deliberately so, since a shell needs to launch other programs rather than clone itself, and true `fork` would additionally need copy-on-write address-space duplication this kernel has no machinery for at all. `elf::load` itself had to be hardened alongside this: it used to `panic!` on a malformed file, an accepted shortcut while the only ELF binaries it ever parsed were ones this kernel (or its own build scripts) built; `spawn` can now hand it an arbitrary file a ring-3 program named by path, so every parsing failure — truncated file, out-of-range program header, an offset/size that would overflow — returns `None` instead, freeing whatever partial address space had already been built rather than leaking it.
- Every syscall argument that's actually a pointer into the caller's own address space is validated before use (`syscall::copy_from_user`/`copy_to_user`), rather than trusted outright: each walks the calling thread's own page table — the right one to check, since `int 0x80` never switches CR3 — confirming every page the argument's range touches is really mapped and accessible from CPL 3 (and, for a write destination, actually writable) at *every* level of the walk, not just the leaf, matching how the CPU itself evaluates access permissions. Before this, a bad pointer from a ring-3 program would page-fault straight into a kernel panic, one process's mistake taking the whole kernel down with it. Now it kills just the offending thread (`scheduler::kill_current_thread`, reusing the same reclamation path as a voluntary `exit()`) and the kernel keeps running — proven by a ring-3 demo that deliberately calls `write` with an unmapped address and confirms the kernel survives it (off by default with the other screen-printing boot demos; see `RUN_RING3_BOOT_DEMOS` in `main.rs`).

### Linux System-Call Interface

- Statically linked Linux x86-64 programs run unmodified. `src/linux.rs` implements Linux's `syscall`-instruction interface (STAR/LSTAR/SFMASK, a naked entry stub that switches to the thread's kernel stack, saves every register Linux preserves, and returns with `sysretq`). Syscalls run with interrupts enabled, as on Linux, so a long one (`execve` reading BusyBox off the disk) can be preempted and doesn't make the keyboard drop keys. That means a thread can be switched out mid-syscall, so the scheduler saves each thread's live page table and resumes it under that one (it might be the kernel's), and the timer interrupt never frees memory, since the interrupted syscall might hold the heap's lock. A thread that has exited is freed on the next voluntary switch, or by the idle loop using Linux's syscall numbers and register convention. It sits beside Velora's own `int 0x80` interface; the instruction a program uses decides which one it gets, so Velora's own programs are unaffected.
- Implemented so far:
  - **I/O:** `read` and `write` (blocking on pipes and the terminal, interrupted by signals), `pread64`, `writev`, `sendfile`, `poll`/`ppoll`.
  - **Descriptors** (`src/file.rs`): each process has a table of 32 descriptors pointing at shared open-file descriptions (the console, a file, a directory or a pipe end), so `fork` and `dup` share file positions as on Linux. `pipe`/`pipe2`, `dup`/`dup2`/`dup3`, `fcntl` (`F_DUPFD`, close-on-exec, `O_NONBLOCK`/`O_APPEND`), and `/dev/tty`, `/dev/console`, `/dev/null` and `/dev/zero`.
  - **Files and directories:** `open`/`openat` (create, truncate, append), `close`, `lseek`, `fsync`, `truncate`/`ftruncate`, `readv`, `getdents64`, `stat`/`lstat`/`fstat`/`newfstatat`, `access`/`faccessat`, `mkdir`/`mkdirat`, `rmdir`, `unlink`/`unlinkat`, `rename`/`renameat`/`renameat2` (FAT matches names regardless of case and accepts a long name's 8.3 alias, so paths are compared by their canonical short-name spelling: renaming a file to another name for itself does nothing, as on Linux, except that a change of case only, `mv notes NOTES`, is made; a directory can't move inside itself), `chdir`/`getcwd`, `statfs`/`fstatfs` (for `df`), and `utimensat` (accepted; FAT times aren't kept). Each process has its own current directory.
  - **`/proc`** (`src/procfs.rs`): files generated when they're opened, in the formats proc(5) documents, so `ps`, `top`, `free`, `df`, `uptime`, `pidof` and `kill` by name work. A directory per process (`stat`, `status`, `statm`, `cmdline`, `comm`) and `/proc/self`; system-wide `meminfo`, `stat` (CPU time as user/system/idle, context switches, processes started), `uptime`, `loadavg` (1/5/15-minute averages, updated every 5 s), `mounts`, `cpuinfo` (from CPUID) and `version`. CPU time is measured with the TSC at every switch, and time a process spends waiting counts as idle.
  - **Processes** (`src/process.rs`): `fork`, `vfork` and `clone` (copy-on-write, below; no threads), `execve` (with `#!` scripts), `wait4`, `exit`, `getppid`, process groups and sessions (`setpgid`, `getpgid`, `setsid`, ...).
  - **Copy-on-write `fork`** (`memory::fork_address_space`): the child maps the parent's physical pages instead of copies of them. Writable pages become read-only in both and are marked copy-on-write (a spare page-table bit), and a per-frame count says how many address spaces share each one. The first write to such a page, by either process, faults; the handler (`memory::resolve_copy_on_write`) gives the writer its own copy, or, if nobody else shares the frame any more, just makes it writable again. Freeing a frame only drops a reference until the last one goes, which covers exit, `execve`, `munmap` and `brk` alike. The kernel writing into a program's memory (`read` filling a buffer) copies the page first while validating the pointer, and `CR0.WP` makes even an unchecked kernel write fault rather than land in a shared page. The counts live in a 1 MiB static table, one byte per frame up to 4 GiB, because the fault handler runs under the program's page table, which doesn't map the heap; a frame above that is copied as before. Pages nobody writes, like program code, stay shared for good. 200 forks of the shell take 0.57 s instead of 3.1 s with full copies.
  - **Signals** (`src/signal.rs`): `rt_sigaction`, `rt_sigprocmask`, `rt_sigsuspend` (how a shell's `wait` sleeps until SIGCHLD), `kill`/`tkill`/`tgkill`, and delivery to handlers through a frame on the user stack and `rt_sigreturn`. Default actions end or stop the process; SIGCHLD goes to the parent on exit; SIGPIPE on writing to a pipe nobody reads.
  - **Job control:** a stop signal's default action (SIGTSTP from Ctrl+Z, SIGSTOP, SIGTTIN, SIGTTOU) stops the process until SIGCONT. It stops on the way back from a syscall, inside a blocking one (where it carries on waiting once continued, rather than failing with EINTR), or from the timer interrupt if it's looping without syscalls. Its parent gets SIGCHLD (unless it set `SA_NOCLDSTOP`) and `wait4` reports the stop with `WUNTRACED` and the resumption with `WCONTINUED`. Sending SIGCONT resumes a stopped process at once and discards pending stops, a stop discards a pending SIGCONT, and SIGKILL ends a stop so the process can die; other signals wait until it's continued. `/proc` shows a stopped process as `T`. BusyBox's `jobs`, `fg`, `bg` and `kill -STOP`/`-CONT` work. (BusyBox's `sleep` is a shell builtin, so Ctrl+Z on it reaches only the shell, which ignores it, as on Linux; `busybox sleep` stops.)
  - **Background jobs at the terminal:** a process outside the terminal's foreground group that reads from it is sent SIGTTIN, and one that changes its settings (`TCSETS`, `TCFLSH`, `TIOCSPGRP`), or writes while `TOSTOP` is set, is sent SIGTTOU. The signal goes to its whole group and stops it until `fg`, when the call goes ahead (`cat &` shows `Stopped (tty input)`). As on Linux, a read with SIGTTIN ignored or blocked fails with EIO, while a write or settings change with SIGTTOU ignored or blocked just goes ahead. `sendfile` from the terminal fails with EINVAL, so callers fall back to `read` and get these checks. A process group is orphaned when no member's parent is in another group of the same session, so no shell is left to continue it. There, terminal access gets EIO and only SIGSTOP stops (SIGTSTP, SIGTTIN and SIGTTOU are dropped). When an exit orphans a group with a stopped member, the group gets SIGHUP then SIGCONT. (After `vi &` and `fg`, `vi` restores the raw mode `ash` had the terminal in at its prompt, since that's what it saw at startup, and `ash` doesn't reset it. Real Linux with BusyBox `ash` does the same. `stty sane` fixes it.)
  - **Terminal** (`src/tty.rs`): termios (`TCGETS`/`TCSETS`); canonical mode with echo (control characters as `^X`) and line editing (Backspace, Ctrl+W, Ctrl+U, Ctrl+V for a literal key, Ctrl+R to reprint, tabs erased to the right column); raw mode honouring `VMIN`, for line editors; Ctrl+C, Ctrl+\ and Ctrl+Z signalling the foreground process group (`TIOCSPGRP`) and discarding unread input; Ctrl+D for end of input; `TIOCGWINSZ`. The keyboard sends what the Linux console sends: DEL for Backspace, a carriage return for Enter (turned into a newline by `ICRNL`), `ESC[3~` for Delete and `ESC[[A` to `ESC[[E` for F1-F5. The behaviour was checked against Linux's `drivers/tty/n_tty.c` and `drivers/tty/vt/defkeymap.map`; the code is Velora's own.
  - **Memory:** `brk`, anonymous `mmap`/`munmap`, `mprotect` (accepted, nothing to change yet).
  - **System:** `arch_prctl` (FS base, for thread-local storage), `getpid`/`gettid`/`set_tid_address`, `getuid` and friends (everything runs as root), `uname`, `sysinfo`, `prctl` (process name), `getrlimit`/`prlimit64`.
  - **Time** (`src/time.rs`): `clock_gettime`, `gettimeofday`, `nanosleep`/`clock_nanosleep`. The date comes from the CMOS real-time clock at boot, and time is counted with the TSC, calibrated against the PIT.
  - Anything else returns `-ENOSYS` and is logged to serial, which shows what the next program needs.
- **BusyBox.** `scripts/build-busybox.sh` downloads BusyBox 1.36.1 (checksum-verified), builds it statically with `musl-gcc`, and puts it at `disk/busybox`; `build.rs` then copies it onto `fs.img`. When it's there, Velora boots into BusyBox's `sh`: pipelines, redirection, `$?`, loops, scripts, background jobs (`&`, `jobs`, `wait`, Ctrl+Z, `fg`, `bg`), `trap`, Ctrl+C, and line editing with history all work, and applets run by name (`ls`, `cp`, `grep`, `sed`, `awk`, ...) because BusyBox is built to re-execute itself from `/busybox`. Full-screen programs work too: `vi` (editing and saving files), `less` and `top`. A kernel thread plays init, starting a new shell whenever the last one exits.
- **The screen as a terminal** (`src/vga_buffer.rs`). The VGA text writer handles the VT100 escape sequences the Linux console does (console_codes(4)): moving and positioning the cursor anywhere on the 80x25 screen, erasing parts of lines and the screen, inserting and deleting characters and lines, scrolling regions, colours and reverse video, saving and restoring the cursor, showing and hiding it, and answering "where is the cursor?" (`ESC[6n`) on the terminal's input.
- Supporting changes: the ELF loader handles segments that aren't page-aligned and that share a page, and builds the Linux initial stack (argc, argv, envp, and the auxiliary vector including `AT_PHDR` and `AT_RANDOM`); SSE is enabled, and each thread's x87/SSE state (`fxsave`/`fxrstor`) and FS base are saved and restored on every switch; each process gets private copies of the page tables covering low memory, so programs can load at the usual `0x400000` without writing into the kernel's shared tables; the GDT is ordered as `syscall`/`sysret` require.
- `build.rs` compiles the C programs in `disk/` (`hello.c`, `memtest.c`, `filetest.c`) with `musl-gcc`, statically linked against musl libc with musl's own headers. `hello` prints its argv and reads a file with `fopen`/`fgets`; `memtest` allocates, verifies and frees memory through musl's `malloc` (both `brk` and `mmap` paths) and prints floating-point results. `filetest` exercises the file syscalls (create, write, seek, stat, readdir, rename, unlink, mkdir/rmdir, chdir/getcwd) plus `uname` and the RTC-backed clock, and prints `filetest: OK` when every check passes.
- Interface only: no Linux source code is used. The numbers and behaviors follow the documented ABI.

### Process Loading and Lifecycle

- `elf::load` parses the ELF64 file and program-header tables of a static, non-relocatable executable, maps its `PT_LOAD` segments into a freshly constructed isolated address space with permissions derived from `p_flags`, zero-fills the BSS region, and allocates a user-mode stack.
- `scheduler::exit_current_thread` (reachable from kernel-mode thread bodies directly, or from ring 3 via `syscall::SYS_EXIT`) removes a thread from the round-robin rotation for good and frees its kernel stack, making its slot in the scheduler's fixed-size thread table available for reuse. A thread can't free the stack it's still executing on, so cleanup is deferred one scheduling event, to whichever *other* thread's own call into the scheduler runs next (`reap_zombie`), never to the exiting thread itself. If the exiting thread was isolated (`spawn_isolated`), `reap_zombie` also walks and frees its entire address space (`memory::free_address_space`) — every `PT_LOAD` segment, its user stack, and every intermediate page-table frame allocated to reach them — back to a global, reusable `BootInfoFrameAllocator` (`memory::GlobalFrameAllocator`), skipping only what that address space never owned in the first place: the kernel-shared L4 entries `new_address_space` cloned in, and the thread's own kernel-mode stack, which `spawn_isolated` deliberately dual-maps into it but which belongs to the ordinary heap allocator, not the frame allocator.

### Storage I/O and Filesystem

- `ata::read_sector`/`write_sector` (plus `flush_cache`) implement polling-mode Programmed I/O against the legacy primary ATA interface (I/O ports `0x1F0`-`0x1F7`), sufficient to read and write arbitrary LBA28 sectors on either drive on that bus (`ata::Drive::Primary`/`Secondary`, selected via the drive-select bit — no second bus's worth of ports needed).
- `fs.rs` is a thin layer over the [`fatfs`](https://github.com/rafalh/rust-fatfs) crate (MIT, pinned to a commit on its main branch, whose `no_std` support doesn't depend on the abandoned `core_io` crate the crates.io release needs). The kernel supplies `AtaDisk`, a seekable byte stream over raw sectors with a one-sector cache, and exposes a path-based API: `read_file`, `write_file`, `create_dir`, `remove`, `list_dir`. That brings FAT12/16/32, subdirectories, long filenames and writes. Every call mounts, works, and unmounts under one lock, so no filesystem state outlives a call. Interrupts stay on throughout; a thread that finds the lock taken gives up its turn until it's free. The volume lives on the secondary drive, independent of the boot disk, and is built by real host tooling (`mkfs.fat`, `mtools`) — see `build.rs`. A boot self-check reads a long-named file from a subdirectory that mtools wrote, then does a mkdir/write/read/list/remove round trip. Under QEMU, writes land in `fs.img` on the host.
- `cache.rs` is the page cache that open files and `execve` read and write through. Each file that's been opened gets one entry, found by its canonical path (each part's 8.3 short name, so `LONGFI~1.TXT` and `LongFileName.txt` share one) and shared by every descriptor for it, so a write through one is seen at once through the others. Its contents are 4 KiB pages, each a physical frame from the frame allocator (reached through the map of physical memory, so the cache isn't limited by the 16 MiB heap). A miss reads the page and up to 15 uncached pages after it in one disk read. Writes change pages in memory and mark them dirty; the file is written back (dirty pages, any gap as zeros, then its exact length) on `fsync`, when a descriptor for it closes, or when its pages are needed. Entries stay after the last close, so running another BusyBox applet doesn't read 1.2 MB off the disk again: `cat /busybox` went from 0.67 s to 0.02 s. The cache is held to a quarter of physical memory, dropping the least recently used clean pages first, and `/proc/meminfo` reports it as `Cached`. Truncating and growing a file again reads zeros where it was cut. A file unlinked while open is read in whole and kept for its holders but never written back, as on Linux; renaming a file or directory moves its cached entries with it.
- `build.rs` assembles every real userspace program under `disk/` (each, e.g. `disk/echo.s`, linked via the shared `disk/link.ld` into a static, non-PIE ELF64 executable using the host's own `as`/`ld`) and copies them onto a freshly formatted FAT16 image (`fs.img`) as `ECHO.ELF`, `GREET.ELF`, `FAULT.ELF`, and `SHELL.ELF`, attached to QEMU as the secondary drive. `SHELL.ELF` is what `main.rs` actually runs at boot now (via `fs::read_file` and the real ELF loader, `elf::load`): a real interactive shell — prompt, read a line, `syscall::SYS_SPAWN` whatever program it names, `SYS_WAIT` for it to finish, prompt again — the first thing in this kernel that turns typed input into a *launched program* rather than a fixed, hardcoded demo. `GREET.ELF` exists purely as something for the shell (or another program, via `SYS_SPAWN`) to launch that actually exits, and — by printing back whatever argument bytes it was given — as proof that `SYS_SPAWN`'s argument passing actually reaches a spawned program; `ECHO.ELF`'s own read/write echo loop never does, so it stays useful only as something to launch by hand and watch, the same way it always was.

## Project Structure

```
velora_os/
├── src/
│   ├── main.rs          Kernel entry point, panic handlers, demonstration routines
│   ├── lib.rs            Library root: test harness, QEMU exit, initialization
│   ├── gdt.rs             Global Descriptor Table, Task State Segment
│   ├── interrupts.rs      Interrupt Descriptor Table and exception/IRQ handlers
│   ├── memory.rs          Paging, frame allocation, isolated address spaces
│   ├── allocator.rs       Heap initialization
│   ├── scheduler/         Preemptive round-robin scheduler and context switching
│   ├── task/              Async executor and cooperative task infrastructure
│   ├── syscall.rs         Velora's own system calls (int 0x80)
│   ├── linux.rs           Linux system-call interface (syscall instruction)
│   ├── file.rs            Descriptors: files, directories, pipes and the console
│   ├── cache.rs           Page cache: file contents in 4 KiB pages, shared and kept
│   ├── procfs.rs          /proc: processes, memory, CPU time, load, mounts
│   ├── process.rs         fork, execve, wait4, signals, pipes, dup, poll
│   ├── signal.rs          Signal numbers, handlers and default actions
│   ├── tty.rs             The console as a terminal: termios, line editing, Ctrl+C
│   ├── time.rs            Wall clock (CMOS RTC) and uptime (TSC)
│   ├── userspace.rs       Ring-3 demonstration payloads
│   ├── elf.rs             ELF64 loader
│   ├── ata.rs             ATA PIO disk driver (primary + secondary drive)
│   ├── fs.rs              FAT filesystem (read/write, via the fatfs crate)
│   ├── vga_buffer.rs      VGA text-mode output driver
│   └── serial.rs          UART 16550 serial output driver
├── disk/                  Source for the on-disk programs (see build.rs)
│   ├── shell.s              The real interactive shell (prompt, read a line, spawn/wait)
│   ├── echo.s                Freestanding x86-64 ring-3 read/write echo loop
│   ├── greet.s                 Prints a banner and exits — something to spawn and wait on
│   ├── link.ld                  Linker script forcing a single page-aligned PT_LOAD
│   └── *.c                      Linux test programs (hello, memtest, filetest), built with musl-gcc
├── scripts/build-busybox.sh  Builds a static BusyBox into disk/busybox
├── build.rs               Assembles every disk/*.s program and builds fs.img (FAT16 image)
├── tests/                 Integration tests (executed inside QEMU)
├── x86_64-velora_os.json  Custom bare-metal target specification
└── .cargo/config.toml     Build configuration (target, build-std, QEMU runner)
```

## Build and Execution

### Toolchain

This kernel targets an unstable subset of the Rust compiler (`build-std`, naked functions, the `x86-interrupt` ABI) and is consequently sensitive to nightly-compiler drift; a specific nightly release is pinned:

```bash
rustup override set nightly-2026-05-01
rustup component add rust-src llvm-tools-preview
cargo install bootimage
```

`qemu-system-x86_64` must be available on `PATH`. The Linux test programs (`disk/*.c`) need `musl-gcc` with musl's headers and static library (Fedora: `dnf install musl-gcc musl-devel musl-libc-static`); without it, they're skipped with a warning. To add BusyBox to the image, run `scripts/build-busybox.sh` once (it needs network access and about a minute), then build as usual. Building the filesystem test image (`fs.img`, via `build.rs`) additionally needs `mkfs.fat`/`mcopy` (`dosfstools` + `mtools`); if they're missing, the build still succeeds (with a warning) and `cargo run` boots with a blank secondary disk instead — `fs::read_file` reports no filesystem found rather than panicking.

### Running

```bash
cargo run     # boot the kernel in QEMU
cargo test    # execute the integration test suite (headless)
```

## Implementation Status

| Subsystem | State |
|---|---|
| Freestanding boot, VGA/serial output | Implemented (boot self-check results go to the serial port so the screen is left to the shell; the VGA writer also moves the hardware cursor and understands the ANSI cursor sequences `ESC[nD`, `ESC[nC`, and `ESC[K`) |
| Paging, heap allocation | Implemented |
| CPU exception handling, hardware interrupts | Implemented |
| Preemptive scheduling | Implemented |
| Cooperative async task execution | Implemented |
| Ring-3 execution | Implemented |
| Isolated address spaces (per-process paging) | Implemented |
| System-call interface | Implemented (Velora's own over `int 0x80`: `read`, `write`, `exit`, `open`, `close`, `spawn`, `wait`, `set_echo`) |
| Linux system-call interface | Partial (enough for static musl programs and single BusyBox applets: I/O, files and directories, `brk`/`mmap` memory, TLS, time; see `src/linux.rs`) |
| ELF64 loading | Implemented (static, non-PIE executables; unaligned segments; Linux initial stack) |
| Disk I/O | Implemented (PIO sector reads and writes, primary + secondary drive) |
| Filesystem | Implemented (FAT12/16/32 via `fatfs`: read, write, subdirectories, long filenames; Linux programs can create, write, list, rename and delete; a shared page cache in front of it) |
| Process lifecycle | Implemented (`fork`/`execve`/`wait4`/`exit` with parents, exit status, process groups and signals; thread-table slot, kernel stack and full address-space reclamation on exit) |
| Interactive shell | Implemented (BusyBox `sh` when BusyBox is on the disk; otherwise `disk/shell.s` — reads a program name (and, after the first space, argument bytes passed through to it via `SYS_SPAWN`) from the keyboard, `spawn`s and `wait`s on it, then prompts again; Up/Down recall previous lines from a small in-memory history; Left/Right/Home/End move the cursor, typing inserts at it, and Backspace/Delete remove characters on either side of it) |

## Known Limitations

- **ELF loader constraints.** Only statically linked, non-PIE executables are supported; there is no relocation processing (so no static-PIE), dynamic linking, or section-header parsing.
- **Linux interface gaps.** No threads (`clone` with `CLONE_THREAD`) or file-backed `mmap`. Signal handlers run when a process returns from a syscall; a process looping in user mode without syscalls can still be killed by a signal's default action (Ctrl+C), but its handlers wait. The `*at` calls only resolve relative to the current directory. The console is the only terminal, 80x25 with VGA's 16 colours and no underline.
- **Filesystem constraints.** Changes reach the disk on `fsync`, on close or when evicted, with no periodic write-back, so a file kept open and written without `fsync` is lost if the machine stops. Each disk read mounts the volume and looks the file up again; read-ahead makes up for that on sequential reads. Files have no timestamps (`fatfs` is built without a clock), and FAT has no permission bits, so files with no extension or `.elf` are reported executable and everything else as `0644`.
- **No NX enforcement.** `EFER.NXE` is not enabled, so the page table's `NO_EXECUTE` bit is not currently meaningful.

## Future Work

In approximate dependency order: file-backed `mmap`, mapping page-cache frames into programs (and loading programs that way instead of copying them), then periodic write-back of dirty pages.

## References

- P. Oppermann, *[Writing an OS in Rust](https://os.phil-opp.com/)* — the tutorial series this project originated from; covers freestanding binaries through async/await task execution.
- *Intel 64 and IA-32 Architectures Software Developer's Manuals* — paging, interrupt/exception handling, segmentation, and privilege-level transitions.
- [`x86_64` crate](https://crates.io/crates/x86_64) — safe(r) abstractions over the structures above.
- [`bootloader` crate](https://crates.io/crates/bootloader) — the BIOS bootloader used to enter long mode.
- *AT Attachment (ATA/ATAPI) specification* — the legacy PIO command interface implemented in `src/ata.rs`.
- *Microsoft FAT specification* — the on-disk BIOS Parameter Block, directory-entry, and cluster-chain layout handled by the `fatfs` crate behind `src/fs.rs`.
- [*Executable and Linkable Format (ELF) specification*](https://refspecs.linuxfoundation.org/elf/elf.pdf) — the binary format implemented, as a subset, in `src/elf.rs`.

## License

This project is released for educational and research purposes. Portions of its structure derive from the [`phil-opp/blog_os`](https://github.com/phil-opp/blog_os) tutorial series (MIT / Apache 2.0).
