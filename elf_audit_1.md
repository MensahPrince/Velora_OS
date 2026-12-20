# ELF loading audit 1

The first audit's ELF reviewer compared Velora's `execve` and program loader with Linux's (`fs/exec.c`, `fs/binfmt_elf.c`, `fs/binfmt_script.c`, `include/uapi/linux/binfmts.h`, `kernel/signal.c`). It made 10 findings. The first, a stack mapped in full up front, was fixed in the memory round, where the stack started growing on demand. This file covers the other nine, all fixed on branch `fix/elf`. The numbers are the reviewer's.

## How it was checked

`disk/elftest.c` has 35 checks in five parts: args, scripts, elf, auxv and signals. `elftest NAME` runs one part. It runs itself again as the child of most checks, so it must be run by its full path (`/elftest`). It writes its scripts and test files in the current directory. The ELF checks run copies of the test with one header field changed. `disk/bigbss.c` is a program with 200 MiB of BSS, which the elf part runs.

- **On Linux:** all 35 pass on this machine, four runs in a row, one of them pinned to one CPU.
- **On the old kernel:** 27 of the 35 fail: all 8 in args, 7 of 11 in scripts, 5 of 7 in elf, 5 of 6 in auxv and 2 of 4 in signals. The script nested five deep got ENOEXEC, and so did a path over 255 bytes. `bigbss` couldn't start: its BSS took a frame for every page, more than the 256 MiB machine has free.
- **On the fixed kernel:** all 35 pass, twice in a row. So do the other test programs: proctest, ttytest, polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie, hello, signaltest, vmtest and fstest. `cargo test` passes too.
- **In the shell:** a script made with `printf` and run as `/t.sh hello` runs through BusyBox's `sh`. The same file named `/t.txt` gets "Permission denied" and exit status 126, as on Linux. `bigbss` run 30 times in a row leaves `free` where it was. `/bin/shutdown`, a script, still runs.

## 2. Argument strings capped at 255 bytes

- **Before:** each argument and environment string, and the path, could be at most 255 bytes, and a longer one was ENAMETOOLONG. `gcc` command lines, long `PATH`s and `sh -c` scripts are longer than that.
- **Now** (`process::copy_user_string`): a string can take up to 128 KiB with its NUL (MAX_ARG_STRLEN, 32 pages), and a longer one is E2BIG, as Linux's `copy_strings`. The path can take up to 4096 bytes (PATH_MAX), and a longer one is ENAMETOOLONG. A string is copied a page at a time, so one that runs into unmapped memory is EFAULT.

## 3. At most 1024 strings, and ENOEXEC for too much

- **Before:** more than 1024 arguments, or more than 1024 environment strings, was E2BIG whatever their size. A set that fit those counts but not the stack was ENOEXEC.
- **Now** (`process::copy_string_array`): there's no count limit, only a size one, as Linux's `bprm_stack_limits`. The strings and their pointers can take a quarter of the stack limit, 2 MiB of Velora's 8 MiB (Linux's own limit is the smaller of that and 6 MiB). Past that is E2BIG. `elf::build_initial_stack` maps as much stack as the strings need, at least the usual 128 KiB.

## 4. BSS was allocated up front

- **Before:** every page of a segment's BSS got a zeroed frame at exec. A program with a large zeroed array, common in C, needed all of that memory just to start, and couldn't start at all on a machine without it.
- **Now** (`elf::map_image`, `memory::ZERO_FILL`): only the pages that hold the file's bytes get frames, the last one with its tail zeroed. Each page after them gets a `ZERO_FILL` marker in its page-table entry. The entry isn't present, but the marker records the segment's permissions. The first touch faults, and `memory::populate_zero_fill` gives the page a zeroed frame with those permissions. This works like Linux mapping BSS as anonymous memory that takes pages only as they're touched.
  - The markers follow the rest of the memory code. `fork` copies them, `munmap` and exit clear them, `mprotect` changes the permissions they record, and the kernel's own copies to and from user memory fill them in as a fault would.
  - A later segment that starts in one of these pages gets a frame there as before, and the page keeps both segments' permissions.
  - A segment whose BSS is bigger than all of memory is ENOMEM, as Linux's overcommit check refuses it.
- Anonymous `mmap` still takes its frames up front. That's a separate difference, not one of this audit's findings.

## 5. A malformed PT_INTERP ran as a static program

