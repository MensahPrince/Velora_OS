# Windows programs: the first one

Velora now runs a 64-bit Windows program, `winhello.exe`, which prints a line and ends. This is branch `feat/windows`, the second system after Linux to go behind a personality (see `personality.md`). It's for simple text programs only: see the end for what's missing.

## How it works

A Windows program makes no system calls itself. It calls functions in DLLs, and only the lowest of those, `ntdll.dll`, calls the kernel. The numbers of those calls change between versions of Windows, so programs can't depend on them. So Velora has its own DLLs, and its own numbers:

    program -> kernel32.dll -> ntdll.dll -> the kernel

- **`src/personality/windows/pe.rs`** puts an `.exe` or `.dll` (a PE file) in memory, each section with its own protection. That's all it does with one.
- **`src/personality/windows/mod.rs`** starts a program and answers its calls. It maps the program and ntdll, and makes the blocks Windows programs read about themselves: the thread's (TEB, which GS points at), the process's (PEB), and the parameters, with the command line, environment and standard handles.
- **`disk/windows/dlls/ntdll`** gets the program ready, in the program's own address space: loads the DLLs it names, corrects addresses in any that had to move, fills in what's imported, runs each DLL's start, and then the program's. A damaged file can only hurt its own process there.
- **`disk/windows/dlls/kernel32`** has the functions programs call: `GetStdHandle`, `WriteFile`, `ExitProcess`, `GetLastError`, `SetLastError` and `GetCommandLineW`.

The calls are `NtTerminateProcess`, `NtWriteFile`, four for memory, three for reading and ten for files (all below), one that sleeps, and one of Velora's own that finds a DLL and maps it. Velora's DLLs are in `/windows/system32`. Others are looked for beside the program.

