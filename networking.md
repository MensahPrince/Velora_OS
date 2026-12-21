# Networking, first round: virtio-net and ping

(This is how it stood after the first round. UDP and TCP came next: see `udp.md`, `tcp.md` and `dhcp.md`.)

Velora had no network. This branch, `feat/net`, adds a network card driver, IPv4 with ARP and ICMP, and the two kinds of IPv4 socket `ping` uses. BusyBox's `ping` now works, to Velora itself, to QEMU's gateway, and out to the internet:

```
~ # ping -c 3 1.1.1.1
PING 1.1.1.1 (1.1.1.1): 56 data bytes
64 bytes from 1.1.1.1: seq=0 ttl=255 time=31.595 ms
...
3 packets transmitted, 3 packets received, 0% packet loss
```

Velora also answers ARP and pings from other machines on its network. Like the rounds before it, this was written against Linux's own code, read as reference only (`drivers/virtio/virtio_pci_legacy.c`, `drivers/virtio/virtio_ring.c`, `drivers/net/virtio_net.c`, `drivers/pci/`, `net/ipv4/af_inet.c`, `arp.c`, `icmp.c`, `ip_output.c`, `ping.c`, `raw.c`, `ip_sockglue.c`, `kernel/time/itimer.c`).

New syscalls: `getitimer` (36), `alarm` (37) and `setitimer` (38). BusyBox's `ping` paces itself with `setitimer` and SIGALRM. `socket(AF_INET, ...)` and the other socket calls now reach IPv4 sockets as well as Unix-domain ones.

## How it was checked

`disk/nettest.c` has 175 checks in five parts: timers, create, ping, raw and route. A sixth part, wire, pings QEMU's gateway over the card, so it runs only when named. `nettest NAME` runs one part.

- **On Linux:** all 175 pass. Raw and ping sockets need privileges, so the test runs in a user and network namespace set up with Velora's addresses: lo, plus a dummy eth0 with 10.0.2.15/24 and a default route through 10.0.2.2:
  ```
  unshare -rn sh -c 'ip link set lo up; ip link add eth0 type dummy;
    ip addr add 10.0.2.15/24 dev eth0; ip link set eth0 up;
    ip route add default via 10.0.2.2;
    echo "0 0" > /proc/sys/net/ipv4/ping_group_range; ./nettest'
  ```
  The first runs showed that several of my expectations were wrong, and Velora now does what Linux does:
  - Raw and ping sockets start with SO_REUSEADDR on (their protocol entries have INET_PROTOSW_REUSE). So two ping sockets can bind the same identifier unless one of them turns it off.
  - A raw socket for protocol 0 is EPROTONOSUPPORT, not a wildcard.
  - What a socket sends has DF set but still gets an identification (its IP_PMTUDISC_WANT sets `ignore_df`). The kernel's own echo replies and errors go without DF.
  - A whole packet sent through IP_HDRINCL with DF set and identification 0 keeps 0.
  - `nanosleep` cut short by a signal writes the time left to `rem`. Velora never did, so a sleep loop under a repeating timer never ended.
- **On the old kernel** (main before this branch): 13 checks pass, and only by accident (zeroed structures, or none of the calls that exist). 67 fail, and then it dies of SIGSEGV in the ping part, using what a failed `recvfrom` left behind.
- **On the fixed kernel:** all 175 pass, and `nettest wire` passes against QEMU's gateway.
- **From outside:** a Python peer (`peer.py`, not in the repo) joins Velora's network through QEMU's UDP socket backend (`-nic socket,udp=...`). It pretends to be 10.0.2.2: it asks for Velora's MAC by ARP, pings it, and checks the reply's addresses, identifier, sequence, data and checksums. It also checks that a ping to the subnet's broadcast address gets no answer. Everything passed.
- **The interrupt:** with the network thread's polling slowed to every 5 seconds, ping replies still come back in milliseconds, so it's the card's interrupt (IRQ 11 under QEMU) that wakes the thread.
- **Everything else:** `cargo test` and all 23 other test programs pass. One check of signaltest ("SIGSTOP, two threads: runs on after SIGCONT") fails now and then, on main too, so it isn't this branch's. It's listed under known bugs in `milestones.md`.

## How it works

- **PCI** (`src/pci.rs`): configuration space through ports 0xCF8/0xCFC. `scan()` lists every function on every bus. A device's BARs, its interrupt line, and turning on I/O and bus mastering.
- **virtio-net** (`src/net/virtio_net.rs`): the legacy virtio-PCI interface through I/O BAR0, which QEMU's `virtio-net-pci` offers.
  - Start-up follows the spec's order: reset, ACKNOWLEDGE, DRIVER, features, queues, DRIVER_OK. Velora asks only for the MAC (NET_F_MAC) and the link status (NET_F_STATUS).
  - Each queue is in physically contiguous pages (`memory::allocate_contiguous`), laid out as the legacy vring: descriptors, then the available ring, then the used ring at the next page.
  - Each receive buffer is a 10-byte virtio_net_hdr and a 1536-byte frame buffer, chained, since a legacy device without ANY_LAYOUT wants the header in a descriptor of its own. 32 transmit buffers are used the same way.
  - The interrupt handler only reads the ISR (which also acknowledges it) and wakes the network thread. It takes no locks.
