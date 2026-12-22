# SATA disks

Velora only knew the old IDE way to a disk, moving every two bytes through the processor. Virtual machines offer SATA by default, and PCs have had nothing else (or NVMe) for years. This is branch `feat/ahci`.

## What works now

- **SATA disks** on any controller with the standard interface, AHCI (`src/ahci.rs`). The controller moves the data itself (DMA), up to 256 KiB to a command, and the thread that wants it sleeps until the interrupt, so other programs run meanwhile.
- **Either kind.** `src/disk.rs` lists the disks and picks the driver. SATA ones are `/dev/sda` and on in `mount`, as on Linux.
- **Errors.** A command that fails is tried three times. If that doesn't help, the program gets "I/O error" and Velora carries on. (The IDE driver still panics.)
- **Without interrupts** it notices after three commands, says so on the serial port, and watches the disk instead.
- **Only Velora's own volumes.** It used to mount the first ext2 volume it could. Now that it reaches real disks, it needs the label `velora`, which `build.rs` has always given ours. For another: `e2label FILE velora`.

`cargo run` has its files on SATA now, and so should virtual machines (`vm.md`).

## How fast

A 100 MB file, on a machine with 256 MB of memory:

| | Before (IDE) | SATA |
|---|---|---|
| Writing, QEMU without KVM | 3.4 MB/s | 20 MB/s |
| Reading, QEMU without KVM | 3.0 MB/s | 30 MB/s |

And both kinds of disk with this version, in VirtualBox:

| | IDE | SATA |
|---|---|---|
| Writing | 17 MB/s | 290 MB/s |
| Reading | 35 MB/s | 290 MB/s |

Part of that is the page cache (`src/cache.rs`). When it was full, it looked through every page it had for each 32 pages read, to choose which to drop. With a fast disk, that took longer than the disk did. It now drops a sixteenth of the cache at a time.

## Tests

- **Every test program** with the files on SATA, on QEMU's Q35 machine and beside an IDE disk; the file ones on IDE as well; `cargo test`.
- **VirtualBox 7.2,** SATA and IDE: the file test programs.
- **Errors** made by QEMU (`blkdebug`): a read that fails once, reads and writes that always fail, and a failed flush.
- **No interrupts:** a kernel that never lets them through.
- **Disks:** a volume without the label (not changed by a byte), a partition 140 GiB in, a CD drive in between, and no disk at all.
- `e2fsck` found every disk sound.

**Not tried:** any real controller, taking a disk away while it's in use, and a command that never ends.

## Where it falls short

- **One command at a time** on each disk (no NCQ).
- **Disks are found at boot only.**
- **Disks with 4096-byte sectors,** or without 48-bit sector numbers, are left alone.
- **`/dev/sda` can't be opened:** there's no device file for the disk itself.
- **On a real PC,** nothing but the label keeps Velora off the other volumes, and a disk is only read to look for it.