A program that needs something that isn't there says so: `winmissing.exe: needs NoSuchFunction from kernel32.dll, which isn't in it`.

The DLLs are in Rust, like the kernel (at first they were in C). They're a Cargo workspace of their own, `disk/windows/dlls`, which `build.rs` builds for Windows with the toolchain's own core library and linker: nothing else has to be installed. `nt` has the types both use. Much of it is `unsafe`, as loading programs and handing out memory have to be, but the loader checks every offset in a file against the image's size, so a damaged DLL usually gets a message and not a crash. The test programs stay in C, since they stand for other people's.

Wine and ReactOS were read to learn how this goes. No code comes from them. Their sources are beside this repository, in `../wine` and `../reactos`, only the parts that matter here (`git sparse-checkout add` gets more).

## Memory

This is branch `feat/windows-memory`.

A Windows program gets memory in two steps. It reserves a range of addresses, in units of 64 KiB, and then commits pages in it, which gives them memory. It frees a range as the unit it reserved. A page table can't say all that, so:

- **`src/regions.rs`** keeps a list, for each process, of which addresses are taken and as what: a program's or DLL's file, or memory it asked for. Linux programs have no such list and don't need one.
- **`src/personality/windows/virtual_memory.rs`** has the calls: `NtAllocateVirtualMemory`, `NtFreeVirtualMemory`, `NtProtectVirtualMemory` and `NtQueryVirtualMemory`. A committed page gets its memory when it's first touched, as on Linux.
- **`heap.rs`**, in ntdll, is the heap, which `malloc` will be made of. Small blocks come from ranges it reserves and commits as needed. Blocks of 512 KiB or more get a range of their own, which goes back when they're freed. A pointer that isn't one of the heap's blocks, or was freed already, is refused.
- **In `kernel32.dll`:** `VirtualAlloc`, `VirtualFree`, `VirtualProtect`, `VirtualQuery`, `GetProcessHeap`, `HeapCreate`, `HeapDestroy`, `HeapAlloc`, `HeapReAlloc`, `HeapFree`, `HeapSize`, `HeapValidate` and `GetSystemInfo`.

Not there yet: guard pages and uncached memory (refused), other processes' memory, `MEM_TOP_DOWN` (accepted, but it changes nothing), and exceptions when a heap is full (`HEAP_GENERATE_EXCEPTIONS`; it returns NULL).

## Reading

This is branch `feat/windows-input`.

- **The waiting and copying** in `read` is now in `src/descriptor.rs`, for both systems. What's left with Linux is its error numbers and restarting.
- **Three calls:** `NtReadFile`, `NtQueryVolumeInformationFile` (only what kind of device a handle is) and one of Velora's own for the console's settings (`src/personality/windows/console.rs`).
- **In `kernel32.dll`:** `ReadFile`, `GetFileType`, `ReadConsoleW`, `ReadConsoleA`, `WriteConsoleW`, `WriteConsoleA`, `GetConsoleMode`, `SetConsoleMode`, `FlushConsoleInputBuffer`, `GetConsoleCP`, `GetConsoleOutputCP` and their setters.

At the end of a file `ReadFile` works and reads nothing. At the end of a pipe it fails with `ERROR_BROKEN_PIPE`. C libraries expect both.

The console is the same terminal Linux programs use, so `console.rs` in kernel32 changes what differs: a typed line ends with CR LF, `ReadConsoleW` gives UTF-16, and Backspace is 8 when a program reads single keys. What doesn't fit in the program's buffer, down to half a character, comes with the next read. Files and pipes are passed on as they are.

Not there yet: reading at a given place in a file or without waiting (`OVERLAPPED`, refused), key and mouse events (`ReadConsoleInputW`), and the cursor, colours and size of the screen other than by escape sequences. The console's code page is always UTF-8.

## Thread-local variables

This is branch `feat/windows-tls`. It's all in the DLLs. The kernel didn't change.

A variable that's one for each thread can be made in three ways:

- **By the compiler** (`_Thread_local`). The file says what the variables start as. `loader.rs` in ntdll makes a copy for the thread, gives each program or DLL that has some a number, and calls the functions the file names for it, before the DLL's own start and again as the program ends.
- **`TlsAlloc`** and its three companions: 1,087 slots, each with a value.
- **`FlsAlloc`** and its three: the same, but each slot has a function that's called with the value when the slot is freed or the program ends. Microsoft's newer C library uses these.

Each thread has its own copy, freed as it ends (see "Threads").

## The C library

This is branch `feat/windows-msvcrt`. `msvcrt.dll` is the C library that programs built with MinGW use. Velora's own is in `disk/windows/dlls/msvcrt`, in Rust, and has 97 functions and variables, of the more than 1,000 in Microsoft's: what C programs need to start, print, read and end.

- **Starting and ending** (`start.rs`): the command line split into `argv` the way Windows programs expect, the environment, `atexit`, `exit`, `abort`, `assert`. Ending through `ExitProcess` still writes out what was printed. `_exit` and `abort` don't, as Microsoft documents.
- **`FILE`** (`stream.rs`): the three standard streams, laid out as Microsoft's, since programs use some of the fields themselves. Output to the console is written at once, other output in blocks of 4 KiB.
- **Line endings** (`descriptor.rs`): C's LF goes out as CR LF and comes back as LF, and Ctrl+Z (0x1A) in a file ends it, unless a program asks for `_O_BINARY`. Velora's shell shows such output as it is, and `| tr -d '\r'` takes the CRs out.
- **`printf`** (`format.rs`, `float.rs`) is Microsoft's: `long` is 32 bits, exponents have three digits, a half rounds up, there are 17 digits and then zeros, and infinity is `1.#INF`. MinGW often puts its own `printf` in a program instead, which works too.
- **Memory, strings, `errno`, `signal`** and C's own locale. Only signals that a program raises itself are handled.
- **In `kernel32.dll`:** critical sections, `MultiByteToWideChar`, `WideCharToMultiByte`, `IsDBCSLeadByteEx`, `Sleep` and `SetUnhandledExceptionFilter`, which only keeps the function. Every code page is UTF-8.
- **In the kernel:** one call, `NtDelayExecution`, for `Sleep`.

