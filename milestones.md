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
- Users and permissions: an ordinary user, `su`, `login` and `passwd`, set-user-ID programs and capabilities (see `users.md`).
- ptys: `/dev/ptmx` and `/dev/pts`, so Neovim's `:terminal`, `script` and `telnetd` work (see `pty.md`).
- `ssh`: OpenSSH's client and server, and `git` over ssh (see `ssh.md`).
- `tmux`, `flock`, and line drawing on the console (see `tmux.md`).
- `fcntl` record locks, and 256 threads instead of 32 (see `locks.md`).
- Intel wired network cards, and a layer that picks the driver for the card it finds (see `cards.md`).
- One disk with everything on it, for VirtualBox, VMware and QEMU: `scripts/make-disk.sh` (see `vm.md`).
- SATA (AHCI) disks, with DMA, and disk errors that reach programs instead of stopping Velora (see `sata.md`).
- A framebuffer console: 128 columns by 48 rows, any colour, and many more characters (see `framebuffer.md`).
- A whole Neovim setup with 38 plugins, a faster kernel allocator, `git submodule` and `/proc/self/exe` (see `bastion.md`).
- Go and Rust programs, and Go's own compiler; memory given only when it's touched, and given back with `madvise` (see `go.md`).
- inotify: programs are told when files change (see `inotify.md`).
- Starting from UEFI as well as a BIOS, from the same disk, and powering off as the ACPI tables say (see `uefi.md`).
- A personality for each process, Linux's or Velora's own, and errors that aren't Linux's in the core (see `personality.md`).
- A first Windows program: a loader for its format, and Velora's own `ntdll.dll` and `kernel32.dll` (see `windows.md`).
- Memory for Windows programs: `VirtualAlloc` and the heap functions.
- Velora's Windows DLLs in Rust, like the kernel.
- Reading for Windows programs: files, pipes and the console.
- Thread-local variables for Windows programs.
- A C library for Windows programs, `msvcrt.dll`: ordinary C programs built with MinGW start, print and read.
- Files for Windows programs: `C:\` paths, names in any capitals, `CreateFile`, `FindFirstFile` and `fopen`.
- Threads for Windows programs, on all cores, with what they wait for and MinGW's pthreads.
- The first step of Velocity, the desktop: a mouse, and the screen and the keyboard for one program (see `velocity.md`).

## Where we are

Users and permissions came on 2026-12-22 (branch `feat/users`), right after ext2. Velora still starts in a root shell. ptys (branch `feat/ptys`), ssh (branch `feat/ssh`) tmux (branch `feat/tmux`), and record locks with more threads (branch `feat/threads-locks`) followed the same day. The networking parts left, below, are for when something needs them.

## Known bugs

None at the moment.

## Networking

1. **More TCP**, when something needs it: SACK and timestamps (faster recovery from losses), urgent data, buffers that grow, SYN cookies. See the end of `tcp.md`.
2. **More netlink**, when something needs it: address lifetimes, other routing tables and rules, route metrics. See the end of `netlink.md`. Also, on the loopback, `connect` returning only once the listener has the connection, as on Linux.
3. **IP details:** fragmentation and reassembly, the error queue (IP_RECVERR, MSG_ERRQUEUE), control messages (IP_RECVTTL, IP_PKTINFO, SO_TIMESTAMP), rate limiting of ICMP errors, and multicast.
4. **More network programs:** HTTP/2 for `curl`, which needs nghttp2, and RSA and ECDSA keys for `ssh`, which need OpenSSL's libcrypto.
5. **IPv6**, perhaps: neighbour discovery, ICMPv6 and SLAAC.
6. **Real hardware:** Velora uses the card it finds, in a virtual machine or on a real one. The steps to a real PC's Wi-Fi, in order, are in `cards.md`. Virtio's modern interface (MSI-X) and VMware's vmxnet3 are for when something needs them.

## Terminal apps

- **More of the terminal:** mouse reporting, a clipboard (OSC 52), wide and combining characters, and choosing the screen's size. See the end of `framebuffer.md`.
- **signalfd and timerfd**, if a libuv-based program wants them.
- **A bigger disk image**, or a second disk, for more programs.

## The system

- **More Windows programs:** the rest of the C library, then exceptions and `LoadLibrary` (see `notes.md`).
- **Giving the disk cache's memory to programs** when there's none left, before failing them.
- **The rest of what language tools ask for:** `waitid`, `pidfd_open`, `copy_file_range`, `statx`, `mremap`, `getrusage`; then a C compiler and Rust's.
- **The machine's readings, kept by the kernel** for any program to pick up cheaply: processor, memory, disk and network. After joining Wi-Fi networks. The design is in `notes.md`.
- **Several CPUs:** programs run on all of them, the kernel on one at a time (`cores.md`). It works on the HP. To do: a try on the ThinkPad, and smaller locks.
- **Logging in at start** instead of a root shell, if wanted, and keeping accounts when the disk image is made again.
- **More of the filesystem:** a journal (ext3) or `fsck` on Velora itself, mounting a second disk, indexed directories.
- **Loading programs by mapping their page-cache pages** instead of copying them.
- **Address space randomisation** for PIE programs, the stack and `mmap`.
- **A real PC:** Velora starts from a USB stick and runs from memory on two laptops (`stick.md`). The wired port works on one of them (`rtl8168.md`), Wi-Fi finds and joins networks on the other (`wifi.md`). It can't keep files yet.
- **Power:** the power button, sleep, and an RTC alarm.
- **More of the disks,** when something needs it: several commands at once (NCQ), disks plugged in while running, 4096-byte sectors, NVMe, and `/dev/sda` itself. See the end of `sata.md`.
- **Mice and touchpads on real PCs.** On the HP (2026-12-24), neither its touchpad nor a mouse in a USB port moves the arrow in `pointer`. Velora only has a driver for mice on the old keyboard controller (PS/2, `src/mouse.rs`). Linux and ReactOS were read to see what's missing:
  1. **USB mice: confirmed missing.** Both systems have a driver of their own for them (Linux's `usbhid`, ReactOS's `hidusb` and `mouhid`), on top of the USB controller's. Velora has the controller, and hubs on `feat/usb-cores`, but nothing that asks a mouse for its movements. Most mice offer a simple fixed format (the "boot protocol"), which is the place to start; wheels and extra buttons need the mouse's own description of its format read. USB keyboards can follow the same way.
  2. **The HP's touchpad: its kind isn't known yet.** Linux has a driver for touchpads on I2C (`i2c-hid`), found through the firmware's ACPI tables (`PNP0C50`), and needs one for the I2C controller too. But it also lists several HP laptops whose touchpads answer on PS/2, so being an HP doesn't settle it. ReactOS's `drivers/` has nothing for I2C touchpads, so Linux is the one to learn from.
     - To find out: `dmesg | grep mouse` on the HP. "none on the keyboard controller" points to I2C, though not for certain. "a mouse" means it's on PS/2 and the fault is in Velora's driver. The HP's ACPI tables would settle it.
     - One thing to fix first: Linux waits up to 1 second for a touchpad to acknowledge a reset, and Velora 0.3 seconds (`send` in `src/mouse.rs`). A slow PS/2 touchpad would then be reported as "none" too.
     - If it's I2C, it takes four parts: finding it in the ACPI tables (which means running their code), the I2C controller, its interrupt, and its format. That's much more than a USB mouse.
  3. **Order:** USB mice first, since one driver serves both laptops, then the HP's touchpad. The ThinkPad's touchpad and red stick are on PS/2, and still to be tried.
- **USB** (`usb.md`): the controller (xHCI) works in QEMU, and says what's plugged in, and reads sticks and the files on them (`/usb`), behind hubs too. Next is writing to them, then keyboards and mice.

## Programs from Linux distributions

The aim is to install and run other distributions' programs, in this order:

1. **Keeping files on a real PC,** or nothing installed is there after a restart.
2. **A package manager with Alpine's packages (`apk`):** they're built for musl, which Velora already runs.
3. **glibc programs,** which is what Fedora, Arch, Debian and most others have: its dynamic linker, and the syscalls it wants.
4. **A distribution in a folder of its own,** with its own libraries and package manager (`chroot`, then mounts and namespaces), so that they don't mix.
5. **AppImage:** glibc, and FUSE or unpacking it first. Most are graphical, so they also need the desktop.
