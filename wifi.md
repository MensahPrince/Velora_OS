# Wi-Fi: what it takes

This is a study, before any code, on branch `feat/wifi`. Linux's drivers and Wi-Fi core, ReactOS, and OpenBSD's driver were read as reference only.

## The two cards

| | ThinkPad 13: Intel 8265 (`8086:24fd`) | HP: Realtek RTL8822CE (`10ec:c822`) |
|---|---|---|
| Linux's driver | `iwlwifi`, about 188,000 lines for every Intel card | `rtw88`, about 167,000 lines, of which 46,000 are this chip's table of numbers |
| Smallest known driver | OpenBSD's `if_iwm.c`: 12,000 lines, for this chip and its relatives | None found |
| Firmware | 2.4 MB file, with two programs: one to calibrate, one to run | 0.2 MB file, one program |
| Tuning the radio | The firmware does it, and hands over the results to give back later | Mostly the driver's work: about 38,000 lines of settings, and many calibration steps |
| Finding networks | One command; the firmware does the rest | One command too, if the firmware has it (Linux checks); otherwise the driver changes channels |
| Choosing the speed | The driver (this firmware can't) | The firmware |
| Encryption | In the chip | In the chip |
| Trying it | Perhaps lent to QEMU, on the PC Velora is written on (below) | Only on the HP, with the stick and a photo |

**ReactOS has no Wi-Fi.** `wlansvc` can open and close a handle, and answers "not implemented" to scanning, connecting and listing networks. It has no driver for a Wi-Fi card, and no WPA.

## Why it's more than the wired port

With a cable, the card is told where the buffers are and frames flow. With Wi-Fi:

1. **Start the card:** power, then load its firmware in pieces, and wait for it to say it's alive.
2. **Calibrate the radio,** and read the card's address and what it may do from its own memory.
3. **Talk to the firmware:** every step from here is a command to it and an answer.
4. **Scan:** listen on each channel for networks.
5. **Join:** authentication, then association, with the exchange kept on one channel meanwhile.
6. **WPA2:** four messages that prove both sides know the password, without sending it, and give the keys. Then the keys go into the card.
7. **Data:** each Ethernet frame gets a Wi-Fi header instead, and back. From here on it's an ordinary card to the rest of Velora: DHCP, DNS, TCP and TLS stay as they are.
8. **Stay joined:** new group keys now and then, a lost network, a speed that suits the signal.

Steps 1 to 4 and part of 8 are each card's own. Steps 5 to 7 are mostly the same for both, so they're written once.

## The Intel card, step by step

From Linux's `mvm/fw.c` and OpenBSD's `iwm_init_hw`, `iwm_auth` and `iwm_run`, which agree:

- **First start:** load the INIT program, read the card's memory, send the antenna and PHY settings, and collect the calibration results.
- **Second start:** stop the card, load the REGULAR program, give the calibration back, then Bluetooth, station, channel, power, country and scan settings.
- **To join:** channel, MAC context, binding, station, then a "time event" that keeps the radio on that channel.
- **When joined:** station and MAC context again, multicast, power, and the share of air time.
- About 25 kinds of command in all. The firmware also needs about 160 KB of Velora's memory for part of itself ("paging").

## Encryption

- **WPA2 with AES (CCMP)** is the goal. The card does the encryption. Velora needs the handshake: PBKDF2, HMAC-SHA1 and AES key unwrapping, which have published test values.
- **TKIP, only for reading.** A router set to "WPA/WPA2 mixed" encrypts what it sends to everybody with TKIP, the old broken one, even for a WPA2 device. ARP requests come that way, and DHCP offers can. `tkip.rs` reads that, and can't send; our own traffic is always in AES. It's tested with published values and a pretend access point, and once with Wireshark's recording of a real network of this kind: it read all 73 such frames. Still to do: tell the router of forged frames, as the standard wants.
- **The handshake is written** (`crypto.rs`, `handshake.rs`), and `join.rs` carries its frames (step 4). It's tested with published values and with a pretend access point (`tests/access_point.py`). Tried once with aircrack-ng's recordings of two real routers too, which aren't kept here: it believed all four handshakes, and gave the same answers as the real laptop, but for header fields that may differ.
- **WPA3** needs elliptic curves, and comes later if at all.
- **Our own, or `wpa_supplicant`?** That speaks to Linux through an interface (nl80211) that would be a big job by itself. WPA2 with a password is small enough to write in Rust.

## Trying it without the stick

QEMU doesn't imitate any Wi-Fi card, but Linux can lend it a real one (VFIO). The ThinkPad's processor can do that; its firmware has it switched off now ("VT-d"; no DMAR table). While the card is lent, the ThinkPad has no Wi-Fi itself, so it needs another way online, such as a phone by USB. Whether this card works well when lent isn't tried.

The handshake and the frames don't need a card at all: they can be tested with published values and recorded frames.

## Firmware files and licences

- Intel and Realtek both allow passing on their firmware unchanged, with their notice. It would be read from the PC Velora is built on, not kept in the repository.
- Their patent licence only covers use with an operating system under an open source licence, and **Velora has no licence file yet**.
- Linux's files for both cards may also be used under the BSD licence. It matters for the Realtek: its 38,000 lines of settings can't be worked out, only taken over, with the notice. Everything else is written from scratch.

## The plan

The Intel card first: its firmware does the hard radio work, a small driver exists to compare with, and it may be possible to try it without the stick. The Realtek after, with steps 5 to 7 already done.

1. **Firmware starts:** loaded, "alive", and the card's own address in `dmesg`.
2. **Scan:** a list of networks with their channel and strength.
3. **The handshake,** as code with tests, no card needed.
4. **Join** an open network or WPA2, and DHCP.
5. **Daily use:** `wifi` commands to list and join, new group keys, joining again after a loss, speed.
6. **The Realtek card.**

At first: 20 MHz channels, 2.4 GHz and simple speeds, so slower than under Linux.

## What could go wrong

- **The firmware stays silent.** It gives few reasons, so this is where most tries will go.
- **Lending the card to QEMU** may not work; then it's the stick each time.
- **The time event and speeds** are where OpenBSD's driver had to be careful too.
- **Radio rules:** channels and power depend on the country. The firmware enforces them on the Intel card; Velora must not work around that.

## Other people's machines

Velora is to run on more than these two laptops, so from the first step:

- **A table of cards,** by PCI number, says which driver and which firmware file each one needs. A new card of a known family should be a new line, and a try on a real one.
- **What a family shares is kept apart from what one chip needs,** and joining a network from both.
- **An unknown card is never touched.** The log gives its numbers, so that whoever has it can report them.
- **Firmware is on the stick,** for every card in the table: without it there's no network to download it with. Later, packages can bring more.

## Step 1: the firmware starts

**Done: it works on the ThinkPad's real card** (2026-12-24, third try).

**First try (2026-12-24):** the card was found, taken over and its clocks started, and then the first 712 bytes of firmware didn't arrive:

    [wifi]  Intel 8265: section 1 for processor 1 didn't arrive: stopped at 0x404000 (causes 20000000, 00000000)

That cause is an error in the card's hardware, and this is the first time the card reads the PC's memory. The likely reason: it's behind a PCI bridge, and a bridge has a switch of its own for passing on what devices ask of memory (bus mastering). Velora turned on only the card's, and UEFI needn't have turned on the bridge's. Linux turns on every bridge on the way.

`Device::enable` (`src/pci.rs`) now does too, for every driver, and logs each bridge that was closed. **That was it,** as the second try showed:

    [pci]   bridge 00:1c.3 kept bus 03 from memory (command 0003): opened

**Second try (2026-12-24):** all the firmware goes in, and then it says nothing:

    [wifi]  Intel 8265: its radio is switched off, by a key or a switch
    [wifi]  Intel 8265: its firmware is in, after 5 ms
    [wifi]  Intel 8265: its firmware doesn't start (causes 08000000, processors 00000003 and 00002849)

The cause is only that the last piece arrived: no "alive", and no error. Compared step by step with Linux, which runs the same file on the same laptop, two things differed:

- **The radio.** Linux finds it switched on, Velora off. Linux starts the setup program with the radio off too, so it shouldn't matter, but that's untried here.
- **The send queues.** Linux gives the card their rings before the firmware; Velora left that for later. It does it now.

**Third try (2026-12-24): alive,** at the first go, and the address is the one Linux gives:

    [wifi]  Intel 8265: its radio is switched off, by a key or a switch
    [wifi]  Intel 8265: its setup firmware is in, after 6 ms
    [wifi]  Intel 8265: its setup firmware is alive

So the radio being off wasn't it. **Most likely it was the send queues:** the rings, or the switch that has queues start by themselves. They weren't tried apart, and that build also asked for a few more causes. The radio still reads as off, which has to be solved before scanning.

What that build has for when nothing is said stays, for other people's cards:

- **The daily program is tried** if the setup one says nothing. If it speaks, the trouble is with that program; if not, with how the card is set up.
- **If the radio is off,** Velora watches the switch (F8 on the ThinkPad), and tries both again when it comes on: three rounds at most, in case the switch reads otherwise while the card is stopped.
- **More is logged** when nothing is said: the card's registers as found and after, which sections it thinks have arrived, whether it receives, and PCI errors.

`dmesg | grep wifi` shows how far it came. All is well if it ends with the card's address:

    [wifi]  Intel 8265 (8086:24fd, subsystem 1010)
    [wifi]  Intel 8265: firmware release/core33::c8e8e144
    [wifi]  Intel 8265: chip 230
    [wifi]  Intel 8265: its setup firmware is in, after 15 ms
    [wifi]  Intel 8265: its setup firmware is alive
    [wifi]  Intel 8265: address ...

Anything else says where it stopped, with the registers that tell why. The card is stopped again after, whichever it is: there's nothing to join a network with yet.

- **`src/net/wifi/mod.rs`:** the table of cards, and the thread that starts one beside the rest of the start.
- **`src/net/wifi/firmware.rs`:** reads Intel's firmware files, and refuses damaged ones.
- **`src/net/wifi/intel.rs`:** the 8000 series: taking the card over, its clocks, a ring for what it says, and copying the firmware in.
- **The table** has the 8265, and its older sisters 8260 and 4165, which should start the same way and need somebody to try.
- **The firmware files** are copied by `build.rs` from the building PC's `/lib/firmware`, with Intel's licence, so they're on the disk and the stick but not in the source.
- **The address** is the one the card was made with. A PC's maker can have put another in its settings, which takes commands to read: step 2.

### Tests

- **A pretend 8265:** QEMU 10.1 can have another program play a PCI card (`vfio-user-pci`). A small one, not in the repository, takes the real firmware file as the card would, checks each section byte for byte, and complains of registers used while the card may doze. It shows that the driver does what it's meant to, not that a real card agrees.
- **What goes wrong:** the management firmware holding on for a while, or for good; no clocks; a piece that never arrives; firmware that stays silent (either program, or both), or says it's unwell; a radio switched on later; the radio switched off; no firmware file; an unknown card. Each is logged, and the shell and the wired network go on.
- **Found on the way:** UEFI had put the card's registers at 448 GB, beyond Velora's map of memory. `memory::map_registers` adds what's missing, for the wired and SATA drivers too. Newer PCs do this; the two laptops don't seem to.
- **A closed bridge:** the pretend card behind one, whose switch was turned off as the kernel started: opened and logged, and the firmware starts. QEMU may let a device through a closed bridge, so this doesn't show that a closed one gives the error above.
- **`tests/wifi.rs`:** firmware files cut short at every length, wrong lengths, and the card's messages.

## Step 2: finding networks

On branch `feat/wifi-scan`. **Works on the ThinkPad's real card** (2026-12-24, first try): the radio's switch, commands, the card's settings, and calibrating the radio. The daily program and the search for networks work there too (2026-12-24, first try): 4.5 seconds, and the same networks as Linux finds on that laptop. It doesn't know the country then.

### The radio's switch

The ThinkPad's radio reads as off under Velora and as on under Linux. The laptop's ACPI tables have the reason. When a system says that it can use the embedded controller, the firmware's method `_REG` calls `WGIN`, which sets two pins of the chipset: `GD12` for Bluetooth and `GE04` for Wi-Fi. Linux has an interpreter for these methods; Velora doesn't.

- **`src/net/wifi/switch.rs`** has a table of machines, by the maker and model in their ACPI tables, with the pin to set: `GPP_E4`, at `0xFDAE05A0`, for this one.
- **Only a machine in the table is touched,** and only if the pin's register says that software sets its level.
- **Other laptops** may need a line of their own. An ACPI interpreter would do it for all of them, and is a big job by itself.

### Commands and settings

- **Commands** go in a ring, with a number that the answer repeats. The scheduler has to be set up for it once the firmware is alive. One is given at a time.
- **The settings the card was made with** come in sections: version, bands and antennas, and an address the PC's maker may have given it instead of its own.
- **Calibrating:** the setup program is told which antennas there are and what to calibrate, and sends its results in many messages. The daily program will be given them back.

On the ThinkPad, `dmesg | grep wifi` has:

    [wifi]  ThinkPad 13, 2nd generation: its radio's pin was 44000200, is 44000201
    [wifi]  Intel 8265: its setup firmware is alive
    [wifi]  Intel 8265: settings 101b: 2.4 and 5 GHz, 2 antennas to send and 2 to receive
    [wifi]  Intel 8265: its radio is calibrated, after 61 ms: 17 results, 27420 bytes
    [wifi]  Intel 8265: address ...

### The daily program

It's started after the setup program, and told what it needs, in Linux's order (`src/net/wifi/daily.rs`):

1. **The rest of itself:** 160 KB stay in the PC's memory, and the card fetches pages of it as needed.
2. **The calibration** the setup program gave, sorted by kind and group of channels.
3. **Its radio, sharing with Bluetooth, a queue and a "station" to search as, heat, power.**
4. **The country's rules:** the firmware keeps them, and says which channels may be used. If the card's settings say it doesn't, theirs are used.

- **If it gives up,** its own report is read from its memory and logged: the error, and the last command.
- **Commands it can do without** (saving up, Bluetooth, heat, power) are left out if they fail, and it's started again.
- **Firmware with other formats** is recognised by its flags, and not told anything.

### The search

- **It only listens,** for 0.1 seconds or more on each channel: access points send a "beacon" ten times a second. Nothing is sent, so nothing can break a country's rules. Asking as well would be faster, and is for later.
- **`src/net/wifi/networks.rs`** reads the beacons: name, channel, strength, and what it takes to join. All of it comes from strangers, so lengths are checked and control characters in names aren't shown.
- **The list** is in `dmesg`, the 30 strongest first, one line for each access point:

      [wifi]  Intel 8265: ready to search. Country: ...
      [wifi]  Intel 8265: searched for ... ms: ... frames, ... networks
      [wifi]   -48 dBm  channel   6  WPA2       home

- **After it the card waits** for what's wished next (step 4). It's stopped when Velora shuts down.
- **Sending power:** a PC's maker can set limits in its ACPI tables. The ThinkPad's have no table of them (`WRDS` is there, and empty; no `EWRD` or `WGDS`), so the card's own and the country's are what counts. Another laptop's may have some.

### Tests

- **The daily commands** are compared, byte for byte, with what a C program makes of Linux's own headers (kept outside the repository). It found a field 4 bytes off.
- **What goes wrong there:** the firmware giving up over a command, needed or not; commands refused; a search that never ends or is broken off; no networks, and 300; damaged beacons, and names made to control the terminal.
- **The pretend card** checks how the scheduler and ring are set up, takes the commands, and has settings in two pieces. It also refuses commands, doesn't answer, never finishes calibrating, has no settings, or sends 700 results, more than there are buffers.
- **The switch:** a virtual PC with the ThinkPad's name in its tables is recognised, and one with another isn't touched. Setting the pin can't be tried there; on the ThinkPad it turns the radio on.
- **`tests/wifi.rs`:** commands, ring entries and settings as bytes, wrong ones too.

## Step 4: joining a network

On branch `feat/wifi-join`. **Works on the ThinkPad's real card** (2026-12-24, second try), and reaches the internet: `ping 1.1.1.1` is answered. It's the first step in which the card sends anything.

**First try (2026-12-24):** it never got as far as the driver. `wifi join` said that the card doesn't take the request. Once BusyBox's shell has asked for the password on a terminal, its `printf` writes line by line, and `/dev/wifi` takes a request only in one write. The tests had missed it, since their output went to a file; now the password is also typed at the virtual PC's screen.

    wifi              how the connection is
    wifi list         look for networks
    wifi join NAME    connect to one (it asks for the password)
    wifi leave        disconnect

`wifi join` ends by saying `Successfully connected to NAME`, or `Failed to connect to NAME:` and why (a wrong password, no such network, no answer...), with exit status 1. Once connected, it also asks for an address by DHCP, and says which it got or that there's none yet. The password isn't kept: after a restart it's asked for again.

### How it's divided

- **`join.rs`** knows what a member of a network says and hears: asking to talk, asking to join, the handshake's frames, then Ethernet frames in Wi-Fi's form and back. It knows nothing of any card, so the Realtek's driver can use it too.
- **`membership.rs`** makes the Intel firmware's commands for that: the channel, the access point, two queues to send by, and time on the channel; then, once it's taken, its number, the share of air time, and the keys.
- **`intel.rs`** carries both. To leave a network, or after losing one, the daily program is started anew, so nothing of the old connection is left in it.
- **`control.rs`** is between that and the rest: `/dev/wifi`, which the `wifi` command (`disk/wifi`) uses, and the frames of `wlan0`.
- **`wlan0` is an interface of its own** beside `eth0`. If both lead out, the cable is used.

### What it does

- **WPA2 with a password, or no password.** The strongest access point of the wanted name is taken. If a password was given, an open network of that name is never joined, and the other way round.
- **All that's sent is encrypted with AES,** by the card. What's sent to everybody may come in TKIP ("WPA/WPA2 mixed" routers).
- **What comes in the clear in a network with a password is dropped,** but for the handshake, and so is a frame whose number isn't a new one. A key that's in use is never installed again.
- **If the connection is lost,** or the card's program gives up, it's joined again, up to five times in a row. After a wrong password it isn't.
- **Only root may write to `/dev/wifi`.**

### What it doesn't do yet

- **Speed:** 54 Mb/s at most, on 20 MHz channels; no 802.11n or ac.
- **Interrupts:** the driver looks at the card at every timer tick, and all the time while there's traffic.
- **Hidden networks, WPA3, protected management frames,** remembering networks, moving to a stronger access point of the same network, and saving power.

### Tests

- **The commands** are compared, byte for byte, with what a C program makes of Linux's own headers, for a 2.4 GHz and a 5 GHz network. So is what goes with each frame that's sent.
- **The pretend card has a router** (kept outside the repository) that checks every frame, decrypts and encrypts, and answers DHCP, ARP and `ping`. Its kinds: AES, mixed, 5 GHz, open, another password, no answer, full, a lost fourth message, new group keys and new keys for all, throwing us out, going silent, and the card's program giving up.
- **`tests/wifi.rs`:** joining from the first frame to the last, frames sent twice, old ones, damaged ones, ones in the clear.