The test programs for this are built by MinGW (`dnf install mingw64-gcc`), as other people's are. Without it, `build.rs` leaves them out. What's left for later is in `notes.md`.

## Files

This is branch `feat/windows-files`.

- **Paths** (`path.rs` in kernel32): C: is Velora's whole disk. `C:\a\b`, `C:/a/b`, `..\b` and `\a` all work, and `NUL` and `CON` do from anywhere. What goes to the kernel is always whole: `\??\C:\a\b`.
- **Capitals** (`src/personality/windows/files.rs`): the exact name is tried first, and then any that differs only in capitals. New files keep the name they're given. DLLs beside a program are found this way too.
- **The calls:** `NtCreateFile`, `NtClose`, `NtQueryInformationFile`, `NtSetInformationFile`, `NtQueryDirectoryFile`, `NtFlushBuffersFile`, `NtQueryFullAttributesFile`, `NtDuplicateObject`, `NtQuerySystemTime`, and one of Velora's own for deleting, renaming and changing directory by name.
- **In `kernel32.dll`:** opening, closing, sizes, positions, attributes, times, copying, moving, deleting, directories, `FindFirstFile`, full paths, the current directory and the one for temporary files. Each that takes a name comes in both kinds, W for UTF-16 and A for bytes, which are UTF-8.
- **In `msvcrt.dll`** (148 names now): `fopen` in all its modes, `fseek`, `ftell` and `tmpfile` (`stream.rs`), `_open` and the like (`descriptor.rs`), and `stat`, `rename`, `_mkdir` and `_findfirst` (`files.rs`). `ftell` is exact in text too, where one LF can be one byte of the file or two: it looks at the file again.

"Read-only" is a file nobody has permission to write to. That holds for root as well here, as it does for an administrator on Windows. A new `.exe` gets permission to be run, which Windows doesn't have.

Not there yet: reading and writing at a place given with the call (`OVERLAPPED`), locking parts of a file, mapping files into memory, volumes and free space, and `GetModuleFileName`. `notes.md` has the list.

## Threads

This is branch `feat/windows-threads`. A Windows program can have many threads, which run on all of the processor's cores.

- **What threads wait for** is in `src/waitable.rs`: events, mutexes, semaphores, and threads themselves. Whoever sets an event gives it straight to a thread that waits, so nobody else can take it in between. A thread can wait for one of up to 64 things, or for all of them at once, and then takes all or nothing. If a thread ends with a mutex, the next one to get it is told.
- **The calls** are in `src/personality/windows/threads.rs`, 29 of them: making, ending, stopping and asking about threads, the things above, and sleeping until a number in memory changes.
- **Starting and ending** (`threads.rs` and `loader.rs` in ntdll): a thread gets its stack, its block (TEB) and its copies of thread-local variables, each DLL is told, and all of it is freed at the end, also when another thread ends it. When the program's first function returns, the program ends, whatever other threads do. When its first thread ends some other way, the others go on.
- **Locks inside the program** (`locks.rs` in ntdll): critical sections, `SRWLOCK`, condition variables and `InitOnceExecuteOnce`. They call the kernel only when a thread has to wait.
- **The DLLs' own data** has locks now: the heap, the loader, the slots, and in `msvcrt` each stream, each descriptor and the `atexit` list. `_beginthread`, `_beginthreadex` and `errno` for each thread are there, and `longjmp`.
- **MinGW's pthreads** (`libwinpthread`), linked into a program, work on top of this.
- **`GetProcAddress`** finds functions in DLLs that are loaded already.

Speed, in QEMU with four cores: counting primes with four threads is 2.3 to 3 times as fast as with one. Entering and leaving a free critical section takes about 30 ns, and one thread waking another and being woken again about 45 µs.

Not there yet: timers, thread pools, calls queued to a thread (APCs), reading another thread's registers, and `LoadLibrary`. Priorities are kept but change nothing. `RaiseException` ends the program with a message. There can be about 250 threads in all of Velora. `notes.md` has the list.

## What had to move out of the core

