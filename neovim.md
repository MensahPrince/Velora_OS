# Neovim

This branch, `feat/neovim`, builds Neovim 0.13.0, puts it on the disk image and fixes what stopped it from running on Velora. The fixes were written against Linux's `drivers/char/random.c`, `drivers/char/mem.c`, `kernel/time/posix-timers.c`, `drivers/tty/vt/vt.c`, `drivers/tty/vt/consolemap.c` and `kernel/signal.c`, read as reference only.

Neovim now starts and draws its intro screen. You can edit and save files (with C indenting), split windows, and open `:help`, which is highlighted by tree-sitter. Shell commands work (`:!ls`, `:r !cmd`), as do Ctrl+Z, `fg` and `:wq`.

New syscalls: `clock_getres` (229) and `getrandom` (318).

## Building it

`scripts/build-neovim.sh` downloads the Neovim 0.13.0 source (checksum-verified) and builds it in an Alpine 3.21 container (podman or docker), against musl.
- **Dynamically linked.** Neovim loads its tree-sitter parsers (`:help` needs the vimdoc one) with `dlopen`, which a static musl program can't do. It's linked with `-static-libgcc`, so its only library is libc.
- **libc.so.** `patchelf` renames the library it needs from `libc.musl-x86_64.so.1` to `libc.so`. musl's loader treats that name as itself. FAT has no links, and a copy of the loader under the other name would be loaded as a second libc.
- **The files** go to `disk/nvim`, `disk/nvim-runtime/` and `disk/nvim-parser/`, which git ignores.
- **The image.** When all three are there, `build.rs` makes `fs.img` 128 MiB, not 16, and copies them to `/bin/nvim` (`/usr/local/bin/nvim` since `bastion.md`), `/usr/local/share/nvim/runtime` and `/usr/local/lib/nvim/parser`. That's where a `/usr/local` build looks for them. musl's loader (`/lib/ld-musl-x86_64.so.1`, from the build machine) was already on the image.

## What was fixed

### Random numbers

LuaJIT seeds itself from `getrandom`, or from `/dev/urandom` if that's missing. Velora had neither, so Neovim stopped with "E970: Failed to initialize Lua interpreter".
- **`random.rs`** is a ChaCha20 generator (RFC 8439, with its test vector as a unit test). It erases its key after each use, as Linux's CRNG does. It's seeded on first use from RDSEED or RDRAND when the CPU has them, the time, and jitter in the TSC. ELF's `AT_RANDOM` now comes from it too.
- **`getrandom(buf, len, flags)`** follows Linux:
  - Flags other than GRND_NONBLOCK, GRND_RANDOM and GRND_INSECURE give EINVAL, and so do INSECURE and RANDOM together.
  - The length is capped at MAX_RW_COUNT, and the buffer is checked (EFAULT).
  - It fills a page at a time and stops at a pending signal. After a partial fill it returns what it wrote, and with nothing written it gives EFAULT.
  - The pool is always ready, so it never blocks.
- **`/dev/random` and `/dev/urandom`:**
  - Reads give random bytes, and writes mix into the pool.
  - `lseek` returns 0, as for the other memory devices.
  - `poll` shows `/dev/random` readable and `/dev/urandom` readable and writable.
  - `RNDGETENTCNT` gives 256. The root-only ioctls are accepted from root (EPERM for others, since `users.md`). Other ioctls give EINVAL.
- **Device numbers.** `/dev/null`, `/dev/zero`, `/dev/random` and `/dev/urandom` are now character devices 1:3, 1:5, 1:8 and 1:9 in `stat` and `fstat`. They used to report the console's numbers. Reads and writes don't move their offset, and `ftruncate` on them is EINVAL.
- **ioctl numbers** are unsigned ints, but musl passes them as ints, so one with the top bit set (like `RNDGETENTCNT`, 0x80045200) arrived sign-extended. Only the low 32 bits count now, as on Linux.

### Clocks

- **`clock_getres`** is new. Clock ids 0–9 and 11 are valid, and others are EINVAL. The resolution is 1 ns for every clock, since Velora reads all of them from the TSC.
- **`clock_gettime`** now checks the clock id (EINVAL). A bad pointer gives EFAULT; before, it killed the thread.

### Loading programs through the page cache

The `nvim` binary is 8.8 MB. `execve` read the whole program into the 16 MiB kernel heap, and that panicked the kernel ("memory allocation of 8770601 bytes failed"). Now `elf.rs` reads the program and its interpreter through the page cache, and keeps only the ELF header and program headers in the heap. Each segment is copied into the new address space a page at a time. A segment that runs past the end of the file is ENOEXEC.

### The console

