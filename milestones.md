# Milestones: what's left

Where Velora stands, and what's still to do, roughly in the order each piece needs the one before it. Each round goes as before: Linux's code read as reference only, a test program checked on Linux first, and then a log (`networking.md`, `neovim.md` and the others).

## Done so far

- Boot, paging, heap, interrupts, preemptive scheduling, ring 3, isolated address spaces.
- Linux's syscall interface: static, static-PIE and dynamically linked musl programs.
- Files (ext2 with a page cache), `/proc`, processes and threads, copy-on-write `fork`, signals, job control, the terminal, pipes.
- epoll and eventfd, Unix-domain sockets, descriptor limits, `getrandom`.
- BusyBox as the shell, and Neovim.
- Networking, first round: PCI, virtio-net, ARP, IPv4, ICMP, ping and raw sockets, interval timers. `ping` works (see `networking.md`).
- Networking, second round: UDP sockets, DNS and `/etc/hosts`. `nslookup`, and names in `ping`, work (see `udp.md`).
- Networking, third round: TCP, our own. BusyBox's `wget`, `nc` and `httpd` work (see `tcp.md`).
- Networking, fourth round: DHCP with BusyBox's `udhcpc`, `ifconfig` and `route`, packet sockets (see `dhcp.md`).
- Networking, fifth round: netlink, so `ip` works, several addresses on an interface, and `/proc/net/tcp` and the like for `netstat` (see `netlink.md`).
- HTTPS: `curl` with mbedTLS and Mozilla's certificates, and a real `vfork` (see `https.md`).
- `git` over HTTPS, and files' modification times (see `git.md`).
- ext2 as the root filesystem, with our own driver: permissions, owners, links, device files, FIFOs, and write-back every 2 seconds (see `ext2.md`).

## Where we are

ext2 replaced FAT on 2026-12-22 (branch `feat/ext2`). Files have permissions and owners now, but everybody is still root. The networking parts left, below, are for when something needs them.

## Known bugs

- **signaltest's "SIGSTOP, two threads: runs on after SIGCONT"** fails about one run in five to eight, on main too (seen 2026-12-21, while testing networking). A process stops while a second thread is blocked in `read` on a pipe. After SIGCONT it sometimes doesn't exit in time: the blocked thread seems not to be woken, or misses its byte. A race in how a stop and continue reach a thread sleeping in a syscall.

## Networking

1. **More TCP**, when something needs it: SACK and timestamps (faster recovery from losses), urgent data, buffers that grow, SYN cookies. See the end of `tcp.md`.
2. **More netlink**, when something needs it: address lifetimes, other routing tables and rules, route metrics. See the end of `netlink.md`. Also, on the loopback, `connect` returning only once the listener has the connection, as on Linux.
3. **IP details:** fragmentation and reassembly, the error queue (IP_RECVERR, MSG_ERRQUEUE), control messages (IP_RECVTTL, IP_PKTINFO, SO_TIMESTAMP), rate limiting of ICMP errors, and multicast.
4. **More network programs:** `ssh` (for `git@` addresses too), and HTTP/2 for `curl`, which needs nghttp2.
5. **IPv6**, perhaps: neighbour discovery, ICMPv6 and SLAAC.
6. **Other cards and real hardware:** virtio's modern interface (MSI-X), then e1000 (QEMU's default, and common real hardware), then perhaps an RTL8139 or Intel's newer cards. Wi-Fi is a separate project of months (firmware, 802.11, WPA), and is a long way off.

## Terminal apps

- **ptys:** `/dev/ptmx` and `/dev/pts`, for Neovim's `:terminal`, `script`, and a terminal multiplexer.
- **inotify**, so Neovim and others notice files changing.
- **flock and fcntl locks**, which some programs (and Neovim's swap files, partly) use.
- **More of the terminal:** 256 colours and true colour (a framebuffer console instead of VGA text), underline, mouse reporting, and a clipboard (OSC 52).
- **signalfd and timerfd**, if a libuv-based program wants them.
- **A bigger disk image**, or a second disk, for more programs.

## The system

- **Several CPUs:** the APIC, starting the other cores, and per-CPU scheduling and locks.
- **Users and permissions:** uids other than 0, and enforcing the file modes and owners that ext2 keeps.
- **More of the filesystem:** a journal (ext3) or `fsck` on Velora itself, mounting a second disk, indexed directories.
- **Loading programs by mapping their page-cache pages** instead of copying them.
- **Address space randomisation** for PIE programs, the stack and `mmap`.
- **Power:** ACPI for real machines (shutting down without QEMU's port), and an RTC alarm.
- **USB** (xHCI): keyboards and storage on real hardware.