- **The network thread** ("net" in `ps`): takes frames from the card, then up to 256 packets from the loopback queue, then ARP's timers, then sleeps. It wakes on the card's interrupt or every 50 ms.
- **The network** is fixed, as QEMU's user networking gives it: 10.0.2.15/24, gateway 10.0.2.2. There's no DHCP.
  - Routes: 127.0.0.0/8 and Velora's own address go over the loopback (MTU 65535), the subnet and broadcasts go straight out, and everything else goes to the gateway.
  - ARP answers requests for Velora's address and learns from them. A packet waiting for an address is held, the request is sent up to 3 times a second apart, and then the packet is dropped.
- **IPv4 in:** the header, its checksum and its lengths are checked, and fragments dropped. Raw sockets get a copy first. ICMP echo requests are answered, but not when sent to a broadcast address. Echo replies go to the ping socket with that identifier.
  - A UDP datagram is answered with port unreachable, since there are no UDP sockets yet. One with a bad checksum, or sent to a broadcast address, is dropped instead, as Linux does.
  - A protocol no raw socket took gets protocol unreachable. Errors quote up to 548 bytes of the packet and are never sent about an ICMP error, a broadcast or a packet from 0.0.0.0, as `icmp_send`.
  - TCP is dropped.
- **Sockets** (`src/net/inet.rs`), a new kind of open file (`file::Object::Inet`):
  - **Ping sockets** (SOCK_DGRAM, IPPROTO_ICMP), as `net/ipv4/ping.c`: only echo requests can be sent, and the kernel puts in the socket's identifier and the checksum. The identifier comes from `bind`, or the next free one on the first send. What's received has no IP header.
  - **Raw sockets** (SOCK_RAW, any protocol but 0), as `net/ipv4/raw.c`: what's received includes the IP header. With IP_HDRINCL (always on for IPPROTO_RAW) the program sends the header too, and Velora fills in the length, checksum, source and identification, where `raw_send_hdrinc` would.
  - Both kinds take `bind` and `connect` (AF_UNSPEC disconnects) with Linux's checks. They also take `sendto`/`recvfrom`, `sendmsg`/`recvmsg`, `read`/`write`, MSG_PEEK, MSG_TRUNC, MSG_DONTWAIT, poll, epoll and FIONREAD.
  - Options with Linux's rules: IP_TTL, IP_TOS, IP_HDRINCL, ICMP_FILTER, SO_BROADCAST (EACCES without it for a broadcast), SO_RCVBUF/SO_SNDBUF (doubled), SO_TYPE/SO_PROTOCOL/SO_DOMAIN/SO_ERROR. A few others are stored and read back.
  - TCP and UDP sockets are EPROTONOSUPPORT, and SEQPACKET is ESOCKTNOSUPPORT.
- **Interval timers:** each process has ITIMER_REAL, ITIMER_VIRTUAL and ITIMER_PROF, with Linux's checks.
  - ITIMER_REAL is checked on each timer tick and sends SIGALRM (si_code SI_KERNEL), then starts again by its interval. A timer that's due but hasn't fired reads as 1 µs left.
  - `alarm` rounds to the nearest second and never returns 0 for a pending alarm.
  - `fork`'s child has no timers, and `execve` keeps them.
- **A fix along the way:** the copy-on-write share counts (`memory::SHARES`), a 1 MiB static, are now in frames allocated at boot. The network code had made the kernel's image long enough to reach 0x400000, where programs load, so `/busybox` failed to load (ENOEXEC) and the shell couldn't start.

## Where it differs from Linux

- No fragmentation or reassembly: a packet bigger than the MTU is EMSGSIZE, and fragments are dropped.
- No UDP or TCP sockets. TCP segments are dropped without a reset.
- ICMP errors aren't reported to the sockets they concern (no IP_RECVERR, no ECONNREFUSED), and no control messages are delivered (IP_RECVTTL, timestamps).
- No rate limiting of ICMP errors.
- The address is fixed: no DHCP, and no `ifconfig`/`ip` (their ioctls and netlink).
- ITIMER_VIRTUAL and ITIMER_PROF are kept and read back but never count down. ITIMER_REAL starts again as soon as it fires, not when the signal is taken.
- Identifications come from one counter, not Linux's per-destination generator.
- Only the legacy virtio interface, one card, and no offloads (checksums, segmentation, merged buffers).

What's left for networking and the rest is in `milestones.md`.
