# Crashes audit 1

The first audit compared Velora against the Linux source in six areas: ELF loading and exec, threads and futex, memory and mmap, files and the page cache, the terminal and pipes, and signals. It found six ways a user program could halt the whole OS. Five of them are kernel panics, because the panic handler stops the machine. The sixth fills the disk. This file records each crash, its cause, its fix and how it was checked.

## How it was checked

`disk/crashtest.c` runs each trigger. `crashtest NAME` runs just one of them: heap, rename, ppoll, sizes or cache. Each check was first run on its own against the kernel without the fixes, booted headless in QEMU, to confirm that it crashes. Then the whole program ran against the fixed kernel, followed by every other test program: filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie and hello. The `cargo test` suite also ran.

| # | Crash | Before the fix | After the fix |
|---|---|---|---|
| 1 | `MAP_FIXED` over the kernel heap, then `fork` | `PANIC at src/scheduler/mod.rs:1155: failed to share a thread stack page into its isolated address space: PageAlreadyMapped` | refused; `fork` works |
| 2 | `renameat` with a long relative path | `PANIC at src/linux.rs:1131: range end index 258 out of range for slice of length 256` | renames |
| 3 | `ppoll` with a 2^40-second timeout | `PANIC at src/process.rs:1011: attempt to multiply with overflow` | returns the ready descriptor |
| 4 | Writing past the end of a file while the page cache is full | `PANIC at src/cache.rs:261: attempt to subtract with overflow` | writes; the file reads back exactly as written |
| 5 | `ftruncate(fd, -1)`, or a write past 4 GiB | no panic: the disk fills with zeros when the file is closed | EINVAL or EFBIG, as on Linux |
| 6 | A signal handler sets an MXCSR bit the CPU lacks | not reproducible under QEMU, whose CPU supports every bit | masked with the CPU's own MXCSR_MASK |

All 17 crashtest checks and all ten regression programs pass, and `cargo test` passes.

## 1. Mapping over the kernel heap's address range

- **Trigger:** `mmap` with `MAP_FIXED`, or with an address hint, anywhere in the 16 MiB kernel heap at `0x4444_4444_0000`, then `fork()` or `pthread_create()`.
- **Cause:** `memory::kernel_uses_region` only checked L4 entry 0, which is low memory and the kernel image. The heap isn't mapped in a program's page table, except for the kernel stacks of the program's own threads, so the program's pages could go there. When `fork` or a new thread then mapped a fresh kernel stack at a heap address the program had already taken, the `.expect` in `spawn_isolated_inner` panicked. Even without that, any stray heap access made under the program's page table would have read the program's memory instead of faulting.
- **Fix** (`src/memory.rs`): `kernel_uses_region` now walks the kernel's own page tables for any address. Any 2 MiB region the kernel maps is refused, including the heap and the physical-memory window. `user_pages_replaceable`, `map_user_pages_with`, `map_user_frame` and `elf::load` all use this check.
- **Introduced by:** the dynamic-linking commit (`68c18dd`), which first let `MAP_FIXED` and address hints place mappings outside the mmap region. Before that commit, an ELF file with a segment at that address could reach the same gap.

## 2. `renameat` with a long relative path

- **Trigger:** `renameat(dirfd, "./././…/a", AT_FDCWD, "b")` where the directory's path joined to the 251-byte relative path comes to more than 256 bytes.
- **Cause:** `with_at_path` joins the two paths into a 512-byte buffer. `linux_rename` then copied the first path into a 256-byte `stack_copy` buffer while it read the second path, and slicing past the end of that buffer panicked.
- **Fix** (`src/linux.rs`): both buffers now share one size, `MAX_JOINED_PATH`, which is 512 bytes. `stack_copy` returns `None` for anything longer, and `rename` then fails with ENAMETOOLONG. Nothing produces a longer path today.
- **Introduced by:** the `*at` commit (`eac78c7`).

## 3. `ppoll` with a huge timeout

- **Trigger:** `ppoll(fds, 1, &(struct timespec){1LL << 40, 0}, NULL)`.
- **Cause:** `linux_ppoll` converted the timeout to milliseconds with saturating arithmetic. `process::poll` then turned it into a deadline with `timeout_ms as u64 * 1_000_000`, an unchecked multiplication, and debug builds keep overflow checks on.
- **Fix:**
  - `process::poll` builds the deadline with saturating arithmetic, so an enormous timeout is just a very long wait (`src/process.rs`).
  - `linux_ppoll` returns EINVAL for a negative `tv_sec`, or a `tv_nsec` outside 0..1e9, as Linux does (`src/linux.rs`). These timeouts used to mean "wait forever".
  - `clock_nanosleep` with TIMER_ABSTIME had the same kind of unchecked addition (`uptime_nanos() + …`), which a far-future time could overflow. It now saturates too. The other deadline calculations, in nanosleep and the futex code, already saturated.

## 4. Writing past the end of a file while the page cache is full

