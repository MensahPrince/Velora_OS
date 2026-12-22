# Velora in a virtual machine, from one disk

This is branch `feat/single-disk`. To make the disk:

```
$ scripts/make-disk.sh
```

It builds Velora and makes `velora.vdi`, with the boot loader, the kernel and all the files on it. There's nothing to install: a virtual machine with this disk starts Velora, and what you do there stays on it.

| Command | What it makes |
|---|---|
| `scripts/make-disk.sh` | `velora.vdi`, for VirtualBox |
| `scripts/make-disk.sh velora.vmdk` | for VMware |
| `scripts/make-disk.sh velora.qcow2` | for QEMU, GNOME Boxes and virt-manager |
| `scripts/make-disk.sh velora.img` | a plain disk |
| `scripts/make-disk.sh -s 2G` | with 2 GB for files instead of 256 MB |
| `scripts/make-disk.sh --mine` | with the files from your own `fs.img` |

The files are fresh ones, not those in `fs.img`, the disk `cargo run` uses. `--mine` takes those instead, with everything you've left there: whoever you give that disk to gets your keys and passwords too. Making a disk again replaces the old one, and what was on it.

## The virtual machine's settings

| Setting | Value |
|---|---|
| Type | Other, 64-bit |
| Memory | 256 MB |
| Processors | 1 |
| EFI | off |
| Disk | on the **IDE** controller, as the first (primary master) |
| Network | NAT, with an Intel PRO/1000 card |

VirtualBox and VMware need the processor's virtualization (Intel VT-x, AMD-V) turned on in the PC's firmware settings.

## How it works

The disk starts as a boot disk always has. The boot loader's first sector had room for a partition table, which now has one partition, 16 MiB in, holding the ext2 volume. At start-up (`find` in `src/fs.rs`) Velora looks for its files in the Linux partitions of the disk it started from, and then on a second disk, so `cargo run` works as before.

It asks each drive whether it's there first, so a missing one is no trouble.

## Tests

In QEMU, with this as the only disk and an Intel network card: the file, memory, process and user test programs from the VDI, files kept after powering off, a VMDK with 2 GB and a CD drive beside it, and `e2fsck` after every run. The two-disk way passes its tests too, as does `cargo test`.

**Not tried:** VirtualBox and VMware themselves.

## Where it falls short

- **IDE only.** On a SATA or SCSI controller, Velora starts, says it needs its disk on IDE, and has no files.
- **No EFI.**
- **Writing a lot is slow:** about 1.4 MB/s in QEMU once memory is full, with one disk or two.
