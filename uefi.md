# Starting from UEFI

PCs made in the last ten years or so start with UEFI firmware, and many can no longer start the old BIOS way, which was all Velora knew. Now it does both, from the same disk. This is branch `feat/uefi`.

## How it works

- **`uefi/`** is a small loader of our own, a separate Rust program for the firmware to start, with the kernel inside it. It loads the kernel, sets up memory as the BIOS loader does, and says goodbye to the firmware. The kernel is the same one.
- **`src/handoff.rs`** is what it tells the kernel besides that: where the screen is, and where the ACPI tables are. The loader and the kernel are both built from this file.
- **The screen** is the one the firmware set up, at whatever size that is, on any graphics card. Pixels may have red or blue first.
- **`scripts/build-uefi.sh`** makes the loader, `target/BOOTX64.EFI`.
- **`scripts/make-disk.sh`** puts it on the disk, in a FAT partition of 8 MiB between the BIOS loader and the files. The files are where they were.

## What a BIOS had been doing for us

The kernel took some things as given that a BIOS sets up and UEFI firmware needn't. It does them itself now, however it's started:

- **Interrupts:** the timer's was off, so everything that waited stopped for good. The kernel now turns on exactly the ones it uses, and marks PCI devices' as level-triggered.
- **The keyboard controller** is set up from scratch (`init_controller` in `src/task/keyboard.rs`).
- **Powering off** used port numbers known for each emulator, and VirtualBox has another with EFI. `src/acpi.rs` now finds the right one in the firmware's ACPI tables. The old numbers are only for machines without tables.

## Tests

- **All 34 test programs** pass started by UEFI and by a BIOS, in QEMU, with the disks sound after. `cargo test` passes, with a new test for the ACPI tables and one more check for the pixel order.
- **The same disk** starts both ways in QEMU and in VirtualBox 7.2, with the keyboard, network and powering off working. Restarting was tried with UEFI in QEMU.
- **Other machines in QEMU,** with UEFI: 4.5 GB of memory with 4 processors, a virtio screen, a plain memory screen (800x600), and no screen at all.

**A real PC:** started from a USB stick on a ThinkPad (`stick.md`).

**Not tried:** VMware.

## Where it falls short

- **Secure Boot** has to be off: the loader isn't signed.
- **No USB driver.** From a USB stick, the files are read into memory by the loader instead (`stick.md`). A laptop's own keyboard usually works as the old kind; a USB one works only if the firmware imitates that.
- **The screen's size** is the firmware's choice.
- **5-level page tables** (some servers) aren't supported: the loader says so and stops.
- **The pixels of a red-first screen** have only been checked by the test, as none of these machines has one.
