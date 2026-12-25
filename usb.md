# USB: what it takes

**So far:** steps 1 and 2 of the order below work in QEMU and VirtualBox: Velora says what's plugged in (`usb`). Step 3, sticks: the files on them can be read, and written (branch `feat/usb-write`). Of step 5, hubs work in QEMU (branch `feat/usb-hubs`). On the ThinkPad (2026-12-24) the commands ran, but no drive showed up, neither the stick nor an old hard disk. That was without hubs. With them (second try, the same day) its hub is found, both halves of it, and a slow mouse behind it, but the stick beside the mouse "doesn't answer". Linux uses the same stick in the same port. What Velora did differently is changed now ("The first look", under step 2), and tried on the ThinkPad (third try, 2026-12-24): `/usb` was still empty. It waits for a second stick to compare with.

What follows was a study, before any code (2026-12-24). Linux's and ReactOS's drivers were read as reference only: Velora's own is to be written from the public xHCI and USB specifications, and nothing is copied.

**On the HP (2026-12-24):** `usb` lists all four devices, and the stick that never answered on the ThinkPad (`048d:1234`) is there with its size and partition, plugged straight in. That was a build without the first look and without hubs, so the stick itself is fine. Reading its files there is still to be confirmed.

**With several cores** (branch `feat/usb-cores`, which has `feat/cores` and `feat/usb-write`): in QEMU, three sticks, two of them in a hub, were written at the same time while `coretest` ran three times. All checksums are right, and `fsck.vfat` finds nothing wrong.

## How it's divided

| Layer | What it does | Linux | ReactOS |
|---|---|---|---|
| The controller (xHCI) | Rings in memory, commands, interrupts | about 18,400 lines (`xhci*.c`, without those for special chips) | `usbxhci`, 28,100, and `ucx01000`, 14,100 |
| Devices and hubs | Finds what's plugged in, resets it, gives it an address, reads what it is | about 20,300 (`drivers/usb/core`) | `usbhub3`, 53,800 |
| Sticks | Reads and writes sectors | about 7,600 (`drivers/usb/storage`) | `usbstor`, 4,300 |

Much of that is for what Velora doesn't need yet: sleeping and waking, sound and video (which need steady streams), many streams at once, and chips with faults.

## How the controller works

Everything goes through **rings**: lists in memory of 16-byte entries. One bit in each entry says whose it is, and it changes meaning each time round, so neither side has to ask the other. There's a ring for commands to the controller, one for each direction of each device's connection, and one that the controller fills with what has happened. A write to a "doorbell" register says that there's something new.

## What both do, and Velora will too

- **Take it from the firmware first:** ask, wait up to a second, take it anyway, and switch off the firmware's own interrupts for it. Otherwise both drive it.
- **Wait until it's ready, stop it, reset it,** and only then set it up. Some need a few pages of memory for themselves (scratchpads).
- **Fill in a whole transfer, and hand over its first entry last,** so the controller never sees half of one.
- **An entry's data may not cross a 64 KiB boundary.**
- **Read an event only after its bit says that it's complete,** and tell the controller afterwards how far we got, even if there was nothing.
- **Look the port up in the controller's list** of which ports are USB 2 and which USB 3: one socket is two ports.
- **Give a device time:** Linux waits until a plug has been steady for 100 ms, then 50 ms after the reset, 10 ms after the address.
- **After a failure** the connection is halted: reset it, move past the failed transfer, and clear it in the device too. If a stick loses its place, reset it.
- **Limits for every wait** (5 seconds for a command in Linux).

## Where they differ

| | Linux | ReactOS | Velora |
|---|---|---|---|
| Rings | A circle, which grows if it's full | An endless chain of pieces | A circle of a fixed size: a stick has one command at a time |
| Events | Handled in the interrupt, all under one lock | The interrupt only wakes a later step, which stops after a while and goes on afterwards | The interrupt wakes the thread that waits, as in `ahci.rs` |
| A controller that hangs | Noticed when a command takes too long | Also looked at every 5 seconds, and started anew | Noticed by the limits, and started anew |
| Finding devices | One worker for all hubs | State machines, about 20 files of them | One thread that goes through the steps in order |
| Most in one transfer to a stick | 120 KiB, or 1 MiB with USB 3 | 64 KiB | 64 KiB, which one ring entry holds; more if real sticks show that it pays |
| UAS, the faster way of newer disks | Yes, and off for known faulty ones | None found | Later |
| Known faulty devices | Over 300 entries for sticks and disks | Switches for about 60 faults of controllers | None at first; added when one turns up |