Neovim checks what the terminal supports by sending query strings (DCS, OSC, XTGETTCAP, DECRQM, DA1). It also uses truecolour and colon-separated SGR codes. Velora printed all of these on screen, so the first row filled with junk and words came out mangled ("intDmain"). The parser in `vga_buffer.rs` was rewritten to follow Linux's console:
- **String sequences.** OSC, DCS, APC and PM strings are swallowed up to BEL or ESC. OSC P (set a palette entry) and OSC R (reset the palette) are read and ignored.
- **CSI rules.** A private marker (`?`, `>`, `=`, `<`) counts only as the first byte, and `>`, `=` and `<` make the whole sequence ignored. So does a byte from 0x20 to 0x3F anywhere else, including a `:` that isn't inside 38, 48 or 58. At most 16 parameters are read. Control characters inside a sequence still act, and CAN and SUB cancel the sequence.
- **Colours.** SGR 38 and 48 take `;5;n` (256 colours) and `;2;r;g;b` (truecolour), mapped onto the 16 VGA colours the way Linux does it: the foreground by hue, the background by each channel's top bit.
- **UTF-8.** Output is decoded as UTF-8 and drawn with the matching CP437 glyph (box drawing, block elements, accented letters and so on). A character with no glyph is drawn as ■.
- **Replies.** Up to 64 bytes of replies (DA, DSR, cursor position) queue in order. Each one is queued whole or dropped.
- **`TERM=linux`.** Neovim has no terminfo database here, so it uses its built-in entries. With `TERM=vt100` it fell back to plain ANSI, while `linux` (8 colours) matches what Velora's console does. That's the default environment now.

### Continuing a process that stopped itself

Neovim's Ctrl+Z sends SIGSTOP to its own process group. After the shell's `fg`, Neovim never came back. When SIGCONT reached a process that was stopped and ignored SIGCONT (its default), the stop was cleared but the thread that got it wasn't woken: an ignored signal returned before the wakeup. Only its other threads were woken. Now the stopped thread wakes too.

### /bin/sh

`:!`, `system()` and `popen()` run `/bin/sh -c`. Velora's BusyBox shell runs its applets inside itself, so nothing on the image was called `sh`. `build.rs` now copies BusyBox to `/bin/sh` too, since FAT has no links.

## How it was checked

Test programs follow the earlier rounds: one line per check, run on Linux first, then on the old kernel and the fixed one.
- **`disk/randomtest.c`** has 94 checks in three parts: getrandom (29), devices (39) and clocks (26). `randomtest NAME` runs one part.
  - On Linux all 94 pass, two runs.
  - On the old kernel, getrandom fails 28 of 29 and devices 28 of 39. Clocks dies with SIGSEGV after 24 lines: `clock_gettime` with a bad pointer killed it.
  - On the fixed kernel all 94 pass.
- **`disk/signaltest.c`** gains a `stop` part with 29 checks. A process stops itself six ways: `kill(getpid())`, `kill(0)` on its own group, `raise`, SIGTSTP, SIGSTOP with a SIGCONT handler, and with a second thread blocked in `read`. Each time it checks that the parent sees the stop, the process doesn't run while stopped, WCONTINUED reports the continue, and the process runs on.
  - On Linux all 29 pass, five runs.
  - On the old kernel, 4 fail: "runs on after SIGCONT" for every way except `raise` and the SIGCONT handler. In those two the signal arrives where something else wakes the thread.
  - On the fixed kernel all 29 pass, five runs.
  - The first version of the part had two races of its own: the child could exit before the parent looked for the continue, and the parent shared O_NONBLOCK with a thread reading the same pipe. Both were fixed in the test.
- **Neovim, typed into by QEMU:** `nvim --version`; the intro screen; inserting and saving a C file (with indenting); arrow keys, `u` and `/` search; `:vsplit`; `:help motion` with tree-sitter highlighting; `:!echo; ls /bin` and `:r !echo`; Ctrl+Z, `fg`, then more editing and `:wq`.
- **Everything else** on the fixed kernel: all 22 other test programs pass, and so does `cargo test`.

## Where it differs from Linux

- `clock_getres` gives 1 ns for the coarse clocks too, where Linux gives a tick (4 ms at 250 Hz). Velora's coarse clocks read the TSC like the others, so that's their real resolution.
- `getrandom` never blocks, since the pool is seeded before the first read. Linux can block early in boot.
- Writing to `/dev/random` mixes the bytes in but credits no entropy, as on Linux. `RNDADDTOENTCNT` and the other root-only ioctls are accepted and change nothing.
- Only the 16 VGA colours existed when this was written, so truecolour was approximate, as it is on Linux's console. (Not since `framebuffer.md`.) The default foreground is bright yellow, so Neovim's bold text (bright white on Linux) looks almost the same as plain text.
- `/bin/sh` is a 1.2 MB second copy of BusyBox, where Linux would use a link.

## Still missing

Neovim calls these, and goes on without them:
- `flock` (73), on its shada file.
- `statx` (332): musl falls back to `fstatat`.
- `io_uring_setup` (425): libuv falls back to epoll.
- `inotify_init1` (294): no file watching, so Neovim won't see files changed outside it.

`timerfd` and `signalfd` haven't come up.
