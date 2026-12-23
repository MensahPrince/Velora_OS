# Windows programs: the first one

Velora now runs a 64-bit Windows program, `winhello.exe`, which prints a line and ends. This is branch `feat/windows`, the second system after Linux to go behind a personality (see `personality.md`). It's for simple text programs only: see the end for what's missing.

## How it works

A Windows program makes no system calls itself. It calls functions in DLLs, and only the lowest of those, `ntdll.dll`, calls the kernel. The numbers of those calls change between versions of Windows, so programs can't depend on them. So Velora has its own DLLs, and its own numbers:

    program -> kernel32.dll -> ntdll.dll -> the kernel

- **`src/personality/windows/pe.rs`** puts an `.exe` or `.dll` (a PE file) in memory, each section with its own protection. That's all it does with one.
- **`src/personality/windows/mod.rs`** starts a program and answers its calls. It maps the program and ntdll, and makes the blocks Windows programs read about themselves: the thread's (TEB, which GS points at), the process's (PEB), and the parameters, with the command line, environment and standard handles.
- **`disk/windows/ntdll.c`** gets the program ready, in the program's own address space: loads the DLLs it names, corrects addresses in any that had to move, fills in what's imported, runs each DLL's start, and then the program's. A damaged file can only hurt its own process there.
- **`disk/windows/kernel32.c`** has the functions programs call: `GetStdHandle`, `WriteFile`, `ExitProcess`, `GetLastError`, `SetLastError` and `GetCommandLineW`.

There are four calls: `NtTerminateProcess`, `NtWriteFile`, `NtProtectVirtualMemory`, and one of Velora's own that finds a DLL and maps it. Velora's DLLs are in `/windows/system32`. Others are looked for beside the program.

A program that needs something that isn't there says so: `winmissing.exe: needs NoSuchFunction from kernel32.dll, which isn't in it`.

Wine and ReactOS were read to learn how this goes. No code comes from them. Their sources are beside this repository, in `../wine` and `../reactos`, only the parts that matter here (`git sparse-checkout add` gets more).

## What had to move out of the core

- **Loading a program** is now each personality's (`Personality::load`). Linux's and Velora's own share the ELF one.
- **GS** is each thread's own now, as FS was. `arch_prctl` can set it for Linux programs too.
- **Writing to a descriptor** and waiting for it is in `src/descriptor.rs`. SIGPIPE stayed with Linux.

## A bug this found

A program's first page in a region decided what the page tables above it allowed. If that page was read-only, no page there could be made writable later: the call said it worked, and the write still failed. Any program whose region had no writable data could have met it. Fixed in `elf.rs`.

## Differences from Windows

- C: is the whole disk, in the program's path only. There are no other paths yet.
- Every program gets 8 MiB of stack, whatever its file asks for.
- A crash is a Unix signal ("Segmentation fault"), and the exit code a Unix one: the lowest 8 bits, or 1 if those are 0 and the rest isn't. Wine does the same with exit codes.
- A missing function ends the program before it starts, as on Windows. (Wine lets it run until the function is called.)

## Tests

- **`wintest.exe`** has 30 checks: the blocks, stack, registers, DLLs (moved, by number, forwarded, in order), protections, and writing. All pass on Velora, and the same file passes under Wine 11.0.
- **`tests/windows.rs`** gives the kernel damaged files: cut short at every length, and with every header byte changed four ways. It refuses or loads them, goes on, and loses no memory.
- **By hand:** output to a file, a pipe that's slow to be read, and a TCP connection; `kill`, Ctrl+C and Ctrl+Z; two at once, watching GS, beside `threadtest`.
- **Seen once, not explained for certain:** Ctrl+C during `while /wintest.exe spin; do echo again; done` ended the loop only after the program had finished. Most likely it came between two runs, when it goes to the shell alone. It didn't happen again; ending a program itself with Ctrl+C worked every time.
- **All the other test programs** pass, and `cargo test`.
- **Speed:** no clear change. 100,000 round trips between two processes took 1.71 to 1.96 s before and 1.77 to 2.00 s after.

`crashtest` takes over 35 seconds on an IDE disk under KVM, before this too. On SATA it takes 0.3.

## What's missing

Roughly in the order programs will ask for it:

- **Reading:** `ReadFile`, and the console functions most C libraries use instead of it.
- **Memory:** `VirtualAlloc` and the heap functions.
- **A C library:** `ucrtbase.dll` or `msvcrt.dll`, and thread-local variables, which nearly every program built with one has. Until then those are refused with a message.
- **Files:** `CreateFileW`, `C:\` paths, names that are the same in capitals or not.
- **Loading DLLs while running:** `LoadLibrary`, `GetProcAddress`, and the list of DLLs in the process's block.
- **Threads,** and waiting for things.
- **Exceptions,** in place of signals.
- **Windows on the screen,** which Velora has for no program yet.