- **Loading a program** is now each personality's (`Personality::load`). Linux's and Velora's own share the ELF one.
- **GS** is each thread's own now, as FS was. `arch_prctl` can set it for Linux programs too.
- **Writing to a descriptor** and waiting for it is in `src/descriptor.rs`. SIGPIPE stayed with Linux.

## A bug this found

A program's first page in a region decided what the page tables above it allowed. If that page was read-only, no page there could be made writable later: the call said it worked, and the write still failed. Any program whose region had no writable data could have met it. Fixed in `elf.rs`.

Another, in Velora's `msvcrt`, came up in the round about threads: writing more than 4 KiB with `fputc` to a stream opened for both reading and writing (`"w+"`) never ended. `winfile.exe` checks that now.

## Differences from Windows

- Ctrl+D ends the input, and Ctrl+Z stops the program until `fg`. On Windows, Ctrl+Z and Enter end the input.
- The console is one handle's worth of terminal: the screen's settings are kept, but change nothing, and escape sequences always work.

- C: is the whole disk, and the only drive. There are no other computers' files (`\\server\...`).
- Nobody can keep others from opening a file: the sharing a program asks for is accepted and changes nothing. A file that's open can be deleted or renamed, and one to be deleted when it's closed is gone from its directory at once.
- Two files can differ only in capitals, if a Linux program made them. A Windows program gets the one it spells right, or else one of them.
- Files whose names have any of `<>:"\|?*` are listed, but can't be opened.
- When a file was made isn't kept on the disk: that's shown as its last change. Hidden and the other attributes aren't kept either, only read-only.
- Every program gets 8 MiB of stack, whatever its file asks for.
- A crash is a Unix signal ("Segmentation fault"), and the exit code a Unix one: the lowest 8 bits, or 1 if those are 0 and the rest isn't. Wine does the same with exit codes.
- A crash in any thread ends the whole program, as on Windows, but `SetUnhandledExceptionFilter`'s function isn't called.
- The time a program used doesn't include threads that have ended, and all of it counts as the program's own, none as the kernel's.
- A missing function ends the program before it starts, as on Windows. (Wine lets it run until the function is called.)

## Tests

