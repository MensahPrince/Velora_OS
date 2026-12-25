# `velofetch` and the battery

Type `velofetch` to see which system this is, on what PC, and how it's doing, beside Velora's sign:

    System     Velora OS 0.1.0 x86_64
    PC         LENOVO ThinkPad 13 2nd Gen
    Up for     1 hour, 42 minutes
    Processor  Intel Core i5-7200U (4 cores)
    Memory     ...
    Battery    98% (charging, full in 9 min)

It's meant for every PC, so there's no list of models anywhere. It asks in the ways that PCs have in common, and leaves out what a PC doesn't have or tell: a desktop PC has no battery line, and a laptop with two batteries has two. In a narrow window the sign is left out. Into a file or a pipe it writes no colours, and neither does it with `NO_COLOR` set.

## Where it's from

- **The PC's name:** the firmware's SMBIOS tables (`src/smbios.rs`). With UEFI the loader says where they are, and with a BIOS they're searched for. Many makers leave in texts such as "To Be Filled By O.E.M."; the board's name is shown then.
- **The battery:** the firmware's programs in the ACPI tables (`src/aml.rs`), which every laptop maker writes for its own hardware. All of them answer the same questions: `_STA` (is there one), `_BIX` or the older `_BIF` (what it is and holds), `_BST` (how it is now). `src/aml/battery.rs` reads the answers, in mWh or mAh.
- **The embedded controller** (`src/ec.rs`): a small processor on a laptop's board, which most of those programs have to ask. They all speak the same way, at ports that the tables name.

One kernel thread asks every five seconds (`src/battery.rs`). What it was told last is in files with Linux's names, so Linux programs find them too:

    /sys/class/power_supply/BAT0/capacity, status, uevent, ...
    /sys/class/power_supply/AC/online
    /sys/class/dmi/id/sys_vendor, product_name, ...
    /sys/class/graphics/fb0/virtual_size

There's nothing else in `/sys`.

If asking the firmware ever makes trouble on a PC, make a file `/etc/no-battery`, and it isn't asked.

## Not there yet

- Tablets and a few laptops whose battery isn't told of by these programs, but is on an I2C bus of its own (Microsoft's Surface, for example), and very old ones with a "smart battery" (`ACPI0002`).
- Warnings when it's nearly empty, and the battery on the desktop's bar: with step 4 of `velocity.md`.
- The graphics card's name.

## Tests

- **A real laptop's tables, on Linux** (the ThinkPad 13's), with a pretend embedded controller that held what Linux had shown: the same 98%, 21.73 of 22.09 Wh, 42.01 Wh when new, 12.909 V, and 2.401 W. That laptop's programs mostly read the controller through memory. Few of its commands go through the ports.
- **The controller's ports** (`src/ec.rs`): one that's slow, loses commands, never answers, or isn't there.
- **VirtualBox,** which passes the laptop's own battery on: right, at 100% and full.
- **QEMU** with made-up batteries (`-acpitable`): in mAh with a current below 0, in mWh, one that comes and goes, one that's not in this model, and one whose answers make no sense. This found a mistake: a number that a list only names was taken for 0.
- **QEMU without a battery,** and started by UEFI, on the text screen and in a window.
- **`velofetch` on Linux** with the files of made-up PCs: one put together by hand, one with three batteries, and one that tells nothing.
- **Not tried yet:** a real PC running Velora, so also not the controller's ports on real hardware.

## A crash at boot, found on the way

Rarely, Velora stopped just as it had started, with "nothing to run while a thread sleeps". The thread that starts Velora becomes the first core's idle thread, which a core runs when there's nothing else. Between the other cores joining in and that moment, another core could take it, and the first core was left without one. It has been so since Velora uses all cores. That thread now stays on its core (`src/scheduler/mod.rs`). With that moment made longer, 10 of 10 boots crashed before, and none of 10 after.
