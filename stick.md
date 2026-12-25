# Starting on a real PC, from a USB stick

Velora starts from a USB stick, without touching the PC's own disk. It runs from memory, or from a second partition on the stick, which keeps what's saved. **It runs on a real PC:** the ThinkPad it's developed on (2026-12-24).

## Making the stick

`scripts/make-stick.sh` makes two things. It only makes files, and never writes to a stick. (For a stick that keeps files, see the next part.)

- **`target/stick/`**: copy what's in it to a stick with a FAT32 partition. Nothing else on the stick changes.
- **`target/stick.img`**: an image to write over a whole stick, which erases it.

Then, on the PC: Secure Boot off, and choose the stick in the firmware's boot menu (F12 on a ThinkPad).

## Keeping files

A stick made with `-k` has two partitions: a small one to start from, and one named `velora` for everything else. Velora runs from the second, so files are still there next time.

```
scripts/make-stick.sh -k /dev/sdX        # makes target/stick.img, as large as that stick
sudo scripts/write-stick.py /dev/sdX     # ERASES the stick, after showing what's on it and asking
```

**A newer Velora** goes on it without losing anything. No root is needed:

```
scripts/make-stick.sh -u /run/media/you/VELORA
cp -r target/stick/* /run/media/you/VELORA/
```

- **Finding it:** the files that go to memory have the partition's number (`/etc/velora-volume`). Velora waits up to 15 seconds for the stick that has it. Without one, it says so and runs from memory, and what's saved then is gone afterwards.
- **Updating** (`src/update.rs`): the next start compares the files it started with to a list of what it put on the stick last time (`/etc/velora-system`). New versions replace the old ones. A file that somebody has changed stays, and what's been deleted from `/root` or `/home` doesn't come back.
- **Saving takes no waiting** (`src/behind.rs`): what's written waits in memory, and a thread takes it to the stick, in the same order. A cheap stick may need a second or more to store something for good, and everything that has to do with files used to stand still for as long. Only `sync`, `fsync` and `poweroff` wait. Linux and Windows do the same.
- **The desktop's programs** are read into memory as Velora starts (`/etc/preload`), so that starting them doesn't wait for the stick either.
- **Pulled out too early:** Velora repairs the volume when it next starts (`ext2.md`). What was saved in the last few seconds may be gone. An update that was cut short is finished.
- **Pulled out while it runs:** programs get "I/O error", and Velora has to be started again.
- **Tried in QEMU:** volumes of 1 and 28 GB, the plug pulled while writing and during an update, no volume, and two such sticks at once. `write-stick.py` was tried on a file full of random bytes. **On the HP** (2026-12-25) a file saved on a real stick was there after switching off and on. The first version froze for seconds with every save; the one that doesn't hasn't been tried there yet.

## How it works

- **The loader** (`uefi/`, built with `--stick`) reads the files from the stick into memory, using the firmware, so Velora needs no USB driver. It reads only the stick it was started from. It checks a checksum and stops with a message if anything's wrong.
- **`FILES.PAK`** is the same volume as `fs.img`, without its empty parts: 68 MB rather than 256.
- **The disks stay out of it.** `disk::init` (`src/disk.rs`) is told that the files are in memory, and returns before the IDE and SATA drivers are started. The volume is `/dev/ram0`.
- **What you save is gone** when Velora stops, unless the stick keeps files. The shell says which it is as it starts.

## What a real PC does differently

- **The old timer (8254) may be switched off,** as it is on many PCs since about 2016. Velora measured its clock with it, waiting without end. Now the wait ends, and the HPET takes over, on the same interrupt line (`settle` in `src/time.rs`). It also takes over if the timer runs but its interrupts don't come.
- **There's no serial port,** which is where Velora's messages went. They're on the screen as it starts now, and `dmesg` shows them later.
- **A crash can only be read off the screen.** It now has the last messages, what happened, and the addresses that lead there, to be photographed. `addr2line -Cfpe target/stick-kernel ADDRESS...` gives their places in the source. `make-stick.sh` keeps that file, so don't make a new stick before reading an old one's crash.
- **The screen is set up before** the keyboard, interrupts and clock, so trouble with those can be seen.

If the last line on the screen is "Velora: starting the kernel", it stopped before it could draw.

## Tests

**On the ThinkPad:** the shell, with the laptop's own keyboard and its 1366x768 screen, all 8 GB of memory, the right date, and `sleep 5` taking 5.00 seconds. The old timer works there, so the HPET wasn't needed. Neovim and the Windows programs run, and `poweroff` switches it off. The network cards have no driver yet.

**On an HP laptop** (2026-12-24): the shell, its own keyboard and 1366x768 screen, 16 GB of memory, `sleep 5` in 5.00 seconds, Neovim and a Windows program. Its network chips are Realtek's (`10ec:8168` wired, `10ec:c822` Wi-Fi). There's a driver for the wired one now: it works: an address by DHCP, and `ping` to the internet (`rtl8168.md`).

**In QEMU:**

- **The PC's disk isn't touched.** A virtual PC had a second disk with a Velora volume on it, which the drivers would have mounted. From the kernel's first message to the end, the disk's counters and its controller's registers didn't change, and neither did its contents. With the ordinary loader the same check does see the disk being used.
- **Without the old timer:** starts, `sleep 2` takes 2.00 seconds, and the timer tests pass. Without the HPET as well, it says that there's no timer.
- **Without a serial port,** at 1920x1080: starts.
- **With 7.6 GB of memory:** starts, and Neovim, git and a Windows program run.
- **A damaged `FILES.PAK`** and a missing one: refused, saying why.
- **All test programs** pass on SATA as before, and `cargo test` does.

`crashtest` fails if there's more than about 700 MB of memory: it fills the disk cache, a quarter of memory, and the volume has no room for that. It does the same on a disk.

## Not there yet

- This laptop's wired port (Intel I219-V): there's a driver, not tried on it yet (`i219.md`). Its Wi-Fi works (`wifi.md`).
