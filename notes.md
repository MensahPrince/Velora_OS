# Notes: left for later

What the work on Windows programs has put off, and why. `milestones.md` has the plan for all of Velora, and `windows.md` how what's there works.

## Next: files

`fopen` needs files, and files need Windows' paths: `C:\` for the root, `\` for `/`, and names that are the same in capitals or not. This comes first because most programs open something.

- In the kernel: `NtCreateFile`, `NtClose`, file sizes and positions, and listing directories.
- In `kernel32.dll`: `CreateFileW`, `CloseHandle`, `SetFilePointerEx`, `GetFileSizeEx`, `FindFirstFileW`, `DeleteFileW` and the like.
- In `msvcrt.dll`: `fopen`, `fclose`, `fseek`, `ftell`, `remove`, `rename`, and `_open` and `_close`. The descriptors are only 0, 1 and 2 now, and there's room for 20 streams.

## The rest of `msvcrt.dll`

It has 97 of Microsoft's more than 1,000 names. The others are added as programs ask: a program that needs one is refused with a message that names it.

- **Small and soon:** a plain C program that I built to see what's missing asked for `atoi`, `strtol`, `strtoul` (and the 64-bit ones), `qsort`, `rand`, `strtok`, `tolower`, `isdigit` and its companions, and `_time64`.
- **Reading numbers with a fraction** (`strtod`, `scanf`): exact rounding needs care, as printing did.
- **Maths:** MinGW puts some of it in the program, but not all. `__setusermatherr` does nothing until then.
- **Wide `printf`** (`wprintf`, `swprintf`), and `wmain` programs' `__wgetmainargs`.
- **`%n`** in `printf` is refused, as on Windows now.
- **Other locales and code pages.** There's only C's, and UTF-8.
- **`*.c` in arguments.** Velora's shell expands it already, so this matters only for programs started some other way.

## Waiting for threads

There's one thread in a Windows program, so these do nothing or don't lock. All of them must change in the round that brings threads:

- Critical sections in `ntdll` only count. Entering one has to wait.
- `_lock` and `_unlock` are empty, and the streams, descriptors, the `atexit` list and the heap have no locks of their own.
- Thread-local variables need a copy for each thread, freed as it ends.
- MinGW's own `_Thread_local` goes through `libwinpthread`, which wants events, semaphores, threads, `GetProcAddress` and `QueryPerformanceCounter`: about 55 functions in all. C++ programs probably need much the same.
- Go programs need threads, `GetProcAddress`, events, waiting and completion ports.

## Waiting for exceptions

- `__C_specific_handler` only says "look further", and `SetUnhandledExceptionFilter` only keeps the function. A crash ends the program, as it does now.
- `signal` works for signals a program raises itself. Ctrl+C and crashes don't reach its handlers.

## Bigger, and later

- **`ucrtbase.dll`**, the C library of programs built with newer Visual Studio. It can share most of `msvcrt`'s code, but its `printf` rounds and prints infinity differently.
- **Loading DLLs while running** (`LoadLibrary`, `GetProcAddress`).
- **Windows on the screen** (`user32.dll`, `gdi32.dll`). Whether to write those or adapt Wine's isn't decided.

## Not certain

- Nothing here has been tried on real Windows. What Wine and Microsoft's documentation disagree on is listed under "Tests" in `windows.md`.
- If the disk image can't be built, because a DLL or a test program doesn't compile, `build.rs` leaves a blank `fs.img` until the next build that works. It should keep the old one.