- **Trigger:** a write past the end of a file (after a seek, or with `pwrite`) that crosses a page boundary, at a moment when making room in the cache means writing files back. This happens once the cache holds a quarter of RAM and fewer than 32 of its pages are clean. The test sets that up by filling the cache with an unlinked file's pages, which can never be evicted.
- **Cause:** `Inode::write` raised the file's size only after copying every page. When the next page needed a frame, `new_frame` called `evict`, which wrote the same file back while the write was still running. That write-back computed `size - offset` for a dirty page wholly past the old end, and the subtraction underflowed, which is a panic in debug builds. With a page that straddled the old end, write-back stored it only up to the old size and then marked it clean. When that page was evicted, the rest of the bytes written to it were lost. This is the data-loss half of the bug.
- **Fix** (`src/cache.rs`):
  - `Inode::write` now raises the size after each page. Any write-back that eviction causes partway through sees a size covering every page written so far.
  - `write_back` skips pages wholly past the end instead of underflowing, as a safety net.

## 5. File lengths no file can have

- **Trigger:** `ftruncate(fd, -1)`, `ftruncate(fd, 5 GiB)`, or a write at an offset past 4 GiB. When the file is closed, `fs::write_back` writes zeros one sector at a time until the volume is full. A write near `INT64_MAX` could also overflow `offset + len` in the cache.
- **Cause:** nothing checked the length against what FAT can hold, since its size field is 32 bits, or rejected a negative `off_t`.
- **Fix** (`src/file.rs`, `src/cache.rs`):
  - `truncate` and `ftruncate` return EINVAL for a negative length and EFBIG past `MAX_FILE_SIZE` (0xFFFF_FFFF).
  - A write that starts at or beyond that limit fails with EFBIG. A write that crosses it writes what fits and returns the short count, which matches Linux at a filesystem's size limit.
  - `Inode::write` computes its end with `checked_add`.

## 6. A bad MXCSR value from a signal handler

- **Trigger:** a signal handler that sets an MXCSR bit the CPU doesn't support, in the saved frame. On a CPU without DAZ (bit 6), `rt_sigreturn` would load it with `fxrstor64` in ring 0, which raises #GP, a kernel panic.
- **Cause:** `sigreturn` masked MXCSR with a fixed `0xFFFF` instead of the CPU's own MXCSR_MASK.
- **Fix** (`src/process.rs`): `mxcsr_mask()` reads MXCSR_MASK once from an `fxsave` image, at bytes 28..32. If the CPU leaves it zero, it uses 0xFFBF, the Intel-documented value for CPUs that predate DAZ. `sigreturn` masks with that value.
- **Not tested directly:** QEMU's CPU supports DAZ, so the old fixed mask was already right there. sigtest, which checks that registers survive fifty signal handlers, still passes.

## Not covered here

The audit also found wrong behaviour that doesn't crash the kernel. These are next, roughly in this order:

1. ~~`ppoll` ignores its signal mask, `select` and `pselect6` are missing, and `clone` without CLONE_VM ignores the stack it's given.~~ Done on branch `fix/ppoll-select-clone`, checked by `disk/polltest.c`.
2. ~~SA_RESTART, the Linux `ucontext` signal-frame layout, and CPU faults reaching signal handlers.~~ Done on branch `fix/signals` with the rest of the signal findings (see `signals_audit_1.md`), checked by `disk/signaltest.c`.
3. ~~The memory findings: `brk` can't grow again after it shrinks, `munmap` leaks page tables, `munmap` refuses ranges outside the mmap region, and the stack is fixed at 64 KiB.~~ Done on branch `fix/memory` with the rest of the memory findings (see `memory_audit_1.md`), checked by `disk/vmtest.c`.
4. ~~The file findings: `renameat2` ignores its flags, `rmdir("")` deletes the current directory, and `getdents64` writes the wrong `d_off`.~~ Done on branch `fix/files` with the rest of the file findings (see `files_audit_1.md`), checked by `disk/fstest.c`.
5. About 30 smaller differences: missing argument checks, slightly different errno values and missing auxv entries.
   - ~~Processes and threads: `clear_child_tid` survives `execve`, two threads calling `execve` at once, `execve` from a thread that isn't the first keeps its tid, `setpgid`'s and `setsid`'s checks, futex errnos, orphans' parent 0 and clone's ignored flags.~~ Done on branch `fix/processes` (see `processes_audit_1.md`), checked by `disk/proctest.c`. Testing it found one more kernel crash, which the audit missed: two threads calling `execve` at once, repeated, could free a live thread's kernel stack (fixed in `scheduler::reap_zombie`).
   - ~~The terminal and pipes: no PIPE_BUF atomicity and 4 KiB pipes, poll's revents for pipes, `TIOCSPGRP`'s checks, `FIONBIO` and `FIONREAD`, `VTIME`, Ctrl+D in the middle of a line, and `dup3`'s flags.~~ Done on branch `fix/terminal` (see `terminal_audit_1.md`), checked by `disk/ttytest.c` and the terminal's unit tests.
   - ~~ELF loading: 255-byte argument strings, the 1024-string limit and ENOEXEC for too much, BSS allocated up front, a malformed PT_INTERP run as a static program, no execute-permission check or nested scripts, `#!` edge cases, missing auxv entries and an unchecked `e_phentsize`, argc 0, and ignored signals' flags across `execve`.~~ Done on branch `fix/elf` (see `elf_audit_1.md`), checked by `disk/elftest.c` and `disk/bigbss.c`.
