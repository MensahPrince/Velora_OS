# Networking, fourth round: DHCP and interface settings

Velora's address was fixed at 10.0.2.15, so it only worked on QEMU's own network. This branch, `feat/dhcp`, has it ask for an address at boot, and lets `ifconfig` and `route` show and change the settings.

```
~ # ifconfig eth0
eth0      Link encap:Ethernet  HWaddr 52:54:00:12:34:56
          inet addr:10.0.2.15  Bcast:10.0.2.255  Mask:255.255.255.0
          UP BROADCAST RUNNING MULTICAST  MTU:1500  Metric:1
```

The DHCP client isn't in the kernel. It's BusyBox's `udhcpc`, as on a small Linux system. The kernel got what that needs: packet sockets, the interface ioctls, a routing table and SO_BINDTODEVICE. It was written against Linux's own code, read as reference only (`devinet.c`, `fib_frontend.c`, `fib_semantics.c`, `dev_ioctl.c`, `af_packet.c`).

## At boot

If there's a network card, init runs `/etc/network` beside the shell. It brings `eth0` up and starts `udhcpc`, which stays in the background to renew the lease, and keeps asking if nobody answers. `udhcpc` runs `/usr/share/udhcpc/default.script`, which sets the address, mask and gateway and writes `/etc/resolv.conf`.

- For a moment after the shell starts there's no address yet.
- With no DHCP server, set it by hand: `killall udhcpc`, then `ifconfig eth0 ADDRESS netmask MASK` and `route add default gw GATEWAY`. The name server goes in `/etc/resolv.conf`.
- `/etc/resolv.conf` is no longer on the disk image. `velora` is now 127.0.0.1 in `/etc/hosts`, since the other address can change.

## How it was checked

`disk/iftest.c` has 130 checks in six parts: names, address, flags, routes, packet and device. It changes eth0's settings, and puts them back.

- **On Linux:** all 130 pass, in a network namespace (the command is at the top of `iftest.c`).
- **On Velora:** all 130 pass.
- **On QEMU's network:** 10.0.2.15 comes by DHCP, and `ping google.com` and `wget http://example.com/` work.
- **On another network:** 192.168.50.0/24 on a tap device, with BusyBox's `udhcpd` on Linux and 20-second leases. The server started 12 seconds late, and Velora still got its address. It renewed the lease; when the server was stopped it gave the address up at the end of the lease; and it had one again 2 seconds after losing it, once the server was back.
- **With an address set by hand:** the TCP transfers to and from Linux work as before.
- **Without a card:** no `udhcpc` runs, and the loopback works.
- **Everything else:** `cargo test` and all the other test programs pass.

## Found on the way

A non-blocking `connect` on the loopback could finish before the call returned, so it gave 0 or ECONNREFUSED at once. On Linux it's always EINPROGRESS. `tcptest connect` caught it now and then; since the fix that check has passed in all 15 runs. (Its "a socket connected to itself" fails if the part is run again within a minute, on Linux too: the port is in TIME_WAIT.)

## How it works

- **`src/net/iface.rs`:** the interfaces `lo` and `eth0`, the routing table, the ioctls, and `/proc/net/dev` and `/proc/net/route`. The route with the longest prefix is used, then the lowest metric. A new address, or taking the interface down, drops all its routes; the one to its own network comes with the address.
- **`src/net/packet.rs`:** packet sockets, SOCK_RAW and SOCK_DGRAM. They see frames whether or not the interface has an address.
- **SO_BINDTODEVICE:** the socket hears only that interface, and sends through it without needing a route.
- **Martians:** a packet from outside that claims to be from one of Velora's own addresses, or from 127.0.0.0/8, is dropped, as on Linux.
- A file named `*.script` now counts as executable (FAT has no permission bits).

## Where it differs from Linux

- No netlink, so BusyBox's `ip` doesn't work. Use `ifconfig` and `route`.
- One address per interface, no aliases (`eth0:1`), no reject routes, and the hardware address can't be changed.
- Packet sockets have no filters, no SOL_PACKET options and no SOCK_PACKET type, so `udhcpc -a` (checking by ARP that the address is free) doesn't work.
- There's no `/proc/net/tcp` or `/proc/net/udp`, so no `netstat`.