- **Before:** a PT_INTERP segment whose name couldn't be read, or wasn't NUL-terminated, or was 256 bytes or more, was skipped. The program then ran as if it were static, and crashed at its first call into a library it didn't have.
- **Now** (`elf::interpreter_path`), as Linux's `load_elf_binary`:
  - The first PT_INTERP counts.
  - A name shorter than 2 bytes or longer than 4096 is ENOEXEC.
  - A segment that runs past the end of the file is EIO, as Linux's short read.
  - A name whose last byte isn't NUL is ENOEXEC.
  - A name that's empty or isn't UTF-8 is ENOENT, since it can't name a file.
- The interpreter must be ET_DYN. Before, an interpreter with its own PT_INTERP was refused. Now that PT_INTERP is ignored, as Linux ignores it.

## 6. No execute-permission check, and no nested scripts

- **Before:** `execve` ran any file that read as an ELF or started with `#!`, whatever its name (only a directory was EACCES). A script whose interpreter was itself a script was ENOEXEC.
- **Now** (`process::read_executable`, `process::load_program`):
  - FAT has no permission bits, so Velora reports a file as executable by its name: no extension, `.elf` or `.sh`, or a shared object (`.so`, `.so.1`). `stat` already went by the name, and now `execve` goes by the same rule. Anything else is EACCES, as a file without execute permission is on Linux. An interpreter is checked the same way.
  - A script's interpreter can be a script, up to five deep. Past that is ELOOP, as Linux's `search_binary_handler`. Each level puts its interpreter, its optional argument and the script's path in front of the arguments, as Linux does.

## 7. `#!` edge cases

- **Before:** `#!` with nothing after it, or only spaces, was ENOENT. A name cut off by the end of the first 256 bytes was run as if it were whole.
- **Now** (`process::parse_shebang`), as Linux's `load_script`:
  - It looks only at the first 256 bytes (BINPRM_BUF_SIZE).
  - Spaces and tabs around the name are skipped.
  - An empty name is ENOEXEC.
  - A name that runs to the end of those 256 bytes, with no newline, is ENOEXEC, so a cut-off name isn't run. A short file without a newline is fine, as on Linux.
  - What follows the name, trimmed of spaces at its ends, is one argument.

## 8. Missing auxv entries, and unchecked program headers

- **Before:** the auxiliary vector had no AT_HWCAP, AT_HWCAP2, AT_CLKTCK, AT_PLATFORM or AT_EXECFN. `getauxval(AT_EXECFN)` gave 0 and `sysconf(_SC_CLK_TCK)` fell back to a guess. `e_phentsize` was used as given, so a file with another value had its headers read at the wrong places.
- **Now** (`elf::load_segments_and_stack`, `elf::build_initial_stack`):
  - AT_HWCAP is CPUID leaf 1's EDX, as Linux gives it on x86-64.
  - AT_HWCAP2 is 0, since Velora turns on neither ring-3 MWAIT nor FSGSBASE.
  - AT_CLKTCK is 100, Linux's USER_HZ.
  - AT_PLATFORM points at "x86_64".
  - AT_EXECFN points at the path the program was run by.
  - The two strings go on the stack with AT_RANDOM's bytes.
  - `e_phentsize` must be 56, and there must be at least one program header and no more than 64 KiB of them. Anything else is ENOEXEC, as Linux's `elf_read_phdrs`.

## 9. argc could be 0

- **Before:** `execve(path, NULL, envp)` or an empty argv started the program with argc 0. Programs that read `argv[0]` without checking crash then, or misread the environment as their arguments.
- **Now** (`process::execve`): an empty argv becomes one empty string, so the program gets argc 1 and `argv[0]` "", as Linux has done since 5.18.

## 10. Ignored signals kept their flags and mask across exec

- **Before:** `execve` reset handled signals to SIG_DFL, but left an ignored signal's flags, mask and restorer as they were.
- **Now** (`signal::SignalState::for_exec`): an ignored signal stays ignored, and loses the rest, as Linux's `flush_signal_handlers`.

## Errors

`elf::load` and `elf::interpreter_path` now return the errno to give (ENOEXEC, ENOMEM, EIO, E2BIG or ENOENT), not just failure, and `execve` passes it on. Before, every loader failure was ENOEXEC.

## Not covered

- Anonymous `mmap` still allocates its frames up front.
- Velora has no `alarm` or `setitimer`. That was noted in the terminal round, and it's still left for later.
- Execute permission comes from the file's name, since FAT keeps no permission bits.
