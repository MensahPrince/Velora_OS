# Personalities: a core that isn't Linux's

Velora is to run programs made for several systems, with a core that belongs to none of them. Until now Linux was built into it: every system call went straight to Linux's table, and files, memory and processes all failed with Linux's error numbers. This is branch `feat/personalities`, the first part of separating them.

## How it works

- **A personality** (`src/personality/mod.rs`) is what one system does its own way: how to recognize its programs, and what their calls mean. There are two, Linux's (`linux/`) and Velora's own (`velora.rs`).
- **Each process has one,** chosen from its program's file when it starts, and again at each `execve`. `fork` passes it on. A file no personality recognizes doesn't run.
- **`src/entry.rs`** is the way into the kernel, for everybody. It saves the registers and asks the running program's personality what the call means.
- **`src/error.rs`** has the core's own errors, such as `NotFound` and `AccessDenied`, with no numbers. Linux's names and numbers for them are in `linux/errno.rs`. They were defined over again in some twenty files.
- **Velora's own programs** say so in their file: `build.rs` puts a 'V' where an ELF file has its system. Without that, an ELF program is Linux's.

Files, disks, the page cache, terminals, memory, the program loader and the scheduler no longer mention a Linux error or call the Linux part.

**To add a system:** write its file in `src/personality/`, and put its table in `ALL`.

## Differences a program can see

- `int 0x80` in a Linux program is now "no such call" (ENOSYS). It used to make one of Velora's own calls by accident; on Linux it's for 32-bit programs.
- The four programs of Velora's own on disks made before this (`ECHO.ELF`, `GREET.ELF`, `FAULT.ELF`, `SHELL.ELF`) don't have the 'V', so they need replacing along with the kernel.

## Tests

- **All 34 test programs** pass, and `cargo test`, with a new test for telling programs apart. The programs check hundreds of Linux's error numbers, and those are the same as before. `GREET.ELF` runs from the Linux shell, and a file that starts like a Windows program is refused.
- **Speed:** a million one-byte reads and writes take about 2% longer than before (4.83 s, from 4.74 s). Asking the scheduler each time cost 12%, so the running personality is kept at hand.

## What's still Linux's in the core

These come next, each when a second system needs it done differently:

- **Calls beside the core:** `process.rs`, `socket.rs`, `epoll.rs`, `futex.rs` and `net/` have Linux's calls and what's behind them in the same file.
- **Loading a program:** what's on its stack at the start (`elf.rs`) is as Linux has it. A Windows program needs a loader for its own format.
- **Signals:** a crash or Ctrl+C is a Linux signal. Windows has exceptions.
- **Paths, open flags, file modes and users** are Unix's.
- **Descriptors** are Unix's small numbers. Windows has handles, for more kinds of things.
