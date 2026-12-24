# Network cards: using whichever one the machine has

Velora should use the network card of the machine it's on, as Linux and Windows do. This is branch `feat/network-cards`, the first step.

- **In a virtual machine,** that's the card the virtual machine imitates. It's always a wired one: the host passes the traffic on through its own card, Wi-Fi or not.
- **On a real machine,** it's the card in it.

## What works now

At boot, Velora looks at what's on the PCI bus and starts the driver for the first network card it knows (`src/net/card.rs`). The rest of the network code doesn't know which it is.

| Card | Where it's found | Driver |
|---|---|---|
| virtio-net | QEMU, as `cargo run` starts it | `src/net/virtio_net.rs` |
| Intel 8254x ("e1000") | QEMU, VirtualBox and VMware, and older PCs | `src/net/e1000.rs` |
| Intel 82574, 82583 ("e1000e") | QEMU, VMware, and some PCs and servers | `src/net/e1000.rs` |
| Intel I219 | Built into PCs with 6th and 7th generation Core | `src/net/e1000.rs` and `src/net/pch.rs`; not tried on a real one yet (`i219.md`) |
| Realtek RTL8168G and H ("8111") | Built into a great many PCs | `src/net/rtl8168.rs`; works on a real RTL8168H, the HP laptop's (`rtl8168.md`) |
| Realtek RTL8139C+ | QEMU, and old PCs | `src/net/rtl8168.rs` |
| Intel Wireless 8265 and 8260 | Laptops of about 2015 to 2018 | `src/net/wifi/`: on a real 8265 the firmware runs and the radio is calibrated, and finding networks is written but untried; there's no joining one yet (`wifi.md`) |

With a card it doesn't know, it says so at boot, with the card's numbers, and has only the loopback.

To try another card, change `virtio-net-pci` to `e1000` in `Cargo.toml`'s `run-args`.

## Tests

With each of the four Intel cards QEMU imitates (82540EM, 82544GC, 82545EM and 82574L): DHCP, 20 MB down and up with the checksums compared, and all the network test programs. Also a card with no driver, and pulling the cable out and putting it back.

**Not tried:** VirtualBox and VMware themselves, and any real card.

## The way to Wi-Fi on a real PC

The PC this is developed on has an Intel Wireless 8265, an Intel I219-V wired port, a SATA disk and UEFI firmware. QEMU can't imitate the Wi-Fi card, so that driver can only be tried on the real one, and Velora has to run there first:

1. **Starting from a USB stick.** Velora has a loader for UEFI now (`uefi.md`), and starts on this PC from a stick (`stick.md`). Secure Boot has to be off.
2. **A disk.** The PC's is SATA, which Velora has a driver for now (`sata.md`), but that's the PC's own disk. So the files are held in memory, loaded with the kernel, and the disk drivers stay off (`stick.md`).
3. **The wired port** (I219-V), a relative of the cards above, to have a network and to see what goes wrong. The driver is written, and waits for its first try (`i219.md`).
4. **The Wi-Fi card:** loading Intel's firmware into it, then commands to it, then scanning.
5. **Joining a network:** 802.11, and WPA2 or WPA3, probably by building `wpa_supplicant` for Velora.
