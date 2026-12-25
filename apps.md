# Apps from elsewhere

Programs made for Linux can be installed into Velora, from a terminal:

```
apps search calculator
apps install gnome-calculator
apps remove gnome-calculator
apps update
apps list
```

An installed app is started by its name, or from the desktop's menu if it has a window.

They come from **Alpine Linux** (version 3.25), whose programs are made for musl, the C library that Velora has too. The first time, `apps` also gets a small part of Alpine that all of them need, which takes a few seconds and about 10 MB.

## A place of its own

Every source gets a folder in `/apps`, so far only `/apps/alpine`. For the programs in there, that folder is `/`: they find their own libraries in `/usr/lib`, and what they install in `/bin` or `/etc` can't replace anything of Velora's. A second source (Fedora, say) would be next to it, without mixing.

A few things are the same for everybody, and lead out of the folder (`SHARED` in `src/fs.rs`):

- people's files: `/home`, `/root` and `/usb`,
- `/dev`, `/proc`, `/sys` and `/tmp`, in which the desktop has its socket,
- `/etc/hosts` and `/etc/resolv.conf`, for the network.

On Linux this takes mounts, which Velora doesn't have. Here it's a rule of the path lookup, for any process whose root is a folder directly in `/apps`. It isn't a cage: these programs are run by root, and can reach your files like any other program.

## How it works

- **`apps`** (`disk/velocity/src/bin/apps.rs` and `apps.rs`) has Alpine's own `apk` do the work, with `/apps/alpine` as its root. `scripts/get-apk.sh` fetches `apk` and Alpine's keys when Velora is built, and checks their signature. `apk` checks everything that it downloads by those keys.
- **`/apps/bin`** has a link to `apps` for each command that was installed. Under such a name, `apps` changes its root to the source's folder and goes on as that program. Commands that Velora has itself get no link, so `ls` stays Velora's. `apps run NAME` starts the other one.
- **The menu** also looks for `.desktop` files in `/apps/alpine/usr/share/applications`. It notices a new app by itself, but not yet the first ones on a new Velora: then Velocity has to be started again (see `milestones.md`).
- **When something goes wrong:** a set-up that was cut short goes on the next time. An app that doesn't fit on the disk can be removed again, which gives the room back.
- **`mremap`** was missing, without which `apk` copied all it had read for every 4 KB more.
- **The page cache** (`src/cache.rs`) looked through all its pages for each new one, once programs had more than a quarter of the memory mapped. A GTK program does, with its libraries, and never got to open its window.

## What works

Tried in a virtual machine: Python (with its TLS and SQLite), Node, htop, file, and GNOME's calculator, which opens in about 2 seconds, with its menus, and the terminal `foot`, with its search field.

## Starting large apps

An app's program and libraries are read a part at a time, when the app first uses that part, as on Linux. Before, all of it was read at the start: for GNOME's calculator 191 MB, of which it uses less than half.

Until it's touched, a page of a mapped file is only a note in the page table: which file, and which page of it (`src/mapped.rs`). The first touch brings that page and its neighbours from the page cache, or 128 KB around it from the disk. Processes that run the same program share its pages.

Measured in QEMU, with a disk held to the speed of a USB stick (20 MB/s, 400 reads a second), 1 GB of memory, each program told only to say its version or do nothing:

| | First start, before | First start, now | Read, before | Read, now |
|---|---|---|---|---|
| Python | 0.33 s | 0.23 s | 6 MB | 5 MB |
| Node | 4.4 s | 2.3 s | 80 MB | 44 MB |
| GNOME's calculator | 14.9 s | 4.2 s | 191 MB | 80 MB |

The calculator's second start took 13.2 s before, as its libraries alone were more than the page cache may hold there; now it takes 0.2 s. With more memory it was only the first start that was slow.

On a stick as slow as that, typing `velocity` right after the start brings the desktop in about 60% of the time it took. Once Velora has had a moment to read it ahead, there's no difference.

Two older faults came to light, and are fixed: a program that crashed while its files were busy could stop everything for good (its end was dealt with while interrupts were off, so the disk's never came), and memory asked for at an address in the kernel's own map of memory was refused, which ended Node about one start in ten.

What comes with it:

- **A program that runs can't be written to** (`ETXTBSY`), as on Linux, since not all of it may have been read. It can be removed or replaced by another file of its name, which is what installing does.
- **A file that's cut short, or a stick pulled out,** while a program uses it: touching what's gone ends the program with SIGBUS.
- **Read when they're mapped, still:** files mapped to be written to for all to see, as such a page needs its place on the disk first, and the first and last page of each part of a program.

## What's missing

- **Only root** can start them, because only root may change a program's root.
- **Icons:** in Velora's menu, these apps only have a letter.
- **No drawing with the graphics card.** GTK is told to do without (`GSK_RENDERER=cairo`).
- `copy_file_range`, `unshare`, `statx`, `fadvise64` and a few other calls. Programs do without them so far.

## Tests

`hometest` (what leads out of such a folder, and what doesn't), the `mremap` part of `vmtest`, `lazytest` (files read as they're touched: contents, private writes, `fork`, `mprotect`, system calls, files removed or cut short, threads, and programs that can't be written to; it passes on Linux too), and unit tests of the menu's list in `programs.rs`. By hand, in QEMU: no network, set-up cut short at three points, a disk too small for `gcc`, and starting the calculator from the menu. On a copy of a stick: installed, then updated twice; the apps stayed.
