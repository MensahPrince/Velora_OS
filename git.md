# Networking, seventh round: git over HTTPS

`git` works: cloning, fetching and pushing over HTTPS, and everything local. This branch, `feat/git`, builds it, and gives files real modification times, which git depends on.

```
~ # git clone https://github.com/octocat/Hello-World.git
~ # cd Hello-World
~/Hello-World # git log --oneline
```

## Getting it

Run `scripts/build-curl.sh`, then `scripts/build-git.sh`. The first now builds zlib 1.4 too, so `curl --compressed` works. The second builds git 2.56.1 on top of that, static, with `musl-gcc`. Downloads are checked against their published SHA-256 sums. The results, `disk/git` and `disk/git-remote-https`, aren't in git; `build.rs` copies them onto the disk if they're there.

FAT has no links, so the few other names git runs itself by are small scripts in `/usr/local/libexec/git-core`. `less` and `vi` are now files in `/bin` as well, since git starts them by name; before, they existed only inside BusyBox's shell.

## What the kernel needed

- **When files changed.** `stat` always said 0. git compares times to find changed files, so it would have missed any edit that kept the size (`one` to `two`), with no error. Now a file's time changes when it's written, cut short, or mapped shared and writable, and is kept on the disk. `touch` and `utimensat` set it. `ls -l`, `find -newer` and `make` have real dates to go by.
- **`chmod` and `chown`** (six calls). They succeed and change nothing, as on Linux's FAT mounted with `quiet`. git won't make a repository where `chmod` fails.
- **`link` and `symlink`** (four calls) fail with EPERM, as on Linux's FAT, rather than as unknown calls.

## Faster

Two things made git very slow. Both slowed other programs too.

**Files.** The first clone of zlib's 275 files took 38 seconds. Every file operation, even `stat`, mounted the volume again, flushed the drive, and searched the FAT from the start for free space. Now:

- The volume stays mounted, so it remembers where free space is.
- The FAT's and directories' sectors are cached (512 KB). Writes still go straight to the disk.
- The drive's own cache is flushed by `fsync`, `sync`, `reboot` and shutting down, as on Linux, not after every operation.

That clone then took 20 seconds. If Velora is stopped without shutting down, the volume stays marked as in use, as on Linux. It mounts as usual next time.

**`mmap`.** To find free addresses it walked the page tables from the top again for every page already in use. With 40 MB mapped, that was some 10,000 walks per call. Now it's one pass, and picks the same addresses. On zlib's full history (9,889 objects), `git fsck` went from 126 seconds to 7, and the clone without a checkout from 43 to 20.

## How it was checked

- **`timetest`** (new): 22 checks of file times, which pass on Linux too, and 5 more for what's particular to FAT.
- **Local work:** the same script of about 45 git commands (commits, branches, a merge, a rebase, stash, blame, gc, clone, push to a folder) ran on Linux and Velora with the same git. The output was the same, commit ids included, but for three settings git picks for FAT.
- **GitHub:** clones of two repositories, one shallow and one with its full history, then `git fsck`, `fetch` and `ls-remote`. An expired certificate is refused.
- **Pushing:** to a test server on the host, over HTTPS with a password: new branches, a 3 MB file, deleting a branch, cloning it back and pulling. `git fsck` was clean on both sides. Without the server's certificate, or without the password, it's refused.
- **At the console:** `git commit` opens vi, and `git log` shows in `less`.
- **The disk:** `fsck.vfat` on the host found nothing wrong after any of these runs.
- **Everything else:** `cargo test` and all the other test programs pass.

## Where it falls short

- **Still slow with many files:** about 70 ms for each one checked out. Looking a name up reads through its directory from the start.
- FAT keeps times to 2 seconds, and only the last change: `stat` gives it for all three times. A directory's time is when it was made.
- FAT has no executable bit, so git ignores changes to it (`core.filemode` is false), and symbolic links are checked out as plain files.
- Names differing only in case are one file, as on Windows.
- `git@` addresses need `ssh`, which came later (see `ssh.md`). Over HTTPS, pushing to GitHub needs an access token as the password.
- Parts of git written in Perl, Python or Tcl (`git send-email`, `gitk`) aren't built.