## What to do better

What can be gained is in what's left out, and in the way through the kernel, not in the controller: a stick is far slower than either.

1. **Simple steps in one thread.** Reset, address, descriptions, start: a function for each, in order, with a limit on each. That's most of what the state machines are for.
2. **Fewer copies.** The disk cache's pages could be given to the controller as they are. First through a buffer, as `ahci.rs` does, then measured, and changed only if the copy shows.
3. **Large transfers.** Each command to a stick costs three transfers, whatever its size, so few large ones are faster. Sizes are tried on real sticks.
4. **Fewer interrupts:** one for each transfer, at its end, and none for its parts.
5. **Ready sooner.** Linux waits a second before it uses a new stick. Velora can ask it whether it's ready ("test unit ready"), and wait only if it isn't.
6. **Nothing a device says is trusted.** Lengths and counts are checked before they're used, and tested with wrong ones, without a device, in `tests/`.

## This laptop

The ThinkPad's controller is an Intel Sunrise Point-LP (`8086:9d2f`), with 12 USB 2 ports and 6 USB 3 ones. Linux has a few special cases for it; those seen are for sleeping and for changing roles, which Velora doesn't do.

When looked at, the stick and a slow (1.5 Mb/s) device for input were plugged into a hub, not into the laptop. So **hubs come before keyboards**, and a slow device behind a faster hub needs the controller to be told which hub and port it's behind.

If Velora takes the controller, the firmware can no longer imitate an old keyboard for a USB one. So Velora has a driver for USB keyboards (below). Should it fail on a PC that has no other, `make-stick.sh -n` leaves USB off.

## Order

1. **The controller:** find it, take it over, reset it, rings, one command answered, ports listed.
2. **Devices:** reset, address, descriptions; what's plugged in is listed (`usb`).
3. **Sticks:** reading them, then the files on them (FAT, as nearly all have), then writing.
4. **Keeping files:** a volume of Velora's own on the stick, beside the one it starts from. As with SATA, only a volume named `velora` is mounted, and nothing else is written to.
5. **Hubs, then keyboards and mice,** plugging in and pulling out at any time.
6. **Internet from a phone.**

## Step 1: the controller

`src/usb/`, with a thread for each controller:

- **`ring.rs`:** the rings. They touch no hardware, so `tests/usb.rs` plays the controller's part.
- **`ports.rs`:** which ports are USB 2 and which USB 3, and what a port's register says.
- **`xhci.rs`:** takes the controller from the firmware, resets it, gives it memory, starts it, sees that it answers a command, and reports what's plugged in and pulled out. It's stopped when Velora shuts down.

`dmesg | grep usb` shows it:

    [usb]   00:03.0: 1b36:000d, xHCI 1.0, 4 USB 2 and 4 USB 3 ports, room for 64 devices, 0 pages for itself
    [usb]   00:03.0: ready: it answers after 113 us, interrupts on line 11
    [usb]   00:03.0: port 1 (USB 3): something is plugged in, 5 Gb/s

- **Leaving USB alone:** a file `/etc/no-usb`, or a stick made with `scripts/make-stick.sh -n`, for a PC that has only a USB keyboard.
- **Interrupts** come by message (MSI) or on a line. If none come, the thread looks by itself, ten times a second. MSI-X isn't used, so a controller that has only that is on its line, or watched.
- **Tried in QEMU:** both of its xHCI controllers, two at once, a BIOS and UEFI, plugging in and pulling out, an older kind (EHCI: no driver), and beside the pretend Wi-Fi card. With a kernel changed for it: 2000 commands, which go round the ring eight times; a controller that doesn't answer twice, and is started anew; one that never does, and is given up.
- **QEMU can't show:** firmware that has the controller, one that wants memory for itself, and slow resets.

**The kernel had to move for this.** It was at 2 MiB, and Linux programs are at 4 MiB: it had grown to 16 KiB below that, and with USB the shell no longer started. It's now in the last 2 GiB of addresses, where no program can be, as other systems do it (`.cargo/config.toml`, `new_address_space` in `src/memory.rs`).

## Step 2: the devices

`usb` lists what's plugged in (from `/proc/usb`), and `dmesg | grep usb` says when it came and went:

    Bus 001 Device 001: ID 46f4:0001 QEMU USB HARDDRIVE (storage, 5 Gb/s)

