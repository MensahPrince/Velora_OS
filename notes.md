# Notes: left for later

What the work on Windows programs has put off, and why. `milestones.md` has the plan for all of Velora, and `windows.md` how what's there works.

## The rest of files

`C:\` paths, `CreateFile`, `FindFirstFile`, `fopen` and `stat` are done. Left out:

- **`OVERLAPPED`:** reading or writing at a place given with the call. With a file that's easy, and databases want it. Going on while it happens is a much bigger thing.
- **`LockFile`,** and refusing others with the sharing flags. Programs that use a file as a lock will all think they have it.
- **Files mapped into memory** (`CreateFileMapping`, `MapViewOfFile`).
- **`GetModuleFileName`,** which programs use to find files beside them, `GetFinalPathNameByHandle`, `CreateHardLink`, and symbolic links as such.
- **Volumes and free space.** MinGW's `ftruncate`, when built for large files, wants these.
- **`CONOUT$`** opens, but its settings are taken for the keyboard's.
- **`tmpnam`, `_pipe`, `_locking`, `_utime`,** and wide versions of most of C's file functions.
- **`FindFirstFile("*.")`,** for names without a dot, finds everything.

## The rest of `msvcrt.dll`

It has 157 of Microsoft's more than 1,000 names. The others are added as programs ask: a program that needs one is refused with a message that names it.

- **Small and soon:** a plain C program that I built to see what's missing asked for `strtol`, `strtoul` (and the 64-bit ones), `qsort`, `rand`, `strtok`, `tolower`, `isdigit` and its companions, and `_time64`.
- **Reading numbers with a fraction** (`strtod`, `scanf`): exact rounding needs care, as printing did.
- **Maths:** MinGW puts some of it in the program, but not all. `__setusermatherr` does nothing until then.
- **Wide `printf`** (`wprintf`, `swprintf`), and `wmain` programs' `__wgetmainargs`.
- **`%n`** in `printf` is refused, as on Windows now.
- **Other locales and code pages.** There's only C's, and UTF-8.
- **`*.c` in arguments.** Velora's shell expands it already, so this matters only for programs started some other way.

## The rest of threads

Threads, events, mutexes, semaphores, critical sections, `SRWLOCK`, condition variables and MinGW's pthreads are done (see `windows.md`). Left out:

- **`WaitOnAddress`** is in ntdll, but programs ask for it from `api-ms-win-core-synch-l1-2-0.dll`, a name Velora doesn't know yet.
- **Timers** (`CreateWaitableTimer`), **thread pools**, and **calls queued to a thread** (`QueueUserAPC`). Waits that can be interrupted by one just wait.
- **`SignalObjectAndWait`.**
- **Another thread's registers** (`GetThreadContext`), which debuggers and garbage collectors use. Refused.
- **Times:** what ended threads used isn't counted, and the kernel's part isn't told apart.
- **Priorities** are kept and change nothing.
- **C++ and Go programs** haven't been tried. Go also needs completion ports.

## Waiting for exceptions

- `__C_specific_handler` only says "look further", and `SetUnhandledExceptionFilter` only keeps the function. A crash ends the program, as it does now.
- `signal` works for signals a program raises itself. Ctrl+C and crashes don't reach its handlers.

## Bigger, and later

- **`ucrtbase.dll`**, the C library of programs built with newer Visual Studio. It can share most of `msvcrt`'s code, but its `printf` rounds and prints infinity differently.
- **Loading DLLs while running** (`LoadLibrary`).
- **Windows on the screen** (`user32.dll`, `gdi32.dll`). Whether to write those or adapt Wine's isn't decided.

## The machine's readings

The idea: it's the system's job to keep the values that monitoring programs show, and a program only picks them up, instead of each one working them out and burdening the PC. After joining Wi-Fi networks.

1. **Count as things happen.** The kernel already switches programs, hands out memory, and moves frames and disk blocks. Adding to a counter then costs next to nothing. (Today `/proc` walks through all of a process's page tables each time its size is read.)
2. **One page of memory, read-only, that every program can have:** totals for the processor, memory, disk and network. Reading them needs no system call. A number that's odd during a change tells a reader to look again.
3. **One call for the list of processes,** as numbers rather than text.
4. **Slow things only when somebody asks:** temperature and fans. One recent reading serves everyone who asks.
5. **`/proc` stays,** from the same counters, for `top` and `ps`.
6. **A small `stats` program** to show it all, and to measure what it costs against `/proc`.

To look out for:

- Nothing is refreshed while nobody looks, or this becomes the burden itself.
- Very exact readings, of power above all, can give away secrets of other programs. Those are for root, or made coarser.
- It's for watching the machine. A benchmark still has to make the load itself, but its readings cost it less.

## Not certain

- Nothing here has been tried on real Windows. What Wine and Microsoft's documentation disagree on is listed under "Tests" in `windows.md`.
