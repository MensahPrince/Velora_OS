# ext2: a filesystem of our own

Velora's disk is now ext2, read and written by our own driver. FAT and the `fatfs` crate are gone. This is branch `feat/ext2`.

```
~ # ls -l /bin/sh
lrwxrwxrwx    1 root     root             8 Dec 22 06:48 /bin/sh -> /busybox
~ # chmod 700 notes; ln -s notes n; mkfifo p; df -i /
```

## What's new for programs

- **Permissions and owners** are kept: `chmod`, `chown`, `umask`, set-group-ID directories. A program needs an execute bit to run. Before, its name decided.
- **Symbolic links, hard links, device files and FIFOs** work. `/dev/null` and the others are now real files in `/dev`.
- **Names** differing only in capitals are different files.
- **Times** are to the nanosecond, and there are three of them. Reading a file doesn't change its access time, as with Linux's `noatime`.
- **Deleted files that are still open** stay on the disk until the last program closes them.
- **Sparse files** take only the room they use, and a file can be far bigger than 4 GiB.
- **Unix sockets** are found by the socket file itself, so by any of its names.

## How it works

- `src/ext2.rs` is the driver. It knows nothing about the kernel, only a disk to read and write, so it also runs on Linux for testing.
- `src/fs.rs` follows paths, links included. `src/cache.rs` keeps files' contents by inode number.
- **Writing back:** a kernel thread writes changes to the disk every 2 seconds. Closing a file no longer does. Once everything is written, the volume is marked clean.
- **A full disk** is reported by the `write` that doesn't fit, not later.
- **The disk image** is 256 MB, made by `mke2fs` and `debugfs` (package `e2fsprogs`) instead of `mkfs.fat` and `mtools`. It takes only as much room on this machine as what's on it. `build.rs` makes it afresh when something on it changes, as before.

## A bug the fuzzer found

When the disk filled up partway through a write into a hole in a file, the blocks already added stayed. They still held whatever had been on the disk there, so the file read back as pieces of deleted files instead of zeros. Now a write that doesn't fit gives back every block it took.

## Speed

| | FAT | ext2 |
|---|---|---|
| Shallow clone of zlib (275 files) | 20 s | 6 s |
| zlib's full history | 20 s, without checking files out | 21 s, with |

These are single runs over the internet, so they're rough.

## How it was checked

- **`exttest`** (new): 112 checks. They pass on Linux too. `exttest full` fills the disk; it was run on an 80 MB one.
- **Fuzzing:** `scripts/ext2fuzz.rs` does random things to the driver and to a simple model of a filesystem, on Linux, and compares them. `e2fsck` checks the disk as it goes. The final driver passed 45 runs of 15,000 steps, on several block sizes and on disks as small as 1 MB.
- **Repairing** (`src/ext2/repair.rs`): a volume that wasn't unmounted is put in order when Velora starts. Whatever can be reached from the root counts, and what's free is worked out anew. Files that have lost their names go to `/lost+found`. For 28 GB with few files it takes about a second in QEMU.
- **Testing the repair:** `scripts/ext2crash.rs` stops the driver at a random point, loses some of the last writes, repairs, and has `e2fsck` look. After more than a thousand such stops `e2fsck` found nothing, and files that had been stored and not touched since were the same.
- **Marked clean only when it is:** the drive is told to store everything before that mark is written, and again after the mark is taken away.
- **Pulling the plug:** Velora was killed while copying files. What had been written 5 seconds earlier was there, and `e2fsck` left a sound disk.
- **Everything else:** `cargo test` and all the other test programs pass, and so do git (local work, GitHub, pushing) and Neovim. `e2fsck` found nothing wrong with the disk after any of those runs.

Three checks changed because they were about FAT: `crashtest` now finds the largest file size instead of assuming 4 GiB, and `timetest` lost its FAT part.

## Where it falls short

- **No journal.** If Velora stops without shutting down, up to about 2 seconds of changes can be lost. If the power goes at the very moment a file is being replaced by a new version, both can be: the repair can't tell what was meant.
- ~~Everybody is root, so permissions are kept, but only the execute bit stops anything.~~ Enforced since `users.md`.
- **Big directories** are searched from the start; there's no index.
- **Not supported:** ext3 and ext4 features, extended attributes and ACLs, quotas, and mounting a second disk.
