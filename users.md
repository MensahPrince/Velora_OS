# Users and permissions

Programs on Velora can now run as someone other than root, and files' permissions and owners decide who may do what. This is branch `feat/users`.

```
~ # su velora
/ $ id
uid=1000(velora) gid=1000(velora) groups=1000(velora)
/ $ cat /etc/shadow
cat: can't open '/etc/shadow': Permission denied
```

## Using it

- Velora still starts in a root shell, without asking for a password.
- There's one ordinary user, `velora` (1000), with the home directory `/home/velora`. `su velora` becomes it.
- **Neither account has a password yet**, so nobody can log in or `su` to root. As root, `passwd` sets root's and `passwd velora` the other. After that `su` and `login` ask for them.
- `/etc` is on the disk image, so passwords are lost when `build.rs` makes the image afresh.
- Passwords are stored as SHA-512 hashes. BusyBox has to be rebuilt for that (`scripts/build-busybox.sh`); its default, DES, only looks at the first eight characters.

## What's enforced

- **Files:** reading, writing and running; searching each directory on the way; adding to, removing from and renaming in a directory; the sticky bit, as on `/tmp`; and who may `chmod`, `chown` or set times.
- **Set-user-ID and set-group-ID programs** run as their owner or group, which is how `su` and `passwd` work. Writing to such a file takes the bits off. `PR_SET_NO_NEW_PRIVS` turns them off for a process and its children.
- **Signals:** only to one's own processes, except that a shell may continue anything in its session.
- **Only root** may open raw and packet sockets, serve on ports below 1024, change interfaces, addresses and routes, make device files, restart the machine, raise a hard limit, or reseed the random generator.
- **Capabilities:** what root may do is split up as on Linux. A program can give parts of it up (`capset`, the bounding set, `PR_SET_KEEPCAPS`).
- `/proc/<pid>/status` shows a process's ids, groups and capabilities.

## How it works

- `src/cred.rs` holds a thread's ids, groups and capabilities, and every rule about them. The rest of the kernel asks it.
- They belong to a thread, not a process, as on Linux. The C library changes all of a program's threads together.
- A path is checked while it's followed, in `fs::walk`. The way to the current directory isn't checked again.
- Velora's own system calls (`int 0x80`) follow the same rules. Its `spawn` ignores set-user-ID.

## How it was checked

- **`usertest`** (new): 144 checks, the same on Linux and Velora. On Linux it runs as root of a user namespace: `unshare --map-auto -r -n`, on a filesystem of its own.
- **At the console:** `passwd`, `su` with a wrong and a right password, and `login`.
- **As `velora`:** `ping`, local `git` and Neovim work. `git` and `curl` over the network weren't tried as `velora`.
- **Everything else:** all the other test programs and `cargo test` pass, `e2fsck` found the disk sound after each run, and the ext2 fuzzer passed 8 runs of 15,000 steps.

## Where it falls short

- **No login at start.** Whoever is at the keyboard is root.
- **`*at` calls** check the whole path to their directory again, not only what's below it. A program that gave up the right to reach a directory it still has open can use it on Linux, but not here.
- **At most 32 groups** for a process (65,536 on Linux).
- **Not there:** file and ambient capabilities, securebits, user namespaces, ACLs, and Linux's extra rules for links in shared directories (`fs.protected_symlinks`, `fs.protected_hardlinks`).
