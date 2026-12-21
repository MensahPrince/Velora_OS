# Milestones: what's left

Where Velora stands, and what's still to do, roughly in the order each piece needs the one before it. Each round goes as before: Linux's code read as reference only, a test program checked on Linux first, and then a log (`networking.md`, `neovim.md` and the others).

## Done so far

- Boot, paging, heap, interrupts, preemptive scheduling, ring 3, isolated address spaces.
- Linux's syscall interface: static, static-PIE and dynamically linked musl programs.
- Files (FAT with a page cache), `/proc`, processes and threads, copy-on-write `fork`, signals, job control, the terminal, pipes.
- epoll and eventfd, Unix-domain sockets, descriptor limits, `getrandom`.
- BusyBox as the shell, and Neovim.
- Networking, first round: PCI, virtio-net, ARP, IPv4, ICMP, ping and raw sockets, interval timers. `ping` works (see `networking.md`).

## Where we paused

Paused on 2026-12-21, after the first networking round (merged and pushed as 6a2910d). Velora boots with `cargo run`, gets QEMU's network card, and `ping 10.0.2.2` and `ping 1.1.1.1` work from its shell. Names don't resolve yet (`ping google.com` fails), since there's no UDP or DNS. Picking up from here means networking step 1 below: UDP sockets and DNS.

## Known bugs

- **signaltest's "SIGSTOP, two threads: runs on after SIGCONT"** fails about one run in five to eight, on main too (seen 2026-12-21, while testing networking). A process stops while a second thread is blocked in `read` on a pipe. After SIGCONT it sometimes doesn't exit in time: the blocked thread seems not to be woken, or misses its byte. A race in how a stop and continue reach a thread sleeping in a syscall.

## Networking

1. **UDP sockets and DNS.** `SOCK_DGRAM` over UDP: ports, `bind`/`connect`, and ICMP port unreachable turned into ECONNREFUSED. Also `/etc/resolv.conf` (QEMU's resolver is 10.0.2.3) and `/etc/hosts`, so `nslookup`, and names in `ping`, work. About one round.
2. **TCP.** The state machine, retransmission with timers, the receive window, slow start, resets, `listen`/`accept`, and keepalive. It could be our own, or the `smoltcp` crate behind Velora's socket layer. Our own is two or three rounds, `smoltcp` is about one. Then `wget`/`nc` from BusyBox, and an HTTP fetch.
3. **DHCP**, instead of the fixed 10.0.2.15, so Velora works on networks other than QEMU's.
4. **Interface configuration:** the `SIOCGIFADDR`/`SIOCSIFADDR` family of ioctls and netlink (`RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE`), so `ifconfig`, `ip addr` and `ip route` work. Also `/proc/net/dev`, `/proc/net/route`, `/proc/net/tcp` and `/proc/net/udp`, for `netstat`.
5. **IP details:** fragmentation and reassembly, ICMP errors delivered to sockets (IP_RECVERR), control messages (IP_RECVTTL, IP_PKTINFO, SO_TIMESTAMP), rate limiting of ICMP errors, and multicast.
6. **TLS programs:** `curl` and `git` over HTTPS, built statically with a TLS library (BearSSL or mbedTLS). They need TCP, DNS, the time (done), `getrandom` (done) and certificates in `/etc/ssl`.
7. **IPv6**, perhaps: neighbour discovery, ICMPv6 and SLAAC.
8. **Other cards and real hardware:** virtio's modern interface (MSI-X), then e1000 (QEMU's default, and common real hardware), then perhaps an RTL8139 or Intel's newer cards. Wi-Fi is a separate project of months (firmware, 802.11, WPA), and is a long way off.

## Terminal apps

- **ptys:** `/dev/ptmx` and `/dev/pts`, for Neovim's `:terminal`, `script`, and a terminal multiplexer.
- **inotify**, so Neovim and others notice files changing.
- **flock and fcntl locks**, which some programs (and Neovim's swap files, partly) use.
- **More of the terminal:** 256 colours and true colour (a framebuffer console instead of VGA text), underline, mouse reporting, and a clipboard (OSC 52).
- **signalfd and timerfd**, if a libuv-based program wants them.
- **A bigger disk image**, or a second disk, for more programs.

## The system

- **Several CPUs:** the APIC, starting the other cores, and per-CPU scheduling and locks.
- **Users and permissions:** uids other than 0, file modes (which FAT can't keep, so an ext2 filesystem first).
- **ext2** (or ext4) as the root filesystem: permissions, symlinks, hard links, timestamps, device nodes.
- **Loading programs by mapping their page-cache pages** instead of copying them, and periodic write-back of dirty pages.
- **Address space randomisation** for PIE programs, the stack and `mmap`.
- **Power:** ACPI for real machines (shutting down without QEMU's port), and an RTC alarm.
- **USB** (xHCI): keyboards and storage on real hardware.
