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
| `scripts/make-disk.sh -s 20G` | with 20 GB for files instead of 4 GB (256 MB on a plain disk). Except for a plain disk, the file only takes the room that's in use |
| `scripts/make-disk.sh --mine` | with the files from your own `fs.img` |

The files are fresh ones, not those in `fs.img`, the disk `cargo run` uses. `--mine` takes those instead, with everything you've left there: whoever you give that disk to gets your keys and passwords too. Making a disk again replaces the old one, and what was on it.

## The virtual machine's settings

| Setting | Value |
|---|---|
| Type | Other, 64-bit |
| Memory | 256 MB; 1 GB for Neovim with many plugins (`bastion.md`) or large apps (`apps.md`) |
| Processors | 1 |
| EFI | on or off (`uefi.md`); Secure Boot off |
| Disk | on a **SATA** (AHCI) controller; IDE works too, but is much slower |
| Network | NAT, with an Intel PRO/1000 card |
| Graphics | VBoxVGA or VMSVGA in VirtualBox, for the large screen (`framebuffer.md`); elsewhere, any |

VirtualBox and VMware need the processor's virtualization (Intel VT-x, AMD-V) turned on in the PC's firmware settings.

## How it works

The disk starts as a boot disk always has. The boot loader's first sector had room for a partition table, which now has two partitions: a small one 8 MiB in, which UEFI firmware starts from (`uefi.md`), and one 16 MiB in, holding the ext2 volume. At start-up (`find` in `src/fs.rs`) Velora looks for its files in the Linux partitions of the disk it started from, and then on a second disk, so `cargo run` works as before.

It asks each drive whether it's there first, so a missing one is no trouble. Since the SATA driver (`sata.md`) it looks on every IDE and SATA disk, and only uses a volume labelled `velora`, as these are.

## Tests

In QEMU, with this as the only disk and an Intel network card: the file, memory, process and user test programs from the VDI, files kept after powering off, a VMDK with 2 GB and a CD drive beside it, and `e2fsck` after every run. The two-disk way passes its tests too, as does `cargo test`.

In VirtualBox 7.2, with the disk on SATA and on IDE: the file test programs, and `e2fsck` after.

**Not tried:** VMware itself.

## Where it falls short

- **No SCSI, NVMe or virtio disks.** Velora starts, says it has no disk, and has no files.
- **IDE is slow** once memory is full: a few MB/s in QEMU. SATA is many times faster (see `sata.md`).