- **`xhci/devices.rs`:** for each device: reset, a place in the controller, an address, then questions: how long its packets may be, what it is, its parts, and its texts. Nothing is switched on in it yet; that's for the drivers.
- **`describe.rs`:** reads the answers. It believes no length and passes on nothing that would do something to a terminal; `tests/usb.rs` gives it every wrong byte.
- **The first look:** at 480 Mb/s a device is asked for 64 bytes before it has an address, reset again, and only then given one. The specification has the address first, but Windows and Linux do it this way, and some sticks are only ever tried with that. It's the likely reason why the ThinkPad's stick (`048d:1234`) didn't answer. Every other try is without it.
- **A device that fails** is tried five times, with 100 ms before the second try and twice as long before each other one, and then left alone. `dmesg | grep usb` says for each try at which step it failed. A command or question that isn't answered is taken back, so the controller and the other devices go on.
- **Why not `lsusb`:** the shell uses BusyBox's own, which reads `/sys`, and Velora has none.
- **Tried in QEMU:** ten kinds of device, at 12 Mb/s, 480 Mb/s and 5 Gb/s, on both controllers; plugged in and pulled out 66 times, more than there are places; one swapped for another within 30 ms. With a kernel changed for it: a command and a question that aren't answered, and 200 refused ones.
- **Not there yet:** PCs of about 2012 whose sockets are on the older controller until they're switched over (Intel's 7 series) aren't handled.

## Step 3, first part: reading sticks

A stick shows up in `/dev/usb` with its partitions, for root only and only to read:

    Bus 001 Device 001: ID 46f4:0001 QEMU USB HARDDRIVE (storage, 5 Gb/s): 40 MiB at /dev/usb/sda, with sda1, sda2

`md5sum /dev/usb/sda1` or `dd if=/dev/usb/sda bs=1M ...` read it.

- **`storage.rs`:** the commands and their wrapper, the list of disks, and reading. A reader hands the controller's thread a request and waits. Reading on from where the last read ended gets 64 KiB at a time.
- **`xhci/sticks.rs`:** switches a stick on, asks what it is, whether it's ready and how large, and does the reads.
- **`src/partitions.rs`:** MBR and GPT.
- **A stick that stops answering or loses its place** is reset and set up from the beginning. If it still says that it's the same one, the read is tried again, and the program that reads doesn't notice. One that was swapped for another is never taken for the old one: reading goes on with an error.
- **Nothing was written** to a stick at this point; that came with the third part.
- **Tried in QEMU:** sticks with an MBR, a GPT and neither, one of 3 TB read near its end, at 480 Mb/s and 5 Gb/s, with checksums compared; two reading at once; a bad sector; pulled out and swapped in the middle of a read. With a kernel changed for it: a stick that falls silent, loses its place, and refuses, during reads that still came out right.
- **Tried in VirtualBox** too, whose stick is stricter: it sends an empty packet before the status if a command without data is said to have some. Both the mistake and the empty packet are dealt with.
- **Not read:** sectors of 4 KiB, CD drives, disks that know only the faster way (UAS; most know both), and all but the first of several disks in one device (card readers with many slots). A card put in later is seen only once its reader is plugged in again.

## Step 3, second part: the files on sticks

They're in `/usb`, by the name of the partition, for as long as the stick is plugged in. Nothing has to be mounted:

    ls /usb/sda1
    cp -r /usb/sda1/Photos ~

- **`src/fat.rs`:** FAT12, FAT16, FAT32 and exFAT, which sticks and cards of 64 GB and up come with. Long names, names in any capitals, dates.
- **`src/usb/files.rs`:** `/usb` itself. Volumes are looked at when somebody looks.
- **Everybody may read.** Changing them came with the third part, below. Programs can't be started from a stick; copy them first.
- **Compared with Linux:** volumes of all four kinds with 157 to 160 files each, broken up on purpose. FAT32 and exFAT read with the same checksums and names as Linux reads; FAT12 and FAT16 with the checksums of what was written. `tests/fat.rs` changes every byte of a volume's structures in 17 ways: nothing hangs or stops Velora.
- **Not there:** NTFS and Linux's own ext4 on sticks, and mapping a file into memory (`mmap`), which few programs insist on.

## Step 3, third part: writing

Files in `/usb` can be made, written, renamed, moved and removed like any others:

    cp -r ~/Photos /usb/sda1
    sync

