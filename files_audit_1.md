# Files audit 1

The first audit's files reviewer compared Velora's files, directories and page cache with Linux's (`fs/namei.c`, `fs/readdir.c`, `fs/open.c`, `fs/fat/`). It made 8 findings. Three were fixed with the crashes (`crashes_audit_1.md`, items 2, 4 and 5): `rename` with a long path, eviction during a write, and file sizes FAT can't hold. This file covers the other five, all fixed on branch `fix/files`, and one more bug that testing them turned up.

## How it was checked

`disk/fstest.c` has 53 checks in five parts. `fstest NAME` runs one part.

- **On Linux:** all 53 pass on this Linux machine (on ext4, not FAT).
- **On the old kernel:** every part fails. Two of the failures did real damage: `rmdir(".")` deleted the directory it was run in, and `unlinkat` with an unknown flag deleted the file.
- **On the fixed kernel:** all 53 pass, and so do the other test programs: vmtest, signaltest, polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie and hello. `cargo test` passes too.
- **In the shell:** `mkdir`, `mv`, `cp`, `ls -a`, `rm` and `rmdir` work in BusyBox's shell, and so does job control.

`filetest` expected a directory to list exactly one entry, which matched Velora's old listings but not Linux. It now expects three: the file, `.` and `..`.

## 3. `renameat2` ignored its flags

- **Before:** the flags argument was never read. RENAME_NOREPLACE overwrote the target, RENAME_EXCHANGE replaced it instead of swapping, and invalid flags succeeded.
- **Now** (`file::rename`, `file::exchange`):
  - RENAME_NOREPLACE fails with EEXIST if the target exists.
  - RENAME_EXCHANGE swaps the two names. Both must exist (ENOENT otherwise), a file and a directory may swap, and neither may be inside the other (EINVAL). Linux's FAT driver supports it, but FAT itself has no swap, so it's three renames through a temporary name beside the first. Each is undone if a later one fails. The page cache follows each step, so a descriptor open on either file follows it to its new name.
  - Any other flag, or both together, is EINVAL. That includes RENAME_WHITEOUT, which Linux's FAT driver also refuses.

## 4. Empty paths, and `.`, `..` and `/` as the last part

- **Before:** `with_path` passed an empty path on, and `file::resolve("")` is the current directory. So `rmdir("")` and `rmdir(".")` deleted the directory you were in (if it was empty), and `stat("")` and `open("")` succeeded.
- **Now:**
  - An empty path is ENOENT in every path call (`with_path`), as on Linux.
  - Three calls look at the last part of the path as written, before `resolve` drops `.` and `..` (`file::check_entry_name`):

    | Call | `.` | `..` | `/` |
    |---|---|---|---|
    | `rmdir` | EINVAL | ENOTEMPTY | EBUSY |
    | `unlink` | EISDIR | EISDIR | EISDIR |
    | `rename` (either name) | EBUSY | EBUSY | EBUSY |

## 6. `getdents64`'s `d_off`, and `.` and `..`

- **Before:** `d_off` was a byte offset that restarted with every buffer, while `lseek` on a directory takes an entry index. musl's `telldir`/`seekdir` landed on the wrong entry. Directories also never listed `.` and `..`.
- **Now:**
  - `d_off` is the index of the next entry: the position `lseek` takes to go on after that entry.
  - Every directory lists `.` and `..` first (`file::with_dots`), the root and `/proc` included. Their inode numbers are those of the directories they name, so `.` matches what `stat` reports.

## 7. `rename`'s errors

- **Before:**
  - A missing destination directory was EIO, so `mv a nodir/b` printed "I/O error".
  - A target that couldn't be removed was always ENOTEMPTY, even for a file.
  - Open descriptors on the target had already been cut off from the disk by then, even if the rename then failed.
- **Now:** `rename` checks in Linux's order:
  1. the names (`.`, `..`, `/`);
  2. both parent directories (`file::check_parent`): ENOENT if missing, ENOTDIR if a file;
  3. what's there: a file onto a directory is EISDIR, a directory onto a non-empty one ENOTEMPTY.

  `cache::unlink` now returns what it took out of the cache, and `cache::relink` puts it back if the disk won't remove the file. Its descriptors then go on writing to it. `unlink` itself does the same.

## 8. The small ones

- `unlinkat` with any flag but AT_REMOVEDIR is EINVAL. It used to go ahead and delete.
- `open` of a directory with O_CREAT is EISDIR, and with O_CREAT|O_EXCL is EEXIST.
- `fstat` of `/dev/null` or `/dev/zero` reports a character device, as `stat` of them does. It used to report a regular file.
- A file's name with a trailing slash or `/.` is ENOTDIR for `open`, `stat`, `access`, `truncate`, `unlink` and `rename`, and `open` with O_CREAT can't create a file by such a name (EISDIR). A directory's name may end in a slash.
- **The audit's "plausible, not traced" one is real.** While `cache::unlink` read in a large open file, making room for a page could evict one of the file's own pages it had already read, because the file was still marked as on the disk. That page then read back as zeros once the file was gone. The file's state is now pinned while it's read in (`State::pinned`), and eviction passes it over. A test would need a file bigger than the cache (a quarter of memory), which the 16 MiB test disk can't hold, so this was fixed by reading the code.

## Found while testing: `dirfd` is an int

Calling `renameat2` from C through `syscall()` failed with EBADF on Velora. `syscall()` passes AT_FDCWD (−100) as an `int` through variable arguments, which leaves the upper half of the register undefined. Linux reads `dirfd` as an int and ignores the upper half. Velora compared all 64 bits, so every `*at` call made that way failed. `with_at_path` now uses only the low 32 bits, and so do `renameat2`'s and `unlinkat`'s flags. This is the same mismatch fixed for `select`'s first argument earlier.

## Not covered

- Other syscalls that take a descriptor still read all 64 bits of it. A C program passing one through `syscall()` could hit the same EBADF.
- RENAME_EXCHANGE isn't atomic: if the machine stops between its renames, the first file is left under the temporary name (`NAME.~x0`).
- `lseek(dir, 0, SEEK_END)` gives the number of entries, not Linux's directory size in bytes; nothing reads that as a size.
- `/dev/null` and `/dev/zero` report the terminal's mode (character device, 0620) and no device numbers.