- **`wintest.exe`** has 30 checks: the blocks, stack, registers, DLLs (moved, by number, forwarded, in order), protections, and writing. All pass on Velora, and the same file passes under Wine 11.0.
- **`winmemory.exe`** has 67 checks: reserving, committing, freeing, protecting and asking about memory, what's refused, 64 GB reserved at once, and the heap, with 40,000 random changes to it. All pass on Velora. Under Wine 11.0, 63 do. The other four come down to two faults of Wine's: it reports one reserved range as several after a decommit, where its own tests say Windows doesn't, and it can count a block that was made smaller as 16 bytes too large. A copy that allows for just those passes there. `winmemory.exe wrong` gives the calls addresses that are no good.
- **`wininput.exe`** checks reading. All of it passes on Velora: a file (13 checks), a pipe (12), `/dev/null` (5), a closed handle (5), one that's only for writing (2), and 26 on typed lines and single keys. Under Wine 11.0 the typed ones and `/dev/null` pass, and the rest but for two things. Given a bad status block, Wine reads first and loses what it read. And at the end of a pipe that came from a Unix shell it says it worked. Its own tests expect `ERROR_BROKEN_PIPE` from Windows' pipes, which is what Velora gives. The closed and write-only handles weren't tried there.
- **Typed in `tmux`:** accents and emoji, read 1, 5 and 7 units at a time, and written in halves; a background read stopping, `fg`, Ctrl+Z and Ctrl+C in the middle of a read.
- **`winlocals.exe`** has 37 checks on thread-local variables and slots, with `winlocal.dll`, which has variables of its own and has to move. All pass on Velora, and under Wine 11.0. `winlocals.exe end` shows the order things are called in at the end. Wine's is the same, except that it never calls the program's own function then. ReactOS does, after the DLLs', so Velora does too.
- **`wincrt.exe`** has 125 checks on the C library: `printf`, strings, memory, streams and the rest. All pass on Velora, with output to the console, a file and a pipe. It also has parts to run alone: arguments, lines, binary and text input, and seven ways to end. Under Wine 11.0 the arguments, lines and line endings are the same. Eight checks differ there: Wine prints more than 17 digits (three of them), pads `%05.3d` with zeros, has other words for some errors, sets no `errno` for a signal that doesn't exist, and lets a program read from `stdout`. The eighth was a mistake of Velora's, now fixed: `_snprintf` with no buffer says how long the text would be. Wine also doesn't call `atexit` functions when a program ends with `ExitProcess`, and writes out what was printed after `_exit`. None of this could be tried on Windows itself.
- **`winthread.exe`** has 1,253 checks on threads, everything they wait for, the locks and the C library used by several threads at once. All pass on Velora with 1, 2 and 4 cores, beside other tests, and in VirtualBox. Under Wine (Alpine's package) 1,250 do. The other three: the process's times, `ReleaseSemaphore` with 0, which Microsoft documents as an error and Wine allows, and waiting for all of a list that has the same handle twice, likewise. `winthread.exe end HOW` ends in five ways, with the same exit codes on both. 300 such endings lose no memory. `winthread.exe speed` measures.
- **`winpthread.exe`** has 21 checks on MinGW's pthreads. All pass on Velora and under Wine. `winpthread.exe primes` measures.
- **By hand, with several threads:** a crash, a stack overflow, Ctrl+C, stopping and going on, `kill`, and as many threads as there's room for.
- **`winfile.exe`** has 277 checks on files, half of them on Windows' functions and half on C's. All pass on Velora, as root and as an ordinary user. Under Wine, 273 do. The other four: a drive that isn't there is "file not found" (Windows and Velora say "path not found"); cutting off a file that's open only to be read is a bad parameter and not a lack of rights; after changing only a name's capitals, it isn't found; and `fputc` on a stream that's being read works. 50 runs lose no memory and no room on the disk.
- **600,000 file calls with random arguments:** the kernel refuses them or does them. Nothing crashes and no memory is lost.
- **A text file of a million lines** read and written a character at a time: right, in half a second on SATA. (The old IDE disk takes over 30 seconds to write 8 MB under KVM, before this too.)
- **`winwords.exe`**, an ordinary C program that counts words, works the same on Velora and Wine.
- **4 million random numbers** turned into 17 digits: the same as glibc's, but for 325 exact halves, which glibc rounds to even.
- **120 damaged copies of `winlocal.dll`**, with numbers changed in what it says about its variables: 84 are refused with a message, 28 still work, 8 crash or fail a check. Only that process ends, and no memory is lost.
- **150 damaged copies of `winone.dll`**, with a number changed in its tables: 114 are refused with a message, 26 still work, 10 crash or fail a check because what they point to is wrong. Only that process ends.
- **`tests/windows.rs`** gives the kernel damaged files: cut short at every length, and with every header byte changed four ways. It refuses or loads them, goes on, and loses no memory.
- **By hand:** output to a file, a pipe that's slow to be read, and a TCP connection; `kill`, Ctrl+C and Ctrl+Z; two at once, watching GS, beside `threadtest`.
- **Seen once, not explained for certain:** Ctrl+C during `while /wintest.exe spin; do echo again; done` ended the loop only after the program had finished. Most likely it came between two runs, when it goes to the shell alone. It didn't happen again; ending a program itself with Ctrl+C worked every time.
- **All the other test programs** pass, and `cargo test`.
- **Speed:** no clear change. 100,000 round trips between two processes took 1.71 to 1.96 s before and 1.77 to 2.00 s after.

`crashtest` takes over 35 seconds on an IDE disk under KVM, before this too. On SATA it takes 0.3.

## What's missing

Roughly in the order programs will ask for it:

- **More of the C library** (`notes.md` has the list), then `ucrtbase.dll`.
- **Loading DLLs while running:** `LoadLibrary`, and the list of DLLs in the process's block.
- **Exceptions,** in place of signals.
- **Windows on the screen,** which Velora has for no program yet.