- **Before pulling a stick out:** wait two seconds after the last change, or type `sync`. What's changed is written once a second.
- **Pulled out too soon,** the stick says so: it's marked as in use before the first change, and unmarked when all is written, so Windows and Linux offer to check it. Files' contents are written first, then the tables, then the directories.
- **Only root may change them,** as nothing on such a stick belongs to anybody. `/dev/usb/sda` itself can still only be read.
- **Owners and permissions aren't kept,** and `chmod` and `chown` there do nothing, without saying so: otherwise `mv` and `cp -p` would complain. There are no links.
- **Names:** `" * : < > ? \ |` aren't allowed, nor a dot or space at the end, which Windows couldn't open. A name that's the hidden short name of another file is refused with "File exists".
- **`src/fat/`:** `change.rs` has the changes, `entries.rs` what directories say, `cache.rs` what's still to be written. Small writes are gathered into commands of 64 KiB.
- **A write that fails** is tried again. If the stick has to be reset for that and might be another one by then, it isn't. A write that keeps failing is an I/O error for the program, or for the next one that writes if it had ended already.
- **Checked with Linux:** the same code, run on the PC, made about 2000 random changes to each of some 250 volumes, of all four kinds and also until they were full. Everything read back right, and `fsck.fat` and `fsck.exfat` found nothing wrong. Linux itself read four of them, over 2000 files, with the same names and contents.
- **Tried in QEMU and VirtualBox,** with the shell's commands: directly and in a hub, two programs at once, a protected stick, a bad sector, and one pulled out in the middle of writing.
- **Not tried on a real stick yet.** The first one should have nothing on it that would be missed.

## Step 5, first part: hubs

They came before writing, because the ThinkPad's stick is behind one. What's in a hub is listed and read like everything else, and messages name its port by the way to it: `5.2.1` is port 1 of the hub in port 2 of the hub in port 5.

- **`hub.rs`:** what hubs say, and how they're asked. It touches no hub, so `tests/usb.rs` plays one.
- **`xhci/hubs.rs`:** switches a hub on and adds its ports to the controller's own. From there on they're treated alike: a request to the hub takes the place of a register. Up to five hubs, one behind the other.
- **A hub reports what has changed** by a transfer that always waits there; it isn't asked again and again.
- **A stick pulled out of a hub in the middle of a read** is noticed by that report. Without it, the read went on for 20 seconds in QEMU, as only the controller's own ports were looked at.
- **What can't be used** in a hub is cut off there, as it might listen at the address that the next new device has at first.
- **Tried in QEMU:** both controllers; five hubs in a row; sticks, mice and hubs plugged in and pulled out, full hubs too, and more often than there are places; a stick, and a hub with one, pulled out during a read. All 157 files on FAT12, FAT16 and FAT32 volumes, behind two hubs, with the right checksums.
- **QEMU can't show:** its hub is an old one, of 12 Mb/s. Faster ones are tried on the ThinkPad only, whose hub (Realtek, `0bda:5411` and `0bda:0411`) has both kinds: it's found, and a mouse of 1.5 Mb/s behind it, which it has to translate for. A stick in it is still to be seen working.

## Mice, keyboards and tablets

A device for input says what its reports look like: which bits are which button or key, and how far it moved. Velora reads that description, so wheels, extra buttons and odd formats work without knowing the model.

- **`src/hid.rs`:** reads the description, and then the reports. It touches no hardware, and touchpads on I2C use it too (`touchpad.md`). `tests/hid.rs` has a real mouse's description among others.
- **`src/hid/keys.rs`:** turns the keys into what an old keyboard would send, so everything above works as before. A held key repeats.
- **`xhci/inputs.rs`:** up to eight reports are always asked for in advance, and read as soon as they come, also while a stick is being read.
- **What's held when a device is pulled out** counts as let go.
- **If a description makes no sense,** the simple fixed format that mice and keyboards also have is used.
- **Tried in QEMU:** a keyboard and a mouse, directly and behind a hub; a tablet; held keys, wheel and buttons; pulled out with a key and a button held, and plugged in again; moving the mouse while a stick is read. In VirtualBox they're recognised with its USB 3 controller.
- **Missing:** the lights on keyboards, gamepads, finer steps for wheels, and controllers older than USB 3, on which VirtualBox puts its mouse and keyboard by default (its old-style ones work instead).

## Trying it

QEMU imitates the controller (two kinds), sticks, hubs, keyboards, mice and a network adapter, so nearly everything can be written and tried there. It's kinder than real hardware: it needs no waiting, and its devices are never faulty. So the ThinkPad is for the end of a step: after 2, after 3 and after 5.
