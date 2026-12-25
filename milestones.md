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
- Windows on the desktop: Velocity shows programs in windows that can be moved, resized, put away and closed, through Wayland.
- `velofetch`: which system this is, on what PC, and how full the battery is, on any PC whose firmware tells (see `battery.md`). To check on the HP and the ThinkPad: `velofetch`, and `dmesg | grep power`.
- A terminal in a window: everything that runs in Velora's shell can be used from the desktop.
- The desktop itself: two islands at the top (the time and how busy the PC is; Wi-Fi, the battery and turning off), a dock with the programs that slides away, a menu, and settings.
- Copying and pasting between windows, choosing text in the terminal, and a field to type in for all programs.
- Equinox, the file manager: folders, copying, moving, renaming, searching, a panel with all about a file, pinned folders, and a Trash with "Undo" (see `velocity.md`). Root's home folder is `/root` now.
- Meridian, the text editor: notes and code, undo, find and replace, and copies of what isn't saved yet (see `velocity.md`). With it come a text area and a window for opening and saving that other programs can use.

## Where we are

Users and permissions came on 2026-12-22 (branch `feat/users`), right after ext2. Velora still starts in a root shell. ptys (branch `feat/ptys`), ssh (branch `feat/ssh`) tmux (branch `feat/tmux`), and record locks with more threads (branch `feat/threads-locks`) followed the same day. The networking parts left, below, are for when something needs them.

## Known bugs

Found by trying apps in VirtualBox (2026-12-25), on the branch `feat/lazy-files`. For later:

- **The first apps installed don't show in the menu until Velocity is started again.** Velocity asks to be told when something changes in `/apps`, but only when it starts, and on a new Velora `/apps` isn't there until the first `apps install`. A directory that isn't there is passed over (`sys::watch`), so nothing tells it later. Once `/apps` is there at the start, new apps should show by themselves. To do: have `/apps` there from the beginning, and test from a disk where nothing was ever installed.
- **Velora's own commands don't work in an installed terminal,** such as `foot`: `velofetch`, `apps`, `equinox` and the rest are "not found". For everything started from there, `/` is Alpine's folder (`/apps/alpine`), and Velora's `/bin` is outside of it. Velora's own Terminal has both. To do, for every terminal alike and without changing any of them: a terminal starts the shell that the system names (`SHELL`, or the one in `/etc/passwd`), so name one there that leads to Velora's own shell, outside of that folder. How it gets out has to be worked out: a program can't leave its root by itself. Try it with more than one terminal.
- **GNOME's apps don't have the three circles.** Seen with the calculator. They draw their own title bar, with their own buttons at the right, and don't let the desktop do it. To do, if wanted: GTK's own settings can move the buttons to the left, and a style file can make them look like the circles. The Slant frame on top of that would give two title bars.

## Networking

1. **More TCP**, when something needs it: SACK and timestamps (faster recovery from losses), urgent data, buffers that grow, SYN cookies. See the end of `tcp.md`.
2. **More netlink**, when something needs it: address lifetimes, other routing tables and rules, route metrics. See the end of `netlink.md`. Also, on the loopback, `connect` returning only once the listener has the connection, as on Linux.
3. **IP details:** fragmentation and reassembly, the error queue (IP_RECVERR, MSG_ERRQUEUE), control messages (IP_RECVTTL, IP_PKTINFO, SO_TIMESTAMP), rate limiting of ICMP errors, and multicast.
4. **More network programs:** HTTP/2 for `curl`, which needs nghttp2, and RSA and ECDSA keys for `ssh`, which need OpenSSL's libcrypto.
5. **IPv6**, perhaps: neighbour discovery, ICMPv6 and SLAAC.
6. **Real hardware:** Velora uses the card it finds, in a virtual machine or on a real one. The steps to a real PC's Wi-Fi, in order, are in `cards.md`. Virtio's modern interface (MSI-X) and VMware's vmxnet3 are for when something needs them.

## Terminal apps

- **More of the terminal:** mouse reporting, wide and combining characters, and choosing the screen's size. See the end of `framebuffer.md`.
- **signalfd**, if a libuv-based program wants it.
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
- **A real PC:** Velora starts from a USB stick and runs from memory on two laptops (`stick.md`). The wired port works on one of them (`rtl8168.md`), Wi-Fi finds and joins networks on the other (`wifi.md`). It can keep files on the stick (`stick.md`), which works on the HP.
- **Power:** the power button, sleep, and an RTC alarm.
- **More of the disks,** when something needs it: several commands at once (NCQ), disks plugged in while running, 4096-byte sectors, NVMe, and `/dev/sda` itself. See the end of `sata.md`.
- **Mice and touchpads on real PCs.** On the HP (2026-12-24), neither its touchpad nor a mouse in a USB port moved the arrow in `pointer`. There are drivers for both now, tried in QEMU and not yet on a real PC:
  1. **USB mice, keyboards and tablets** (`usb.md`), behind hubs too.
  2. **Touchpads and touch screens on I2C** (`touchpad.md`), which is what the HP's touchpad most likely is. To check on the HP: `dmesg | grep -e touch -e mouse`.
  3. **PS/2 touchpads** get the full second that some need to answer a reset. The ThinkPad's touchpad and red stick are of this kind, and still to be tried.
  4. **Still missing:** gestures (two fingers to scroll, tapping), the lights on USB keyboards, gamepads, and the older USB controllers.
- **USB** (`usb.md`): the controller (xHCI) says what's plugged in, reads and writes the files on sticks (`/usb`), and has mice and keyboards, behind hubs too.

## Programs from Linux distributions

The aim is to install and run other distributions' programs, in this order:

1. **Keeping files on a real PC,** or nothing installed is there after a restart.
2. **A package manager with Alpine's packages (`apk`):** they're built for musl, which Velora already runs. *Works: `apps install` (see `apps.md`).*
3. **glibc programs,** which is what Fedora, Arch, Debian and most others have: its dynamic linker, and the syscalls it wants.
4. **A distribution in a folder of its own,** with its own libraries and package manager (`chroot`, then mounts and namespaces), so that they don't mix. *Alpine's has one, without mounts; others would go next to it.*
5. **AppImage:** glibc, and FUSE or unpacking it first. Most are graphical, so they also need the desktop.
