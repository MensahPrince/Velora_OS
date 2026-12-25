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
- **The menu** also looks for `.desktop` files in `/apps/alpine/usr/share/applications`. It notices a new app by itself.
- **When something goes wrong:** a set-up that was cut short goes on the next time. An app that doesn't fit on the disk can be removed again, which gives the room back.
- **`mremap`** was missing, without which `apk` copied all it had read for every 4 KB more.
- **The page cache** (`src/cache.rs`) looked through all its pages for each new one, once programs had more than a quarter of the memory mapped. A GTK program does, with its libraries, and never got to open its window.

## What works

Tried in a virtual machine: Python (with its TLS and SQLite), Node, htop, file, and GNOME's calculator, which opens in about 2 seconds.

## What's missing

- **Only root** can start them, because only root may change a program's root.
- **Menus inside GTK programs** don't open: the desktop has no pop-up windows yet. Their icons in Velora's menu are just a letter.
- **`foot`** and others that need `timerfd` or Wayland's `wl_subcompositor`.
- **No drawing with the graphics card.** GTK is told to do without (`GSK_RENDERER=cairo`).
- **Whole libraries are read when a program starts,** not only the parts it uses. From a slow USB stick, a large app's first start will take a while.
- `copy_file_range`, `unshare`, `statx`, `fadvise64` and a few other calls. Programs do without them so far.

## Tests

`hometest` (what leads out of such a folder, and what doesn't), the `mremap` part of `vmtest`, and unit tests of the menu's list in `programs.rs`. By hand, in QEMU: no network, set-up cut short at three points, a disk too small for `gcc`, and starting the calculator from the menu. On a copy of a stick: installed, then updated twice; the apps stayed.
