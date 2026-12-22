# inotify

A program can ask to be told when files and directories change, instead of looking again and again. Editors and file managers use it: with it, Bastion's file tree shows files that other programs make and delete. This is branch `feat/inotify`, on top of `feat/go`.

## How it works

- **`src/inotify.rs`** has the instances, their watches and the events waiting to be read. Watches go by inode number, so they stay with a file when it's renamed.
- **`src/file.rs`** says what happens to files as it does it: opening, closing, making, removing, renaming, and changing attributes or size.
- **Reads and writes** are reported once for each system call, by `src/personality/linux/mod.rs`, however many pieces the kernel does them in.
- **An open file is reported by the name it has now.** A table of the places of open files is kept up to date by `rename` and `unlink`.
- **With nobody watching,** all of this comes down to looking at one counter, apart from the table of places.

It works with `poll`, `epoll` (edge-triggered too), blocking reads and FIONREAD, and has Linux's limits: 16384 events waiting, 8192 watches, and 128 instances for each user.

## Tests

- **`inotifytest`**, new, has 109 checks in eight parts: the calls and their errors, events for files, names and directories, files that are renamed or removed while open, reading, waiting, and losing events. It passes on Linux and Velora. `inotifytest NAME` runs one part.
- **Bastion:** with its file tree open, a file and a directory made by another program appeared, and the file went away again when it was removed.
- **Everything else:** all the test programs and `cargo test` pass, and `e2fsck` found the disks sound.

## Where it falls short

- **Running a program** isn't reported (on Linux that's opening and reading it).
- **Programs' own changes through `mmap`** aren't reported, as on Linux.
- **The 8192 watches** are for everybody together, where Linux counts each user's.
- **A directory removed while it's open** ends its watch at once; on Linux that waits for the last close.
- **In /proc** a watch can be made, but nothing is ever reported.
