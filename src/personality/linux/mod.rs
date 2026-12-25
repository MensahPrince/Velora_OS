// ============================================================
// personality/linux/mod.rs
// The Linux x86-64 system-call interface: the `syscall` instruction, Linux's
// syscall numbers, and Linux's register convention (RAX = number, then
// RDI, RSI, RDX, R10, R8, R9; result in RAX, negative errno on failure;
// every register except RAX, RCX and R11 preserved). That's what a
// statically linked Linux program, and the C library inside it, uses, so
// this is what lets such programs run here unmodified.
//
// It's one personality of several (see mod.rs), beside Velora's own
// (velora.rs). How the instruction gets here is in src/entry.rs.
//
// Only what C library startup and simple programs need so far. Anything
// else returns -ENOSYS and is logged to serial, which is how to find out
// what the next program needs.
//
// Interface only: nothing here is taken from Linux's source. The numbers
// and behaviors follow the documented ABI (syscall(2), the x86-64 psABI,
// and the individual man pages).
// ============================================================

pub mod errno;

use crate::this_core;
use crate::error::Error;
use errno::{EACCES, EAGAIN, EBADF, EEXIST, EFAULT, EINTR, EINVAL, EIO, EMFILE, ENAMETOOLONG, ENOENT, ENOMEM, ENOSYS, ENOTTY, ENXIO, EOPNOTSUPP, EPERM, ERESTARTSYS, ESPIPE, ESRCH, ERANGE};
use crate::descriptor;
use crate::locks;
use crate::cred;
use crate::ext2::Time;
use crate::file::{self, Target};
use crate::entry::SyscallFrame;
use crate::memory::{MMAP_BASE, MMAP_LIMIT};
use crate::scheduler::{self, with_kernel_page_table};
use super::Personality;
use crate::process;
use crate::inotify::{IN_ACCESS, IN_MODIFY};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use x86_64::VirtAddr;
use x86_64::structures::paging::{FrameDeallocator, PageTableFlags};

// Syscall numbers (arch/x86/entry/syscalls/syscall_64.tbl).
const SYS_READ: u64 = 0;
const SYS_PRCTL: u64 = 157;
const SYS_POLL: u64 = 7;
const SYS_RT_SIGRETURN: u64 = 15;
const SYS_PREAD64: u64 = 17;
const SYS_PWRITE64: u64 = 18;
const SYS_PIPE: u64 = 22;
const SYS_MADVISE: u64 = 28;
const SYS_DUP: u64 = 32;
const SYS_DUP2: u64 = 33;
const SYS_CLONE: u64 = 56;
const SYS_FORK: u64 = 57;
const SYS_VFORK: u64 = 58;
const SYS_EXECVE: u64 = 59;
const SYS_WAIT4: u64 = 61;
const SYS_KILL: u64 = 62;
const SYS_GETRLIMIT: u64 = 97;
const SYS_SETRLIMIT: u64 = 160;
const SYS_SCHED_SETAFFINITY: u64 = 203;
const SYS_SCHED_GETAFFINITY: u64 = 204;
const SYS_GETCPU: u64 = 309;
const SYS_SETUID: u64 = 105;
const SYS_SETGID: u64 = 106;
const SYS_SETPGID: u64 = 109;
const SYS_GETPGRP: u64 = 111;
const SYS_SETSID: u64 = 112;
const SYS_GETRESUID: u64 = 118;
const SYS_GETRESGID: u64 = 120;
const SYS_GETPGID: u64 = 121;
const SYS_GETSID: u64 = 124;
const SYS_SIGALTSTACK: u64 = 131;
const SYS_REBOOT: u64 = 169;
const SYS_RT_SIGPENDING: u64 = 127;
const SYS_TKILL: u64 = 200;
const SYS_TGKILL: u64 = 234;
const SYS_FUTEX: u64 = 202;
const SYS_MEMBARRIER: u64 = 324;
const SYS_PAUSE: u64 = 34;
const SYS_PPOLL: u64 = 271;
const SYS_SELECT: u64 = 23;
const SYS_PSELECT6: u64 = 270;
const SYS_DUP3: u64 = 292;
const SYS_PIPE2: u64 = 293;
const SYS_PRLIMIT64: u64 = 302;
const SYS_WRITE: u64 = 1;
const SYS_OPEN: u64 = 2;
const SYS_CLOSE: u64 = 3;
const SYS_STAT: u64 = 4;
const SYS_FSTAT: u64 = 5;
const SYS_LSTAT: u64 = 6;
const SYS_LSEEK: u64 = 8;
const SYS_MMAP: u64 = 9;
const SYS_MPROTECT: u64 = 10;
const SYS_MUNMAP: u64 = 11;
const SYS_MREMAP: u64 = 25;
const SYS_BRK: u64 = 12;
const SYS_RT_SIGACTION: u64 = 13;
const SYS_RT_SIGPROCMASK: u64 = 14;
const SYS_RT_SIGSUSPEND: u64 = 130;
const SYS_IOCTL: u64 = 16;
const SYS_READV: u64 = 19;
const SYS_WRITEV: u64 = 20;
const SYS_ACCESS: u64 = 21;
const SYS_NANOSLEEP: u64 = 35;
const SYS_GETPID: u64 = 39;
const SYS_SENDFILE: u64 = 40;
const SYS_EXIT: u64 = 60;
const SYS_UNAME: u64 = 63;
const SYS_SYSLOG: u64 = 103;
const SYS_FCNTL: u64 = 72;
const SYS_FLOCK: u64 = 73;
const SYS_FSYNC: u64 = 74;
const SYS_MSYNC: u64 = 26;
const SYS_SYNC: u64 = 162;
const SYS_FDATASYNC: u64 = 75;
const SYS_GETCWD: u64 = 79;
const SYS_CHDIR: u64 = 80;
const SYS_FCHDIR: u64 = 81;
const SYS_READLINKAT: u64 = 267;
const SYS_RENAME: u64 = 82;
const SYS_MKDIR: u64 = 83;
const SYS_RMDIR: u64 = 84;
const SYS_UNLINK: u64 = 87;
const SYS_READLINK: u64 = 89;
const SYS_LINK: u64 = 86;
const SYS_SYMLINK: u64 = 88;
const SYS_CHMOD: u64 = 90;
const SYS_FCHMOD: u64 = 91;
const SYS_CHOWN: u64 = 92;
const SYS_FCHOWN: u64 = 93;
const SYS_LCHOWN: u64 = 94;
const SYS_FCHOWNAT: u64 = 260;
const SYS_LINKAT: u64 = 265;
const SYS_SYMLINKAT: u64 = 266;
const SYS_FCHMODAT: u64 = 268;
const SYS_UMASK: u64 = 95;
const SYS_SCHED_YIELD: u64 = 24;
const SYS_CHROOT: u64 = 161;
const SYS_CLOSE_RANGE: u64 = 436;
const SYS_SETREUID: u64 = 113;
const SYS_SETREGID: u64 = 114;
const SYS_GETGROUPS: u64 = 115;
const SYS_SETGROUPS: u64 = 116;
const SYS_SETRESUID: u64 = 117;
const SYS_SETRESGID: u64 = 119;
const SYS_SETFSUID: u64 = 122;
const SYS_SETFSGID: u64 = 123;
const SYS_CAPGET: u64 = 125;
const SYS_CAPSET: u64 = 126;
const SYS_CREAT: u64 = 85;
const SYS_MKNOD: u64 = 133;
const SYS_MKNODAT: u64 = 259;
const SYS_SYNCFS: u64 = 306;
const SYS_FACCESSAT2: u64 = 439;
const SYS_FCHMODAT2: u64 = 452;
const SYS_GETTIMEOFDAY: u64 = 96;
const SYS_SYSINFO: u64 = 99;
const SYS_TRUNCATE: u64 = 76;
const SYS_FTRUNCATE: u64 = 77;
const SYS_FALLOCATE: u64 = 285;
const SYS_STATFS: u64 = 137;
const SYS_FSTATFS: u64 = 138;
const SYS_GETUID: u64 = 102;
const SYS_GETGID: u64 = 104;
const SYS_GETEUID: u64 = 107;
const SYS_GETEGID: u64 = 108;
const SYS_GETPPID: u64 = 110;
const SYS_ARCH_PRCTL: u64 = 158;
const SYS_GETTID: u64 = 186;
const SYS_GETDENTS64: u64 = 217;
const SYS_SET_TID_ADDRESS: u64 = 218;
const SYS_CLOCK_GETTIME: u64 = 228;
const SYS_CLOCK_GETRES: u64 = 229;
const SYS_GETITIMER: u64 = 36;
const SYS_ALARM: u64 = 37;
const SYS_SETITIMER: u64 = 38;
const SYS_GETRANDOM: u64 = 318;
const SYS_MEMFD_CREATE: u64 = 319;
const SYS_CLOCK_NANOSLEEP: u64 = 230;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_UTIMES: u64 = 235;
const SYS_OPENAT: u64 = 257;
const SYS_MKDIRAT: u64 = 258;
const SYS_NEWFSTATAT: u64 = 262;
const SYS_UNLINKAT: u64 = 263;
const SYS_RENAMEAT: u64 = 264;
const SYS_FUTIMESAT: u64 = 261;
const SYS_FACCESSAT: u64 = 269;
const SYS_UTIMENSAT: u64 = 280;
const SYS_RENAMEAT2: u64 = 316;
const SYS_EPOLL_CREATE: u64 = 213;
const SYS_EPOLL_WAIT: u64 = 232;
const SYS_EPOLL_CTL: u64 = 233;
const SYS_EPOLL_PWAIT: u64 = 281;
const SYS_TIMERFD_CREATE: u64 = 283;
const SYS_TIMERFD_SETTIME: u64 = 286;
const SYS_TIMERFD_GETTIME: u64 = 287;
const SYS_EVENTFD: u64 = 284;
const SYS_EVENTFD2: u64 = 290;
const SYS_INOTIFY_INIT: u64 = 253;
const SYS_INOTIFY_ADD_WATCH: u64 = 254;
const SYS_INOTIFY_RM_WATCH: u64 = 255;
const SYS_INOTIFY_INIT1: u64 = 294;
const SYS_EPOLL_CREATE1: u64 = 291;
const SYS_EPOLL_PWAIT2: u64 = 441;
const SYS_SOCKET: u64 = 41;
const SYS_CONNECT: u64 = 42;
const SYS_ACCEPT: u64 = 43;
const SYS_SENDTO: u64 = 44;
const SYS_RECVFROM: u64 = 45;
const SYS_SENDMSG: u64 = 46;
const SYS_RECVMSG: u64 = 47;
const SYS_SHUTDOWN: u64 = 48;
const SYS_BIND: u64 = 49;
const SYS_LISTEN: u64 = 50;
const SYS_GETSOCKNAME: u64 = 51;
const SYS_GETPEERNAME: u64 = 52;
const SYS_SOCKETPAIR: u64 = 53;
const SYS_SETSOCKOPT: u64 = 54;
const SYS_GETSOCKOPT: u64 = 55;
const SYS_ACCEPT4: u64 = 288;

const ARCH_SET_GS: u64 = 0x1001;
const ARCH_GET_GS: u64 = 0x1004;
const ARCH_SET_FS: u64 = 0x1002;
const ARCH_GET_FS: u64 = 0x1003;
const TIOCGWINSZ: u64 = 0x5413;
const AT_FDCWD: i64 = -100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_SYMLINK_FOLLOW: u64 = 0x400;
/// For faccessat2: check with the effective ids, not the real ones.
const AT_EACCESS: u64 = 0x200;
/// The current directory, as the calls without a directory argument take it.
const HERE: u64 = AT_FDCWD as u64;
const F_GETFD: u64 = 1;
const F_GETFL: u64 = 3;
const MAP_SHARED: u64 = 0x01;
const MAP_PRIVATE: u64 = 0x02;
/// MAP_SHARED, but failing on flags the kernel doesn't know: the same here.
const MAP_SHARED_VALIDATE: u64 = 0x03;
const MAP_TYPE: u64 = 0x0f;
const PROT_READ: u64 = 0x1;
const PROT_WRITE: u64 = 0x2;
const PROT_EXEC: u64 = 0x4;
const MAP_FIXED: u64 = 0x10;
/// MAP_FIXED, but EEXIST rather than replacing anything already there.
const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
/// Memory asked for with this isn't counted against what there is.
const MAP_NORESERVE: u64 = 0x4000;
/// The flags MAP_SHARED_VALIDATE takes for a file (Linux's
/// `LEGACY_MAP_MASK`): the mapping type, MAP_FIXED, MAP_ANONYMOUS,
/// MAP_32BIT, MAP_ABOVE4G, MAP_GROWSDOWN, MAP_DENYWRITE, MAP_EXECUTABLE,
/// MAP_LOCKED, MAP_NORESERVE, MAP_POPULATE, MAP_NONBLOCK, MAP_STACK,
/// MAP_HUGETLB, MAP_UNINITIALIZED and the huge-page sizes. Anything else
/// (MAP_SYNC, MAP_FIXED_NOREPLACE, an unknown bit) is EOPNOTSUPP.
const MAP_LEGACY_FLAGS: u64 = 0x7C07_F9F3;
const MAP_ANONYMOUS: u64 = 0x20;

const PAGE_SIZE: u64 = 4096;
/// How far the heap may grow past the program: plenty, and it keeps the
/// heap well clear of the `mmap` region.
const BRK_MAX: u64 = 1 << 30;

pub static PERSONALITY: Personality = Personality { name: "linux", recognizes, load: super::load_elf, syscall, interrupt };

/// Any ELF program that isn't another system's: few say they're Linux's.
fn recognizes(header: &[u8]) -> bool {
    super::is_elf(header)
}

/// On Linux `int 0x80` makes the calls of 32-bit programs, which aren't
/// supported.
fn interrupt(number: u64, _arguments: [u64; 4]) -> u64 {
    crate::serial_println!("[linux] unimplemented 32-bit syscall {}", number);
    -ENOSYS as u64
}

/// What the `syscall` instruction means to a Linux program.
fn syscall(frame: &mut SyscallFrame) -> u64 {
    let (a1, a2, a3, a4) = (frame.rdi, frame.rsi, frame.rdx, frame.r10);
    let result: i64 = match frame.rax {
        // Files and directories.
        SYS_READ => told(IN_ACCESS, a1, linux_read(a1, a2, a3)),
        SYS_WRITE => told(IN_MODIFY, a1, linux_write(a1, a2, a3)),
        SYS_READV => told(IN_ACCESS, a1, linux_readv(a1, a2, a3)),
        SYS_WRITEV => told(IN_MODIFY, a1, linux_writev(a1, a2, a3)),
        SYS_SENDFILE => told(IN_MODIFY, a1, told(IN_ACCESS, a2, linux_sendfile(a1, a2, a3, a4))),
        SYS_OPEN => with_path(a1, |path| open(path, a2, a3)),
        SYS_OPENAT => with_at_path(a1, a2, |path| open(path, a3, a4)),
        SYS_CREAT => with_path(a1, |path| open(path, file::O_CREAT | file::O_WRONLY | file::O_TRUNC, a2)),
        SYS_CLOSE => kernel(|| file::close(a1).map(|_| 0)),
        SYS_CLOSE_RANGE => linux_close_range(a1, a2, a3),
        SYS_PIPE => process::pipe(a1, 0),
        SYS_PIPE2 => process::pipe(a1, a2),
        SYS_DUP => process::dup(a1, 0, false),
        SYS_DUP2 => process::dup2(a1, a2, 0, false),
        SYS_DUP3 => process::dup2(a1, a2, a3, true),
        SYS_POLL => process::poll(a1, a2, a3 as i32 as i64),
        SYS_PPOLL => linux_ppoll(a1, a2, a3, a4, frame.r8),
        SYS_SELECT => linux_select(a1, a2, a3, a4, frame.r8),
        SYS_PSELECT6 => linux_pselect6(a1, a2, a3, a4, frame.r8, frame.r9),
        SYS_EPOLL_CREATE => crate::epoll::create_sized(a1),
        SYS_EPOLL_CREATE1 => crate::epoll::create(a1),
        SYS_EPOLL_CTL => crate::epoll::ctl(a1, a2, a3, a4),
        SYS_EPOLL_WAIT => linux_epoll_pwait(a1, a2, a3, a4, 0, 0),
        SYS_EPOLL_PWAIT => linux_epoll_pwait(a1, a2, a3, a4, frame.r8, frame.r9),
        SYS_EPOLL_PWAIT2 => linux_epoll_pwait2(a1, a2, a3, a4, frame.r8, frame.r9),
        SYS_INOTIFY_INIT => linux_inotify_init(0),
        SYS_INOTIFY_INIT1 => linux_inotify_init(a1),
        SYS_INOTIFY_ADD_WATCH => linux_inotify_add_watch(a1, a2, a3),
        SYS_INOTIFY_RM_WATCH => kernel(|| file::remove_watch(a1, a2 as i32)),
        SYS_EVENTFD => crate::epoll::eventfd(a1, 0),
        SYS_EVENTFD2 => crate::epoll::eventfd(a1, a2),
        SYS_TIMERFD_CREATE => linux_timerfd_create(a1, a2),
        SYS_TIMERFD_SETTIME => linux_timerfd_settime(a1, a2, a3, a4),
        SYS_TIMERFD_GETTIME => linux_timerfd_gettime(a1, a2),
        SYS_GETITIMER => linux_getitimer(a1, a2),
        SYS_ALARM => linux_alarm(a1),
        SYS_SETITIMER => linux_setitimer(a1, a2, a3),
        SYS_SOCKET => crate::socket::socket(a1, a2, a3),
        SYS_SOCKETPAIR => crate::socket::socketpair(a1, a2, a3, a4),
        SYS_BIND => crate::socket::bind(a1, a2, a3),
        SYS_LISTEN => crate::socket::listen(a1, a2),
        SYS_CONNECT => crate::socket::connect(a1, a2, a3),
        SYS_ACCEPT => crate::socket::accept(a1, a2, a3, 0),
        SYS_ACCEPT4 => crate::socket::accept(a1, a2, a3, a4),
        SYS_SENDTO => crate::socket::sendto(a1, a2, a3, a4, frame.r8, frame.r9),
        SYS_RECVFROM => crate::socket::recvfrom(a1, a2, a3, a4, frame.r8, frame.r9),
        SYS_SENDMSG => crate::socket::sendmsg(a1, a2, a3),
        SYS_RECVMSG => crate::socket::recvmsg(a1, a2, a3),
        SYS_SHUTDOWN => crate::socket::shutdown(a1, a2),
        SYS_GETSOCKNAME => crate::socket::name(a1, a2, a3, false),
        SYS_GETPEERNAME => crate::socket::name(a1, a2, a3, true),
        SYS_SETSOCKOPT => crate::socket::setsockopt(a1, a2, a3, a4, frame.r8),
        SYS_GETSOCKOPT => crate::socket::getsockopt(a1, a2, a3, a4, frame.r8),
        SYS_PREAD64 => told(IN_ACCESS, a1, linux_pread(a1, a2, a3, a4)),
        SYS_PWRITE64 => told(IN_MODIFY, a1, linux_pwrite(a1, a2, a3, a4)),
        SYS_LSEEK => kernel(|| file::lseek(a1, a2 as i64, a3).map(|p| p as i64)),
        SYS_FLOCK => linux_flock(a1, a2),
        SYS_FSYNC | SYS_FDATASYNC => kernel(|| file::sync(a1).map(|_| 0)),
        // Which file a range maps isn't recorded, so every file with
        // shared writable pages is written back.
        SYS_MSYNC => linux_msync(a1, a2, a3),
        SYS_SYNCFS => kernel(|| {
            file::get_flags(a1)?; // EBADF; there's one filesystem to sync
            crate::cache::sync_all();
            let _ = crate::usb::files::flush_all();
            Ok(0)
        }),
        SYS_SYNC => kernel(|| {
            crate::cache::sync_all();
            let _ = crate::usb::files::flush_all();
            Ok(0)
        }),
        SYS_GETDENTS64 => told(IN_ACCESS, a1, linux_getdents64(a1, a2, a3)),
        SYS_STAT => with_path(a1, |path| stat_path(path, true, a2)),
        SYS_LSTAT => with_path(a1, |path| stat_path(path, false, a2)),
        SYS_FSTAT => linux_fstat(a1, a2),
        SYS_TRUNCATE => with_path(a1, |path| kernel(|| file::truncate_path(path, a2).map(|_| 0))),
        SYS_FALLOCATE => kernel(|| file::fallocate(a1, a2, a3, a4)),
        SYS_FTRUNCATE => kernel(|| file::truncate(a1, a2).map(|_| 0)),
        SYS_STATFS => with_path(a1, |path| linux_statfs(Some(path), a2)),
        SYS_FSTATFS => linux_statfs(None, a2),
        SYS_NEWFSTATAT => with_target(a1, a2, a4, |target| match target {
            Target::Descriptor(fd) => linux_fstat(fd, a3),
            Target::Path(path, follow) => stat_path(path, follow, a3),
        }),
        SYS_ACCESS => linux_access(HERE, a1, a2, 0),
        SYS_FACCESSAT => linux_access(a1, a2, a3, 0),
        SYS_FACCESSAT2 => linux_access(a1, a2, a3, a4),
        SYS_MKDIR => with_path(a1, |path| kernel(|| file::mkdir(path, a2).map(|_| 0))),
        SYS_MKDIRAT => with_at_path(a1, a2, |path| kernel(|| file::mkdir(path, a3).map(|_| 0))),
        SYS_MKNOD => with_path(a1, |path| kernel(|| file::mknod(path, a2, a3).map(|_| 0))),
        SYS_MKNODAT => with_at_path(a1, a2, |path| kernel(|| file::mknod(path, a3, a4).map(|_| 0))),
        SYS_RMDIR => with_path(a1, |path| kernel(|| file::remove(path, true).map(|_| 0))),
        SYS_UNLINK => with_path(a1, |path| kernel(|| file::remove(path, false).map(|_| 0))),
        SYS_UNLINKAT if a3 as u32 as u64 & !AT_REMOVEDIR != 0 => -EINVAL, // flags: an int
        SYS_UNLINKAT => {
            with_at_path(a1, a2, |path| kernel(|| file::remove(path, a3 & AT_REMOVEDIR != 0).map(|_| 0)))
        }
        SYS_RENAME => linux_rename(AT_FDCWD as u64, a1, AT_FDCWD as u64, a2, 0),
        SYS_RENAMEAT => linux_rename(a1, a2, a3, a4, 0),
        SYS_RENAMEAT2 => linux_rename(a1, a2, a3, a4, frame.r8 as u32 as u64), // flags: an unsigned int
        SYS_CHDIR => with_path(a1, |path| kernel(|| file::chdir(path).map(|_| 0))),
        SYS_FCHDIR => kernel(|| file::directory_path(a1).and_then(|path| file::chdir(&path)).map(|_| 0)),
        SYS_GETCWD => linux_getcwd(a1, a2),
        SYS_CHROOT => with_path(a1, |path| kernel(|| file::chroot(path).map(|_| 0))),
        SYS_READLINK => with_path(a1, |path| linux_readlink(path, a2, a3)),
        SYS_READLINKAT => with_at_path(a1, a2, |path| linux_readlink(path, a3, a4)),
        SYS_FCNTL => linux_fcntl(a1, a2, a3),
        SYS_IOCTL => linux_ioctl(a1, a2, a3),

        // Memory.
        SYS_BRK => linux_brk(a1),
        SYS_REBOOT => linux_reboot(a1, a2, a3),
        SYS_MMAP => linux_mmap(a1, a2, a3, frame.r10, frame.r8, frame.r9),
        SYS_MUNMAP => linux_munmap(a1, a2),
        SYS_MREMAP => linux_mremap(a1, a2, a3, frame.r10, frame.r8),
        // No NX yet, and nothing maps pages read-only that a program later
        // asks to make writable, so there's nothing to change: succeed.
        SYS_MPROTECT => linux_mprotect(a1, a2, a3),

        SYS_MADVISE => linux_madvise(a1, a2, a3),
        SYS_PRCTL => linux_prctl(a1, a2),

        // Processes (src/process.rs).
        // What glibc and musl pass clone for them: a child that ends with
        // SIGCHLD.
        SYS_FORK => process::fork(frame, crate::signal::SIGCHLD as u64, 0, 0, 0, 0),
        SYS_VFORK => process::fork(frame, process::VFORK, 0, 0, 0, 0),
        // clone(flags, stack, parent_tid, child_tid, tls)
        SYS_CLONE => process::fork(frame, a1, a2, a3, frame.r10, frame.r8),
        SYS_EXECVE => process::execve(frame, a1, a2, a3),
        SYS_WAIT4 => process::wait4(a1, a2, a3, a4),
        SYS_KILL => process::kill(a1, a2),
        SYS_TKILL => process::tkill(0, a1, a2),
        SYS_TGKILL => process::tkill(a1, a2, a3),
        SYS_FUTEX => crate::futex::futex(a1, a2, a3, frame.r10, frame.r8, frame.r9),
        SYS_RT_SIGACTION => process::sigaction(a1, a2, a3, a4),
        SYS_RT_SIGPROCMASK => process::sigprocmask(a1, a2, a3, a4),
        SYS_PAUSE => process::pause(),
        SYS_MEMBARRIER => linux_membarrier(a1),
        SYS_RT_SIGSUSPEND => process::sigsuspend(a1, a2),
        SYS_RT_SIGRETURN => process::sigreturn(frame),
        SYS_SIGALTSTACK => process::sigaltstack(a1, a2, frame.user_rsp),
        SYS_RT_SIGPENDING => process::sigpending(a1, a2),
        SYS_SETPGID => process::setpgid(a1, a2),
        SYS_GETPGID => process::getpgid(a1),
        SYS_GETPGRP => process::getpgid(0),
        SYS_SETSID => scheduler::set_sid().map_or_else(|errno| -errno, |sid| sid as i64),
        SYS_GETSID => scheduler::current_sid() as i64,
        SYS_GETPID => scheduler::current_tgid() as i64,
        SYS_GETTID => scheduler::current_pid() as i64,
        SYS_SET_TID_ADDRESS => {
            scheduler::set_clear_child_tid(a1);
            scheduler::current_pid() as i64
        }
        SYS_GETPPID => scheduler::current_parent() as i64,
        // Who it acts as (src/cred.rs). Ids are 32 bits.
        SYS_GETUID => cred::current().user.real as i64,
        SYS_GETEUID => cred::current().user.effective as i64,
        SYS_GETGID => cred::current().group.real as i64,
        SYS_GETEGID => cred::current().group.effective as i64,
        SYS_GETRESUID => linux_getresid(cred::current().user, [a1, a2, a3]),
        SYS_GETRESGID => linux_getresid(cred::current().group, [a1, a2, a3]),
        SYS_SETUID => change_ids(|who| who.setuid(a1 as u32)),
        SYS_SETGID => change_ids(|who| who.setgid(a1 as u32)),
        SYS_SETREUID => change_ids(|who| who.setreuid(a1 as u32, a2 as u32)),
        SYS_SETREGID => change_ids(|who| who.setregid(a1 as u32, a2 as u32)),
        SYS_SETRESUID => change_ids(|who| who.setresuid([a1, a2, a3].map(|id| id as u32))),
        SYS_SETRESGID => change_ids(|who| who.setresgid([a1, a2, a3].map(|id| id as u32))),
        SYS_SETFSUID => cred::update(|who| Ok(who.setfsuid(a1 as u32))).map_or(0, |old| old as i64),
        SYS_SETFSGID => cred::update(|who| Ok(who.setfsgid(a1 as u32))).map_or(0, |old| old as i64),
        SYS_GETGROUPS => linux_getgroups(a1, a2),
        SYS_SETGROUPS => linux_setgroups(a1, a2),
        SYS_CAPGET => linux_capget(a1, a2),
        SYS_CAPSET => linux_capset(a1, a2),
        SYS_GETRLIMIT => linux_prlimit(0, a1, 0, a2, true),
        SYS_SETRLIMIT => linux_prlimit(0, a1, a2, 0, false),
        SYS_PRLIMIT64 => linux_prlimit(a1, a2, a3, a4, false),
        SYS_GETCPU => linux_getcpu(a1, a2),
        SYS_SCHED_GETAFFINITY => linux_sched_getaffinity(a1, a2, a3),
        SYS_SCHED_SETAFFINITY => linux_sched_setaffinity(a1, a2, a3),
        SYS_SCHED_YIELD => {
            scheduler::yield_now();
            0
        }
        SYS_UMASK => scheduler::set_current_umask(a1 as u16 & 0o777) as i64,
        SYS_ARCH_PRCTL => linux_arch_prctl(a1, a2),
        SYS_UNAME => linux_uname(a1),
        SYS_SYSLOG => linux_syslog(a1, a2, a3),
        SYS_EXIT => process::exit_thread(a1),
        SYS_EXIT_GROUP => process::exit(a1),

        // Time.
        SYS_CLOCK_GETTIME => linux_clock_gettime(a1, a2),
        SYS_CLOCK_GETRES => linux_clock_getres(a1, a2),
        SYS_GETRANDOM => linux_getrandom(a1, a2, a3),
        SYS_MEMFD_CREATE => linux_memfd_create(a1, a2),
        SYS_GETTIMEOFDAY => linux_gettimeofday(a1),
        SYS_NANOSLEEP => linux_nanosleep(1, 0, a1, a2),
        SYS_CLOCK_NANOSLEEP => linux_nanosleep(a1, a2, a3, a4),
        SYS_SYSINFO => linux_sysinfo(a1),
        SYS_UTIMES => linux_utimes(HERE, a1, a2, 0, false),
        SYS_FUTIMESAT => linux_utimes(a1, a2, a3, 0, false),
        SYS_UTIMENSAT => linux_utimes(a1, a2, a3, a4, true),
        SYS_CHMOD => linux_chmod(HERE, a1, a2, 0),
        SYS_FCHMOD => kernel(|| file::set_mode(Target::Descriptor(a1), a2).map(|_| 0)),
        SYS_FCHMODAT => linux_chmod(a1, a2, a3, 0),
        SYS_FCHMODAT2 => linux_chmod(a1, a2, a3, a4),
        SYS_CHOWN => linux_chown(HERE, a1, a2, a3, 0),
        SYS_LCHOWN => linux_chown(HERE, a1, a2, a3, AT_SYMLINK_NOFOLLOW),
        SYS_FCHOWN => kernel(|| file::set_owner(Target::Descriptor(a1), a2, a3).map(|_| 0)),
        SYS_FCHOWNAT => linux_chown(a1, a2, a3, a4, frame.r8),
        SYS_LINK => linux_link(HERE, a1, HERE, a2, 0),
        SYS_LINKAT => linux_link(a1, a2, a3, a4, frame.r8),
        SYS_SYMLINK => linux_symlink(a1, HERE, a2),
        SYS_SYMLINKAT => linux_symlink(a1, a2, a3),

        number => {
            crate::serial_println!(
                "[linux] unimplemented syscall {} (args {:#x}, {:#x}, {:#x})",
                number, a1, a2, a3
            );
            -ENOSYS
        }
    };

    // Last stop before ring 3: any signal that arrived meanwhile.
    process::deliver_signals(frame, result as u64)
}

/// Run a file operation under the kernel's page table and turn its result
/// into a syscall return value (the value, or a negated errno).
pub(crate) fn kernel(f: impl FnOnce() -> Result<i64, Error>) -> i64 {
    match with_kernel_page_table(f) {
        Ok(value) => value,
        Err(errno) => -errno,
    }
}

/// What a call with a directory descriptor, a path and `AT_` flags is
/// about: the path, not following a symbolic link at its end with
/// AT_SYMLINK_NOFOLLOW; or, for an empty path with AT_EMPTY_PATH, the
/// descriptor itself. Other flags are EINVAL.
fn with_target(dirfd: u64, path: u64, flags: u64, f: impl FnOnce(Target) -> i64) -> i64 {
    const AT_NO_AUTOMOUNT: u64 = 0x800; // nothing here is mounted on use
    let flags = flags as u32 as u64;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT) != 0 {
        return -EINVAL;
    }
    if flags & AT_EMPTY_PATH != 0 && c_string_is_empty(path) {
        return match dirfd as u32 as i32 {
            fd if fd as i64 == AT_FDCWD => f(Target::Path(".", true)),
            fd if fd < 0 => -EBADF,
            fd => f(Target::Descriptor(fd as u64)),
        };
    }
    with_at_path(dirfd, path, |path| f(Target::Path(path, flags & AT_SYMLINK_NOFOLLOW == 0)))
}

/// access, faccessat and faccessat2.
fn linux_access(dirfd: u64, path: u64, mode: u64, flags: u64) -> i64 {
    let effective = flags & AT_EACCESS != 0;
    with_target(dirfd, path, flags & !AT_EACCESS, |target| {
        kernel(|| match target {
            Target::Path(path, follow) => file::access(path, mode, follow, effective).map(|_| 0),
            Target::Descriptor(fd) => file::fstat(fd).map(|_| 0),
        })
    })
}

/// chmod, fchmodat and fchmodat2.
fn linux_chmod(dirfd: u64, path: u64, mode: u64, flags: u64) -> i64 {
    with_target(dirfd, path, flags, |target| kernel(|| file::set_mode(target, mode).map(|_| 0)))
}

/// chown, lchown and fchownat.
fn linux_chown(dirfd: u64, path: u64, uid: u64, gid: u64, flags: u64) -> i64 {
    with_target(dirfd, path, flags, |target| kernel(|| file::set_owner(target, uid, gid).map(|_| 0)))
}

/// link and linkat, which follows a symbolic link at the end of the first
/// path only with AT_SYMLINK_FOLLOW.
fn linux_link(from_dir: u64, from: u64, to_dir: u64, to: u64, flags: u64) -> i64 {
    let flags = flags as u32 as u64;
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 {
        return -EINVAL;
    }
    let nofollow = if flags & AT_SYMLINK_FOLLOW == 0 { AT_SYMLINK_NOFOLLOW } else { 0 };
    with_target(from_dir, from, flags & AT_EMPTY_PATH | nofollow, |target| {
        // One path is copied to the stack while the other is read in.
        let (path, follow) = match target {
            Target::Path(path, follow) => (path, follow),
            Target::Descriptor(_) => {
                return with_at_path(to_dir, to, |to| kernel(|| file::link(target, to).map(|_| 0)));
            }
        };
        let Some(path) = stack_copy(path) else { return -ENAMETOOLONG };
        with_at_path(to_dir, to, |to| {
            let path = core::str::from_utf8(&path.0[..path.1]).unwrap_or("");
            kernel(|| file::link(Target::Path(path, follow), to).map(|_| 0))
        })
    })
}

/// symlink and symlinkat: `path` becomes a link to `target`.
fn linux_symlink(target: u64, dirfd: u64, path: u64) -> i64 {
    with_path(target, |target| with_at_path(dirfd, path, |path| kernel(|| file::symlink(target, path).map(|_| 0))))
}

/// readlink and readlinkat: where the symbolic link at `path` points, as
/// much of it as fits in `size` bytes at `buf`, without a NUL. Returns how
/// much that is.
fn linux_readlink(path: &str, buf: u64, size: u64) -> i64 {
    if size as i32 <= 0 {
        return -EINVAL;
    }
    let mut out = [0u8; 4096];
    let result = kernel(|| {
        let target = file::read_link(path)?;
        let count = target.len().min(size as i32 as usize).min(out.len());
        out[..count].copy_from_slice(&target[..count]);
        Ok(count as i64)
    });
    if result > 0 {
        if !user_range_ok(buf, result as usize, true) {
            return -EFAULT;
        }
        copy_to_user(buf, &out[..result as usize]);
    }
    result
}

/// utimes, futimesat (`nanos` false: two `timeval`s) and utimensat (`nanos`:
/// two `timespec`s, either of which can say "now" or "leave it"): set when
/// the file at `path`, or open as `dirfd` if that's null, was last used and
/// last changed. A null `times` means now.
fn linux_utimes(dirfd: u64, path: u64, times: u64, flags: u64, nanos: bool) -> i64 {
    const UTIME_NOW: u64 = 0x3fff_ffff;
    const UTIME_OMIT: u64 = 0x3fff_fffe;
    let (seconds, part) = crate::time::now();
    let now = Time { seconds: seconds as i64, nanos: part as u32 };
    let mut set = [Some(now); 2];
    // Just "now" for both takes less than being the owner.
    let mut touched = true;
    if times != 0 {
        if !user_range_ok(times, 32, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 32];
        copy_from_user(times, &mut raw);
        let word = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        let scale = if nanos { 1 } else { 1000 };
        for (time, at) in set.iter_mut().zip([0, 2]) {
            *time = match word(at + 1) {
                UTIME_NOW if nanos => Some(now),
                UTIME_OMIT if nanos => None,
                part if part >= 1_000_000_000 / scale => return -EINVAL,
                part => Some(Time { seconds: word(at) as i64, nanos: (part * scale) as u32 }),
            };
        }
        touched = nanos && [1, 3].iter().all(|&at| word(at) == UTIME_NOW);
        if set == [None, None] {
            return 0; // nothing to do, whatever the path
        }
    }
    let [accessed, modified] = set;
    if path == 0 && nanos {
        if flags != 0 {
            return -EINVAL;
        }
        return kernel(|| file::set_times(Target::Descriptor(dirfd), accessed, modified, touched).map(|_| 0));
    }
    with_target(dirfd, path, flags, |target| kernel(|| file::set_times(target, accessed, modified, touched).map(|_| 0)))
}

/// Copy the NUL-terminated path at `ptr` in from the program, then call `f`
/// with it. An empty path names nothing: ENOENT, as on Linux (`resolve`
/// would make it the current directory, so `rmdir("")` removed that).
pub(crate) fn with_path(ptr: u64, f: impl FnOnce(&str) -> i64) -> i64 {
    let mut buf = [0u8; 256];
    let len = match copy_c_string(ptr, &mut buf) {
        Ok(len) => len,
        Err(errno) => return -errno,
    };
    match core::str::from_utf8(&buf[..len]) {
        Ok("") | Err(_) => -ENOENT,
        Ok(path) => f(path),
    }
}

/// Tell inotify what a call that read or wrote `fd` did, once for the whole
/// call, if it did anything. Gives back its `result`.
fn told(event: u32, fd: u64, result: i64) -> i64 {
    if result > 0 && crate::inotify::watched() {
        with_kernel_page_table(|| file::tell(fd, event));
    }
    result
}

/// inotify_init1(flags): IN_CLOEXEC and IN_NONBLOCK, which are O_CLOEXEC
/// and O_NONBLOCK.
fn linux_inotify_init(flags: u64) -> i64 {
    let flags = flags as u32 as u64;
    if flags & !(file::O_CLOEXEC | file::O_NONBLOCK) != 0 {
        return -EINVAL;
    }
    kernel(|| file::install(file::inotify(flags)?, flags).map(|fd| fd as i64))
}

/// inotify_add_watch(fd, path, mask), with its checks in Linux's order.
fn linux_inotify_add_watch(fd: u64, path: u64, mask: u64) -> i64 {
    use crate::inotify::{ALL_BITS, IN_MASK_ADD, IN_MASK_CREATE};
    let mask = mask as u32;
    if mask == 0 || mask & !ALL_BITS != 0 {
        return -EINVAL;
    }
    let checked = kernel(|| {
        file::get_flags(fd)?; // EBADF
        if mask & (IN_MASK_ADD | IN_MASK_CREATE) == IN_MASK_ADD | IN_MASK_CREATE {
            return Err(EINVAL);
        }
        file::check_inotify(fd).map(|()| 0)
    });
    if checked != 0 {
        return checked;
    }
    with_path(path, |path| kernel(|| file::add_watch(fd, path, mask)))
}

/// `with_path` for the `*at` syscalls: a relative path is looked up from
/// the directory open as `dirfd`, or from the current directory for
/// AT_FDCWD; an absolute one ignores `dirfd`. `f` gets a path that means
/// the same from anywhere (absolute, unless `dirfd` was AT_FDCWD). An empty
/// path is ENOENT, as on Linux; callers that take AT_EMPTY_PATH check for
/// it first.
fn with_at_path(dirfd: u64, ptr: u64, f: impl FnOnce(&str) -> i64) -> i64 {
    with_path(ptr, |path| {
        if path.is_empty() {
            return -ENOENT;
        }
        // dirfd is an int: only its low 32 bits count, as on Linux. (A
        // C caller passing AT_FDCWD through `syscall()`'s variable
        // arguments leaves the upper half undefined.)
        let dirfd = dirfd as u32 as i32;
        if dirfd as i64 == AT_FDCWD || path.starts_with('/') {
            return f(path);
        }
        // A negative one other than AT_FDCWD can't name anything.
        if dirfd < 0 {
            return -EBADF;
        }
        let dirfd = dirfd as u64;
        // Joined on the stack: `f` may run under the program's page
        // table, which doesn't map the kernel heap, so it mustn't be
        // handed (or drop) a `String`. The directory's path is only
        // touched under the kernel's table.
        let mut joined = [0u8; MAX_JOINED_PATH];
        let len = match with_kernel_page_table(|| {
            let dir = file::directory_path(dirfd)?;
            let dir = dir.trim_end_matches('/');
            let len = dir.len() + 1 + path.len();
            if len > joined.len() {
                return Err(ENAMETOOLONG);
            }
            joined[..dir.len()].copy_from_slice(dir.as_bytes());
            joined[dir.len()] = b'/';
            joined[dir.len() + 1..len].copy_from_slice(path.as_bytes());
            Ok(len)
        }) {
            Ok(len) => len,
            Err(errno) => return -errno,
        };
        // Both halves were UTF-8, so the whole is.
        f(core::str::from_utf8(&joined[..len]).unwrap_or("/"))
    })
}

/// membarrier(cmd, flags): make every thread of the process see this
/// thread's memory writes (musl uses it in `dlopen`), and this one theirs.
/// Coming into the kernel does that, so those that are running on other
/// cores are called there; the rest came by it when they stopped. QUERY (0)
/// lists the ones supported: GLOBAL, GLOBAL_EXPEDITED and its REGISTER, and
/// PRIVATE_EXPEDITED (only for this process) and its REGISTER.
fn linux_membarrier(cmd: u64) -> i64 {
    const SUPPORTED: u64 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10;
    match cmd {
        0 => return SUPPORTED as i64,
        0x1 | 0x2 => crate::kernel_lock::pause_all(),
        0x8 => x86_64::instructions::interrupts::without_interrupts(|| {
            crate::kernel_lock::pause_others(scheduler::current_page_table());
        }),
        0x4 | 0x10 => {} // to be ready for it, which it always is
        _ => return -EINVAL,
    }
    0
}

/// read(fd, buf, count). Waits for data on a pipe or the terminal (unless
/// the descriptor is non-blocking), giving up with EINTR if a signal
/// arrives meanwhile.
fn linux_read(fd: u64, buf: u64, count: u64) -> i64 {
    if let Some(result) = crate::socket::read(fd, buf, count) {
        return result;
    }
    match descriptor::read(fd, buf, count, false) {
        Ok(read) => read as i64,
        Err(errno) => -errno, // InterruptedEarly: EINTR, or read again under SA_RESTART
    }
}

/// readv(fd, iov, iovcnt): `read` into each `struct iovec` in turn (musl's
/// `fread` reads into the caller's buffer and its own this way). Only the
/// first read waits; after that it stops as soon as nothing more is ready,
/// or a read comes back short.
fn linux_readv(fd: u64, iov: u64, iovcnt: u64) -> i64 {
    if let Some(result) = crate::socket::readv(fd, iov, iovcnt) {
        return result;
    }
    if iovcnt > 1024 || !user_range_ok(iov, iovcnt as usize * 16, false) {
        return -EINVAL;
    }
    let mut total = 0i64;
    for i in 0..iovcnt {
        let mut entry = [0u8; 16];
        copy_from_user(iov + i * 16, &mut entry);
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        let mut done = 0;
        while done < len {
            if total > 0 {
                let ready = with_kernel_page_table(|| file::poll_status(fd)).is_some_and(|status| status.readable);
                if !ready {
                    return total;
                }
            }
            let wanted = (len - done).min(4096);
            let read = linux_read(fd, base + done, wanted);
            if read < 0 {
                return if total > 0 { total } else { read };
            }
            total += read;
            done += read as u64;
            if (read as u64) < wanted {
                return total;
            }
        }
    }
    total
}

/// pread64(fd, buf, count, offset): read at `offset` without moving the
/// file position.
fn linux_pread(fd: u64, buf: u64, count: u64, offset: u64) -> i64 {
    let saved = kernel(|| {
        let current = file::lseek(fd, 0, 1)?;
        file::lseek(fd, offset as i64, 0)?;
        Ok(current as i64)
    });
    if saved < 0 {
        return saved;
    }
    let result = linux_read(fd, buf, count);
    kernel(|| file::lseek(fd, saved, 0).map(|_| 0));
    result
}

/// pwrite64(fd, buf, count, offset): write at `offset`, leaving the
/// descriptor's position where it was. As `linux_pread`, by seeking there
/// and back (ESPIPE for a pipe or the terminal).
fn linux_pwrite(fd: u64, buf: u64, count: u64, offset: u64) -> i64 {
    let saved = kernel(|| {
        let current = file::lseek(fd, 0, 1)?;
        file::lseek(fd, offset as i64, 0)?;
        Ok(current as i64)
    });
    if saved < 0 {
        return saved;
    }
    let result = linux_write(fd, buf, count);
    kernel(|| file::lseek(fd, saved, 0).map(|_| 0));
    result
}

/// write(fd, buf, count): to the screen for the console, otherwise into
/// an open file or pipe.
fn linux_write(fd: u64, buf: u64, count: u64) -> i64 {
    if let Some(result) = crate::socket::write(fd, buf, count) {
        return result;
    }
    let mut written = 0u64;
    let mut staged = [0u8; 4096];
    while written < count {
        let chunk = (count - written).min(staged.len() as u64) as usize;
        if !user_range_ok(buf + written, chunk, false) {
            return if written > 0 { written as i64 } else { -EFAULT };
        }
        copy_from_user(buf + written, &mut staged[..chunk]);
        match write_bytes(fd, &staged[..chunk]) {
            Ok(count) => written += count as u64,
            Err(errno) => return if written > 0 { written as i64 } else { -errno },
        }
    }
    written as i64
}

/// `descriptor::write`, as Linux has it: writing where nobody is left to
/// read raises SIGPIPE.
fn write_bytes(fd: u64, bytes: &[u8]) -> Result<usize, Error> {
    descriptor::write(fd, bytes, &mut || {
        let info = crate::signal::SigInfo::from_process(crate::signal::SI_USER, scheduler::current_tgid(), cred::current().user.real);
        scheduler::send_to_thread(0, scheduler::current_pid(), crate::signal::SIGPIPE, info);
    })
}

/// sendfile(out_fd, in_fd, offset, count): copy from an open file to
/// another descriptor without passing through the program (`cat` and `cp`
/// use it). With a non-NULL `offset`, reads start there and the file's own
/// position is left alone, as on Linux.
fn linux_sendfile(out_fd: u64, in_fd: u64, offset_ptr: u64, count: u64) -> i64 {
    // Only from what has a position. Not from a pipe, a socket or the
    // terminal, as on Linux: callers fall back to read(), which waits.
    match with_kernel_page_table(|| file::can_sendfile(in_fd)) {
        Ok(true) => {}
        Ok(false) => return if offset_ptr != 0 { -ESPIPE } else { -EINVAL },
        Err(errno) => return -errno,
    }
    let saved_position = if offset_ptr != 0 {
        let mut offset = [0u8; 8];
        if !user_range_ok(offset_ptr, 8, true) {
            return -EFAULT;
        }
        copy_from_user(offset_ptr, &mut offset);
        let start = i64::from_le_bytes(offset);
        match kernel(|| {
            let current = file::lseek(in_fd, 0, 1)?;
            file::lseek(in_fd, start, 0)?;
            Ok(current as i64)
        }) {
            errno if errno < 0 => return errno,
            current => Some(current),
        }
    } else {
        None
    };

    // At most 64 KiB per call: a short count is allowed, and callers loop.
    let mut total = 0u64;
    let mut staged = [0u8; 4096];
    let mut result = 0i64;
    while total < count.min(64 * 1024) {
        let want = (count - total).min(staged.len() as u64) as usize;
        let read = match with_kernel_page_table(|| file::read(in_fd, &mut staged[..want])) {
            Ok(0) => break,
            Ok(read) => read,
            Err(errno) => {
                result = -errno;
                break;
            }
        };
        // Part of it, or none: the file goes back to where that ends.
        let written = write_bytes(out_fd, &staged[..read]);
        let count = written.unwrap_or(0);
        total += count as u64;
        if count < read {
            let _ = with_kernel_page_table(|| file::lseek(in_fd, count as i64 - read as i64, 1));
            if let Err(errno) = written {
                result = -errno;
            }
            break;
        }
    }

    if let Some(saved) = saved_position {
        let end = kernel(|| file::lseek(in_fd, 0, 1).map(|p| p as i64));
        copy_to_user(offset_ptr, &end.to_le_bytes());
        kernel(|| file::lseek(in_fd, saved, 0).map(|_| 0));
    }
    if total > 0 { total as i64 } else { result }
}

/// writev(fd, iov, iovcnt): one write of several buffers, each a `struct
/// iovec { void *base; size_t len; }`. musl's printf goes through this. As
/// `write`, it says how much was written if it has to stop partway, and
/// what a pipe would take whole (up to 4096 bytes) isn't split.
fn linux_writev(fd: u64, iov: u64, iovcnt: u64) -> i64 {
    if let Some(result) = crate::socket::writev(fd, iov, iovcnt) {
        return result;
    }
    if iovcnt > 1024 {
        return -EINVAL;
    }
    if !user_range_ok(iov, iovcnt as usize * 16, false) {
        return -EFAULT;
    }
    let entry = |i: u64| {
        let mut entry = [0u8; 16];
        copy_from_user(iov + i * 16, &mut entry);
        (u64::from_le_bytes(entry[0..8].try_into().unwrap()), u64::from_le_bytes(entry[8..16].try_into().unwrap()))
    };

    // Small enough to go as one: put together first.
    let mut staged = [0u8; 4096];
    let mut gathered = Some(0);
    for i in 0..iovcnt {
        let (base, len) = entry(i);
        gathered = gathered.filter(|&at| len <= (staged.len() - at) as u64 && (len == 0 || user_range_ok(base, len as usize, false)));
        let Some(at) = gathered else { break };
        copy_from_user(base, &mut staged[at..at + len as usize]);
        gathered = Some(at + len as usize);
    }
    if let Some(len) = gathered.filter(|&len| len > 0) {
        return write_bytes(fd, &staged[..len]).map_or_else(|errno| -errno, |written| written as i64);
    }

    let mut total = 0i64;
    for i in 0..iovcnt {
        let (base, len) = entry(i);
        if len == 0 {
            continue;
        }
        let result = linux_write(fd, base, len);
        if result < 0 {
            return if total > 0 { total } else { result };
        }
        total += result;
        if (result as u64) < len {
            break;
        }
    }
    total
}

/// Copy a NUL-terminated string in from user memory, a page at a time so a
/// short string near the end of a mapped page doesn't trip over the
/// (unmapped) page after it. At most 255 bytes, plus the NUL.
pub(crate) fn copy_c_string(ptr: u64, out: &mut [u8; 256]) -> Result<usize, Error> {
    let mut len = 0usize;
    while len < out.len() {
        let addr = ptr.checked_add(len as u64).ok_or(EFAULT)?;
        let to_page_end = (4096 - addr % 4096) as usize;
        let chunk = to_page_end.min(out.len() - len);
        if !user_range_ok(addr, chunk, false) {
            return Err(EFAULT);
        }
        copy_from_user(addr, &mut out[len..len + chunk]);
        if let Some(nul) = out[len..len + chunk].iter().position(|&b| b == 0) {
            return Ok(len + nul);
        }
        len += chunk;
    }
    Err(ENAMETOOLONG)
}

fn c_string_is_empty(ptr: u64) -> bool {
    let mut first = [0u8; 1];
    user_range_ok(ptr, 1, false) && {
        copy_from_user(ptr, &mut first);
        first[0] == 0
    }
}

/// open(path, flags, mode): the new descriptor. A FIFO opened only for
/// reading, or only for writing, waits until somebody opens its other end.
fn open(path: &str, flags: u64, mode: u64) -> i64 {
    let opened = with_kernel_page_table(|| file::open_handle(path, flags, mode));
    match opened.and_then(|handle| descriptor::finish_open(handle, flags)) {
        Ok(fd) => fd as i64,
        Err(error) => -error,
    }
}

/// struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen; u8 d_type;
/// char d_name[]; }, each record padded to a multiple of 8 bytes.
///
/// The records are built entirely under the kernel's page table: the
/// entries' names are heap strings, which the program's own page table
/// doesn't map. Only the finished buffer is copied out under the program's.
fn linux_getdents64(fd: u64, buf: u64, count: u64) -> i64 {
    let record_len = |name: &str| (19 + name.len() + 1 + 7) & !7;
    let capacity = (count as usize).min(4096);
    let mut out = [0u8; 4096];

    let filled = with_kernel_page_table(|| {
        let mut used = 0usize;
        let entries = file::read_dir(fd, |name| {
            let len = record_len(name);
            if used + len > capacity {
                return false;
            }
            used += len;
            true
        })?;
        let mut offset = 0usize;
        for file::DirEntryOut { entry, next } in &entries {
            let len = record_len(&entry.name);
            let record = &mut out[offset..offset + len];
            record[0..8].copy_from_slice(&entry.inode.to_le_bytes());
            record[8..16].copy_from_slice(&next.to_le_bytes()); // for lseek: the next entry's index
            record[16..18].copy_from_slice(&(len as u16).to_le_bytes());
            record[18] = (entry.kind >> 12) as u8; // DT_REG and so on are the types in a mode
            record[19..19 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            offset += len;
        }
        Ok::<usize, Error>(offset)
    });

    match filled {
        // 0 means the end of the directory (or that not even one entry
        // fits in `count`, which Linux reports as EINVAL; close enough).
        Ok(len) => {
            copy_to_user(buf, &out[..len]);
            len as i64
        }
        Err(errno) => -errno,
    }
}

/// The ioctls of /dev/random and /dev/urandom, as Linux's `random_ioctl`
/// (all but the first take root, else EPERM):
/// RNDGETENTCNT says how many bits the pool is credited with; RNDADDENTROPY
/// mixes in a buffer (`int count, int size, bytes[size]`), and it and
/// RNDADDTOENTCNT check their count isn't negative; RNDZAPENTCNT and
/// RNDCLEARPOOL do nothing now; RNDRESEEDCRNG reseeds. Anything else is
/// EINVAL.
fn random_ioctl(request: u64, arg: u64) -> i64 {
    const RNDGETENTCNT: u64 = 0x8004_5200;
    const RNDADDTOENTCNT: u64 = 0x4004_5201;
    const RNDADDENTROPY: u64 = 0x4008_5203;
    const RNDZAPENTCNT: u64 = 0x5204;
    const RNDCLEARPOOL: u64 = 0x5206;
    const RNDRESEEDCRNG: u64 = 0x5207;
    let read_int = |at: u64| -> Result<i32, Error> {
        if !user_range_ok(at, 4, false) {
            return Err(EFAULT);
        }
        let mut raw = [0u8; 4];
        copy_from_user(at, &mut raw);
        Ok(i32::from_le_bytes(raw))
    };
    if matches!(request, RNDADDENTROPY | RNDADDTOENTCNT | RNDZAPENTCNT | RNDCLEARPOOL | RNDRESEEDCRNG)
        && let Err(errno) = cred::require(cred::CAP_SYS_ADMIN)
    {
        return -errno;
    }
    match request {
        RNDGETENTCNT => {
            if !user_range_ok(arg, 4, true) {
                return -EFAULT;
            }
            copy_to_user(arg, &crate::random::ENTROPY_BITS.to_le_bytes());
            0
        }
        RNDADDTOENTCNT => match read_int(arg) {
            Err(errno) => -errno,
            Ok(count) if count < 0 => -EINVAL,
            Ok(_) => 0,
        },
        RNDADDENTROPY => {
            let count = match read_int(arg) {
                Err(errno) => return -errno,
                Ok(count) => count,
            };
            if count < 0 {
                return -EINVAL;
            }
            let size = match read_int(arg + 4) {
                Err(errno) => return -errno,
                // A negative size is a huge one, past what can be read.
                Ok(size) => (size as u32 as u64).min(MAX_RW_COUNT),
            };
            let mut staged = [0u8; 4096];
            let mut done = 0u64;
            while done < size {
                let count = (size - done).min(staged.len() as u64) as usize;
                if !user_range_ok(arg + 8 + done, count, false) {
                    return -EFAULT; // not all of it went in
                }
                copy_from_user(arg + 8 + done, &mut staged[..count]);
                crate::random::mix(&staged[..count]);
                done += count as u64;
            }
            0
        }
        RNDZAPENTCNT | RNDCLEARPOOL => 0,
        RNDRESEEDCRNG => {
            crate::random::reseed();
            0
        }
        _ => -EINVAL,
    }
}

/// Fill in a `struct stat` (x86-64 layout, 144 bytes) at `buf`.
fn write_stat(buf: u64, stat: &file::Stat) -> i64 {
    if !user_range_ok(buf, 144, true) {
        return -EFAULT;
    }
    let mut out = [0u8; 144];
    let mut put = |at: usize, value: u64| out[at..at + 8].copy_from_slice(&value.to_le_bytes());
    put(0, stat.device);
    put(8, stat.inode);
    put(16, stat.links);
    put(24, stat.mode as u64 | (stat.uid as u64) << 32); // st_mode, st_uid
    put(32, stat.gid as u64); // st_gid, padding
    put(40, stat.represents); // st_rdev
    put(48, stat.size);
    put(56, stat.block_size);
    put(64, stat.sectors); // st_blocks
    for (at, time) in [(72, stat.accessed), (88, stat.modified), (104, stat.changed)] {
        put(at, time.seconds as u64);
        put(at + 8, time.nanos as u64);
    }
    copy_to_user(buf, &out);
    0
}

fn stat_path(path: &str, follow: bool, buf: u64) -> i64 {
    match with_kernel_page_table(|| file::stat(path, follow)) {
        Ok(stat) => write_stat(buf, &stat),
        Err(errno) => -errno,
    }
}

/// statfs(path, buf) / fstatfs(fd, buf): the filesystem's size and free
/// space, for `df`. `/proc` reports nothing; everything else is the disk
/// (fstatfs always reports it).
fn linux_statfs(path: Option<&str>, buf: u64) -> i64 {
    const EXT2_SUPER_MAGIC: u64 = 0xef53;
    const PROC_SUPER_MAGIC: u64 = 0x9fa0;
    const DEVPTS_SUPER_MAGIC: u64 = 0x1cd1;
    const MSDOS_SUPER_MAGIC: u64 = 0x4d44;
    const EXFAT_SUPER_MAGIC: u64 = 0x2011_BAB0;
    if !user_range_ok(buf, 120, true) {
        return -EFAULT;
    }
    let found = with_kernel_page_table(|| -> Result<_, Error> {
        if let Some(path) = path
            && let Some(path) = file::made_up_path(path)?
        {
            if path.starts_with(crate::usb::files::PATH)
                && let Some((kind, usage)) = crate::usb::files::usage(&path)?
            {
                return Ok(Ok((if kind == crate::fat::Kind::ExFat { EXFAT_SUPER_MAGIC } else { MSDOS_SUPER_MAGIC }, crate::ext2::Usage {
                    block_size: usage.cluster,
                    blocks: usage.clusters,
                    free_blocks: usage.free,
                    available_blocks: usage.free,
                    inodes: 0,
                    free_inodes: 0,
                })));
            }
            let pts = path.starts_with(crate::procfs::PTS);
            return Ok(Err(if pts { DEVPTS_SUPER_MAGIC } else { PROC_SUPER_MAGIC }));
        }
        Ok(Ok((EXT2_SUPER_MAGIC, crate::fs::lock()?.usage()?)))
    });
    // struct statfs: type, bsize, blocks, bfree, bavail, files, ffree,
    // fsid (two ints), namelen, frsize, flags, 4 spare: 15 words.
    let mut words = [0u64; 15];
    match found {
        Err(errno) => return -errno,
        Ok(Err(magic)) => {
            words[0] = magic;
            words[1] = 4096;
            words[8] = 255;
            words[9] = 4096;
        }
        Ok(Ok((magic, usage))) => {
            words[0] = magic;
            words[1] = usage.block_size;
            words[2] = usage.blocks;
            words[3] = usage.free_blocks;
            words[4] = usage.available_blocks;
            words[5] = usage.inodes;
            words[6] = usage.free_inodes;
            words[8] = 255;
            words[9] = usage.block_size;
        }
    }
    let mut bytes = [0u8; 120];
    for (chunk, word) in bytes.chunks_mut(8).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    copy_to_user(buf, &bytes);
    0
}

fn linux_fstat(fd: u64, buf: u64) -> i64 {
    match with_kernel_page_table(|| file::fstat(fd)) {
        Ok(stat) => write_stat(buf, &stat),
        Err(errno) => -errno,
    }
}

/// rename, renameat and renameat2 (`flags`: see `file::rename`).
fn linux_rename(old_dirfd: u64, old_ptr: u64, new_dirfd: u64, new_ptr: u64, flags: u64) -> i64 {
    with_at_path(old_dirfd, old_ptr, |from| {
        let Some(from) = stack_copy(from) else { return -ENAMETOOLONG };
        with_at_path(new_dirfd, new_ptr, |to| {
            let from = core::str::from_utf8(&from.0[..from.1]).unwrap_or("");
            kernel(|| file::rename(from, to, flags).map(|_| 0))
        })
    })
}

/// The longest path `with_at_path` hands on: a directory's path joined
/// to a relative one.
const MAX_JOINED_PATH: usize = 512;

/// A copy of a path on the stack, for holding one path while another is
/// read in: anything `with_at_path` produces fits, and `None` for a
/// longer one.
fn stack_copy(s: &str) -> Option<([u8; MAX_JOINED_PATH], usize)> {
    let mut buf = [0u8; MAX_JOINED_PATH];
    buf.get_mut(..s.len())?.copy_from_slice(s.as_bytes());
    Some((buf, s.len()))
}

/// getcwd(buf, size): returns the length including the NUL, as the raw
/// syscall does.
fn linux_getcwd(buf: u64, size: u64) -> i64 {
    let mut out = [0u8; 256];
    let len = with_kernel_page_table(|| {
        let cwd = scheduler::current_cwd();
        // From its root, or if it's outside that, as Linux says so.
        let cwd = crate::fs::as_seen(&cwd).unwrap_or_else(|| alloc::format!("(unreachable){cwd}"));
        let len = cwd.len().min(255);
        out[..len].copy_from_slice(&cwd.as_bytes()[..len]);
        len
    });
    if size < len as u64 + 1 {
        return -ERANGE;
    }
    copy_to_user(buf, &out[..len + 1]);
    len as i64 + 1
}

/// flock(fd, operation): waits for the lock, unless LOCK_NB says not to.
fn linux_flock(fd: u64, operation: u64) -> i64 {
    const LOCK_SH: u32 = 1;
    const LOCK_EX: u32 = 2;
    const LOCK_NB: u32 = 4;
    const LOCK_UN: u32 = 8;
    let operation = operation as u32;
    let exclusive = match operation & !LOCK_NB {
        LOCK_SH => Some(false),
        LOCK_EX => Some(true),
        LOCK_UN => None,
        _ => return -EINVAL,
    };
    let mut wait: Option<scheduler::Wait> = None;
    loop {
        match with_kernel_page_table(|| file::flock(fd, exclusive)) {
            Ok(()) => return 0,
            Err(EAGAIN) if operation & LOCK_NB != 0 => return -EAGAIN,
            Err(EAGAIN) if process::interrupted() => return -ERESTARTSYS,
            Err(EAGAIN) => match &wait {
                Some(wait) => wait.sleep(),
                None => wait = Some(scheduler::Wait::new(&[locks::channel()], None)),
            },
            Err(errno) => return -errno,
        }
    }
}

/// fcntl's record locks: `what` is 0 to see what's in the way, 1 to take
/// or give up a lock, 2 to wait for it. `open`: the F_OFD_ kind.
fn linux_record_lock(fd: u64, what: u64, arg: u64, open: bool) -> i64 {
    if scheduler::fd_cloexec(fd).is_none() {
        return -EBADF;
    }
    // struct flock { short type, whence; off_t start, len; pid_t pid; }
    let mut raw = [0u8; 32];
    if !user_range_ok(arg, raw.len(), what == 0) {
        return -EFAULT;
    }
    copy_from_user(arg, &mut raw);
    let lock = file::Flock {
        kind: i16::from_le_bytes(raw[0..2].try_into().unwrap()),
        whence: i16::from_le_bytes(raw[2..4].try_into().unwrap()),
        start: i64::from_le_bytes(raw[8..16].try_into().unwrap()),
        len: i64::from_le_bytes(raw[16..24].try_into().unwrap()),
        pid: i32::from_le_bytes(raw[24..28].try_into().unwrap()),
    };
    if what == 0 {
        return match with_kernel_page_table(|| file::get_record_lock(fd, &lock, open)) {
            Ok(found) => {
                raw[0..2].copy_from_slice(&found.kind.to_le_bytes());
                raw[2..4].copy_from_slice(&found.whence.to_le_bytes());
                raw[8..16].copy_from_slice(&found.start.to_le_bytes());
                raw[16..24].copy_from_slice(&found.len.to_le_bytes());
                raw[24..28].copy_from_slice(&found.pid.to_le_bytes());
                copy_to_user(arg, &raw);
                0
            }
            Err(errno) => -errno,
        };
    }
    let mut wait: Option<scheduler::Wait> = None;
    let result = loop {
        match with_kernel_page_table(|| file::set_record_lock(fd, &lock, open, what == 2)) {
            Ok(()) => break 0,
            Err(EAGAIN) if what == 2 => {
                if process::interrupted() {
                    break -ERESTARTSYS;
                }
                match &wait {
                    Some(wait) => wait.sleep(),
                    None => wait = Some(scheduler::Wait::new(&[locks::channel()], None)),
                }
            }
            Err(errno) => break -errno,
        }
    };
    if wait.is_some() {
        with_kernel_page_table(locks::stop_waiting);
    }
    result
}

/// fcntl(fd, cmd, arg).
fn linux_fcntl(fd: u64, cmd: u64, arg: u64) -> i64 {
    const F_DUPFD: u64 = 0;
    const F_SETFD: u64 = 2;
    const F_SETFL: u64 = 4;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_GETPIPE_SZ: u64 = 1032;
    const F_ADD_SEALS: u64 = 1033;
    const F_GET_SEALS: u64 = 1034;
    const FD_CLOEXEC: u64 = 1;
    match cmd {
        F_DUPFD => process::dup(fd, arg, false),
        F_DUPFD_CLOEXEC => process::dup(fd, arg, true),
        F_GETFD => match scheduler::fd_cloexec(fd) {
            Some(cloexec) => cloexec as i64,
            None => -EBADF,
        },
        F_SETFD => {
            if scheduler::fd_set_cloexec(fd, arg & FD_CLOEXEC != 0) { 0 } else { -EBADF }
        }
        F_GETFL => kernel(|| file::get_flags(fd).map(|f| f as i64)),
        F_SETFL => kernel(|| file::set_flags(fd, arg).map(|_| 0)),
        // A pipe's size: fixed at Linux's default. EBADF for anything
        // else, as Linux's pipe_fcntl.
        F_GETPIPE_SZ => kernel(|| match file::is_pipe(fd)? {
            true => Ok(file::PIPE_CAPACITY as i64),
            false => Err(EBADF),
        }),
        // What may still be done with shared memory (src/memfile.rs).
        F_ADD_SEALS => kernel(|| match file::memory_file_of(fd)? {
            (_, false) => Err(EPERM),
            (file, true) => file.add_seals(arg as u32).map(|()| 0),
        }),
        F_GET_SEALS => kernel(|| Ok(file::memory_file_of(fd)?.0.seals() as i64)),
        // F_GETLK, F_SETLK and F_SETLKW, then the same for F_OFD_ locks.
        5..=7 => linux_record_lock(fd, cmd - 5, arg, false),
        36..=38 => linux_record_lock(fd, cmd - 36, arg, true),
        _ => -EINVAL,
    }
}

/// memfd_create(name, flags): a file that's only in memory, for sharing it
/// (src/memfile.rs). The name is only for looking at.
fn linux_memfd_create(name: u64, flags: u64) -> i64 {
    const CLOSE_ON_EXEC: u64 = 1;
    const MAY_SEAL: u64 = 2;
    /// Whether it may be run as a program, which nothing here can be.
    const NOT_A_PROGRAM: u64 = 8;
    const A_PROGRAM: u64 = 16;
    const LONGEST: usize = 249;
    let flags = flags as u32 as u64;
    if flags & !(CLOSE_ON_EXEC | MAY_SEAL | NOT_A_PROGRAM | A_PROGRAM) != 0 || flags & (NOT_A_PROGRAM | A_PROGRAM) == NOT_A_PROGRAM | A_PROGRAM {
        return -EINVAL;
    }
    let mut text = [0; 256];
    let name = match copy_c_string(name, &mut text) {
        Ok(length) if length <= LONGEST => &text[..length],
        Ok(_) | Err(ENAMETOOLONG) => return -EINVAL,
        Err(errno) => return -errno,
    };
    kernel(|| {
        let handle = file::memory_file(&alloc::string::String::from_utf8_lossy(name), flags & (MAY_SEAL | NOT_A_PROGRAM) != 0);
        let fd = scheduler::fd_install(handle, flags & CLOSE_ON_EXEC != 0, 0).ok_or(EMFILE)?;
        Ok(fd as i64)
    })
}

/// ioctl(fd, request, arg): the requests any descriptor answers (FIONBIO,
/// FIOCLEX and FIONCLEX; FIONREAD on pipes and files too), then the
/// terminal requests, on the console. Any other ioctl on something else
/// fails with ENOTTY, which is how `isatty` tells a terminal from a file
/// or pipe.
fn linux_ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    const FIONREAD: u64 = 0x541B;
    const FIONBIO: u64 = 0x5421;
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    // The request is an `unsigned int`: C libraries pass an int, so one
    // with the top bit set (any _IOR) can arrive sign-extended.
    let request = request & 0xffff_ffff;

    // On any descriptor, as Linux's do_vfs_ioctl: FIONBIO turns O_NONBLOCK
    // on or off (an int, nonzero for on), FIOCLEX and FIONCLEX set and
    // clear close-on-exec, and FIONREAD says how much a read could have.
    match request {
        FIONBIO => {
            if !user_range_ok(arg, 4, false) {
                return -EFAULT;
            }
            let mut raw = [0u8; 4];
            copy_from_user(arg, &mut raw);
            let on = i32::from_le_bytes(raw) != 0;
            return kernel(|| {
                let flags = file::get_flags(fd)?;
                let flags = if on { flags | file::O_NONBLOCK } else { flags & !file::O_NONBLOCK };
                file::set_flags(fd, flags).map(|_| 0)
            });
        }
        FIOCLEX | FIONCLEX => {
            return if scheduler::fd_set_cloexec(fd, request == FIOCLEX) { 0 } else { -EBADF };
        }
        FIONREAD => {
            let ready = kernel(|| file::bytes_ready(fd).map(|n| n.min(i32::MAX as usize) as i64));
            if ready < 0 {
                return ready;
            }
            if !user_range_ok(arg, 4, true) {
                return -EFAULT;
            }
            copy_to_user(arg, &(ready as i32).to_le_bytes());
            return 0;
        }
        _ => {}
    }

    // The network interfaces' (src/net/iface.rs), on any socket.
    if (0x8900..0x89FF).contains(&request) {
        let inet = with_kernel_page_table(|| file::inet_of(fd).is_some());
        if inet || with_kernel_page_table(|| file::is_unix_socket(fd)) {
            return crate::net::iface::ioctl(request, arg, inet);
        }
    }

    // SIOCOUTQ, which is TIOCOUTQ on a terminal.
    if request == 0x5411 {
        if let Some(unsent) = with_kernel_page_table(|| file::bytes_unsent(fd)) {
            return match unsent {
                Err(errno) => -errno,
                Ok(_) if !user_range_ok(arg, 4, true) => -EFAULT,
                Ok(count) => {
                    copy_to_user(arg, &(count as i32).to_le_bytes());
                    0
                }
            };
        }
    }
    if with_kernel_page_table(|| file::is_random_device(fd)) == Ok(true) {
        return random_ioctl(request, arg);
    }
    if let Some(device) = with_kernel_page_table(|| file::drawing_device(fd)) {
        return match &*KernelOwned::new(device) {
            file::DrawingDevice::Input(reader) => input_ioctl(reader, request, arg),
            file::DrawingDevice::Screen(screen) => screen_ioctl(screen, request, arg),
        };
    }
    terminal_ioctl(fd, request, arg)
}

/// The keyboard's and the mouse's, as Linux's `evdev_do_ioctl`: a question
/// has the size of its answer in it.
fn input_ioctl(reader: &alloc::sync::Arc<crate::input::Reader>, request: u64, arg: u64) -> i64 {
    const EVIOCGRAB: u64 = 0x4004_4590;
    const EVIOCSCLOCKID: u64 = 0x4004_45A0;
    const ANSWERS: u64 = 2; // in the top two bits
    match request {
        EVIOCGRAB => return kernel(|| reader.take(arg != 0).map(|()| 0)),
        EVIOCSCLOCKID => {
            if !user_range_ok(arg, 4, false) {
                return -EFAULT;
            }
            let mut clock = [0; 4];
            copy_from_user(arg, &mut clock);
            return kernel(|| reader.set_clock(u32::from_le_bytes(clock) as u64).map(|()| 0));
        }
        _ => {}
    }
    if request >> 30 != ANSWERS || request >> 8 & 0xFF != b'E' as u64 {
        return -EINVAL;
    }
    let (number, size) = (request as u8, (request >> 16 & 0x3FFF) as usize);
    let mut answer = [0; 256];
    let count = kernel(|| reader.ask(number, &mut answer).map(|count| count as i64));
    if count < 0 {
        return count;
    }
    let count = size.min(count as usize);
    if count > 0 && !user_range_ok(arg, count, true) {
        return -EFAULT;
    }
    copy_to_user(arg, &answer[..count]);
    // The version, the maker's numbers, the repeat rate and what ways there
    // are (from 0x40 on) are of one size.
    if number < 6 || number >= 0x40 { 0 } else { count as i64 }
}

/// The screen's, as Linux's `do_fb_ioctl`. It has one size, which nothing
/// changes.
fn screen_ioctl(screen: &crate::display::Screen, request: u64, arg: u64) -> i64 {
    const FBIOGET_VSCREENINFO: u64 = 0x4600;
    const FBIOPUT_VSCREENINFO: u64 = 0x4601;
    const FBIOGET_FSCREENINFO: u64 = 0x4602;
    const FBIOPAN_DISPLAY: u64 = 0x4606;
    const TRUE_COLOUR: u32 = 2;
    // struct fb_var_screeninfo
    let mut changing = [0; 160];
    let mut put = |index: usize, value: u32| changing[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    for (index, value) in [(0, screen.width), (1, screen.height), (2, screen.width), (3, screen.height), (6, 32)] {
        put(index, value);
    }
    let (red, blue) = if screen.red_first { (0, 16) } else { (16, 0) };
    for (colour, offset) in [red, 8, blue].into_iter().enumerate() {
        put(8 + 3 * colour, offset);
        put(9 + 3 * colour, 8);
    }
    put(22, u32::MAX); // its size in millimetres: not known
    put(23, u32::MAX);
    match request {
        FBIOGET_VSCREENINFO => {
            if !user_range_ok(arg, changing.len(), true) {
                return -EFAULT;
            }
            copy_to_user(arg, &changing);
            0
        }
        // What it is already is fine.
        FBIOPUT_VSCREENINFO | FBIOPAN_DISPLAY => {
            let mut asked = [0; 160];
            if !user_range_ok(arg, asked.len(), false) {
                return -EFAULT;
            }
            copy_from_user(arg, &mut asked);
            // (Panning only looks at the offsets.)
            let compared = if request == FBIOPAN_DISPLAY { 16..24 } else { 0..28 };
            if asked[compared.clone()] == changing[compared] { 0 } else { -EINVAL }
        }
        FBIOGET_FSCREENINFO => {
            // struct fb_fix_screeninfo
            let mut fixed = [0; 80];
            fixed[..6].copy_from_slice(b"velora");
            fixed[16..24].copy_from_slice(&screen.address.to_le_bytes());
            fixed[24..28].copy_from_slice(&(screen.bytes() as u32).to_le_bytes());
            fixed[36..40].copy_from_slice(&TRUE_COLOUR.to_le_bytes());
            fixed[48..52].copy_from_slice(&screen.pitch.to_le_bytes());
            if !user_range_ok(arg, fixed.len(), true) {
                return -EFAULT;
            }
            copy_to_user(arg, &fixed);
            0
        }
        _ => -ENOTTY,
    }
}

/// The console's own requests: who draws on the screen (KDSETMODE), and
/// whether what's typed goes to the terminal (KDSKBMODE). As on Linux, for
/// whoever has the console as its terminal, or root; unlike there, all of it
/// is undone when the process ends. None for any other request.
fn console_ioctl(request: u64, arg: u64) -> Option<i64> {
    const KDGKBTYPE: u64 = 0x4B33;
    const KDSETMODE: u64 = 0x4B3A;
    const KDGETMODE: u64 = 0x4B3B;
    const KDGKBMODE: u64 = 0x4B44;
    const KDSKBMODE: u64 = 0x4B45;
    const K_UNICODE: u32 = 3;
    const K_OFF: u32 = 4;
    let give = |answer: &[u8]| {
        if !user_range_ok(arg, answer.len(), true) {
            return -EFAULT;
        }
        copy_to_user(arg, answer);
        0
    };
    let allowed = || {
        with_kernel_page_table(|| {
            matches!(crate::tty::controlling(scheduler::current_sid()), Some(crate::tty::Line::Console))
                || cred::current().capable(cred::CAP_SYS_TTY_CONFIG)
        })
    };
    Some(match request {
        KDGKBTYPE => give(&[2]), // an ordinary one
        KDGETMODE => give(&(crate::display::taken() as u32).to_le_bytes()),
        KDGKBMODE => give(&if crate::display::terminal_typed() { K_UNICODE } else { K_OFF }.to_le_bytes()),
        KDSETMODE | KDSKBMODE if !allowed() => -EPERM,
        KDSETMODE => match arg {
            0 | 1 => kernel(|| crate::display::set_graphics(arg == 1).map(|()| 0)),
            _ => -EINVAL,
        },
        KDSKBMODE => match arg {
            1 | 3 => kernel(|| crate::display::set_terminal_typed(true).map(|()| 0)),
            4 => kernel(|| crate::display::set_terminal_typed(false).map(|()| 0)),
            _ => -EINVAL, // the keyboard's bytes as they are: see /dev/input
        },
        _ => return None,
    })
}

/// The terminal requests, on a terminal or a pty's master, which for most
/// of them stands for the terminal, as on Linux.
fn terminal_ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    use crate::tty::{Terminal, Termios, TERMIOS_SIZE};
    const TCGETS: u64 = 0x5401;
    const TCSETS: u64 = 0x5402;
    const TCSETSW: u64 = 0x5403;
    const TCSETSF: u64 = 0x5404;
    const TCSBRK: u64 = 0x5409;
    const TCXONC: u64 = 0x540A;
    const TCFLSH: u64 = 0x540B;
    const TIOCSCTTY: u64 = 0x540E;
    const TIOCGPGRP: u64 = 0x540F;
    const TIOCSPGRP: u64 = 0x5410;
    const TIOCOUTQ: u64 = 0x5411;
    const TIOCSWINSZ: u64 = 0x5414;
    const TIOCNOTTY: u64 = 0x5422;
    const TIOCGETD: u64 = 0x5424;
    const TIOCGSID: u64 = 0x5429;
    const TIOCGPTN: u64 = 0x8004_5430;
    const TIOCSPTLCK: u64 = 0x4004_5431;
    const TIOCSIG: u64 = 0x4004_5436;
    const TIOCGPTLCK: u64 = 0x8004_5439;
    const TIOCGPTPEER: u64 = 0x5441;

    // The terminal is on the kernel's heap: `on` runs something on it.
    fn on<R>(fd: u64, f: impl FnOnce(&Terminal, bool) -> Result<R, Error>) -> Result<R, Error> {
        with_kernel_page_table(|| {
            let (terminal, master) = file::terminal_behind(fd)?;
            f(&terminal, master)
        })
    }
    let master = match on(fd, |terminal, master| Ok((master, terminal.hung_up()))) {
        Err(errno) => return -errno,
        // As Linux's `hung_up_tty_ioctl`.
        Ok((false, true)) => return if request == TIOCSPGRP { -ENOTTY } else { -EIO },
        Ok((master, _)) => master,
    };
    if request >> 8 == b'K' as u64
        && on(fd, |terminal, _| Ok(terminal.pty().is_none())) == Ok(true)
        && let Some(result) = console_ioctl(request, arg)
    {
        return result;
    }
    let (size, writes) = match request {
        TCGETS => (TERMIOS_SIZE, true),
        TCSETS | TCSETSW | TCSETSF => (TERMIOS_SIZE, false),
        TIOCGWINSZ => (8, true),
        TIOCSWINSZ => (8, false),
        TIOCGPGRP | TIOCGSID | TIOCOUTQ | TIOCGETD => (4, true),
        TIOCSPGRP => (4, false),
        TIOCGPTN | TIOCGPTLCK if master => (4, true),
        TIOCSPTLCK if master => (4, false),
        _ => (0, false),
    };
    if size > 0 && !user_range_ok(arg, size, writes) {
        return -EFAULT;
    }
    let mut raw = [0u8; TERMIOS_SIZE];
    if !writes {
        copy_from_user(arg, &mut raw[..size]);
    }
    let int = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let give = |value: u32| {
        copy_to_user(arg, &value.to_le_bytes());
        0
    };

    // A background job changing the terminal's settings stops (SIGTTOU).
    if matches!(request, TCSETS | TCSETSW | TCSETSF | TCSBRK | TCXONC | TCFLSH | TIOCSPGRP) {
        if let Err(errno) = process::terminal_access(fd, process::TerminalUse::Configure) {
            // Linux's tiocspgrp turns the orphaned group's EIO into ENOTTY.
            return if request == TIOCSPGRP && errno == EIO { -ENOTTY } else { -errno };
        }
    }
    let result = match request {
        TCGETS => on(fd, |terminal, _| Ok(terminal.termios())).map(|termios| {
            copy_to_user(arg, &termios.to_bytes());
            0
        }),
        TCSETS | TCSETSW | TCSETSF => on(fd, |terminal, _| {
            if request == TCSETSF {
                terminal.flush_input();
            }
            terminal.set_termios(Termios::from_bytes(&raw));
            Ok(0)
        }),
        // Output is always as good as sent, and there's no line to break.
        TCSBRK => Ok(0),
        TCXONC => on(fd, |terminal, _| {
            match arg {
                0 | 1 => terminal.set_stopped(arg == 0),
                2 | 3 => {} // would send Ctrl+S or Ctrl+Q to a real line
                _ => return Err(EINVAL),
            }
            Ok(0)
        }),
        TCFLSH => on(fd, |terminal, master| {
            // Each end's input is the other's output.
            let (typed, shown) = match (arg, master) {
                (0, false) | (1, true) => (true, false),
                (1, false) | (0, true) => (false, true),
                (2, _) => (true, true),
                _ => return Err(EINVAL),
            };
            if typed {
                terminal.flush_input();
            }
            if shown && let Some(pty) = terminal.pty() {
                pty.flush_output();
                scheduler::wake(terminal.channel());
            }
            Ok(0)
        }),
        TIOCOUTQ | TIOCGETD => Ok(give(0)),
        TIOCGWINSZ => on(fd, |terminal, _| Ok(terminal.window())).map(|window| {
            // struct winsize { rows, cols, xpixel, ypixel }, all u16.
            for (at, value) in (0..).step_by(2).zip(window) {
                copy_to_user(arg + at, &value.to_le_bytes());
            }
            0
        }),
        TIOCSWINSZ => on(fd, |terminal, _| {
            // The console's is what it is.
            if terminal.pty().is_some() {
                terminal.set_window([0, 2, 4, 6].map(|at| u16::from_le_bytes([raw[at], raw[at + 1]])));
            }
            Ok(0)
        }),
        TIOCSCTTY => on(fd, |terminal, master| {
            // Make this the caller's controlling terminal, as Linux's
            // tiocsctty: only for a session leader that has none, and not
            // while it's another session's, unless `arg` is 1 and it's root.
            let me = scheduler::current_tgid();
            let leader = scheduler::current_sid() == me;
            if leader && terminal.session() == me {
                return Ok(0);
            }
            let root = cred::current().capable(cred::CAP_SYS_ADMIN);
            if master || !leader || crate::tty::controlling(me).is_some() || (terminal.taken() && !(arg == 1 && root)) {
                return Err(EPERM);
            }
            terminal.control(me, scheduler::pgid_of(0).unwrap_or(me));
            Ok(0)
        }),
        TIOCNOTTY => on(fd, |terminal, master| {
            if master || terminal.session() != scheduler::current_sid() {
                return Err(ENOTTY);
            }
            crate::tty::leave(false);
            Ok(0)
        }),
        TIOCGPGRP | TIOCGSID => on(fd, |terminal, master| {
            let state = terminal.job_control();
            if !master && state.session != scheduler::current_sid() {
                return Err(ENOTTY);
            }
            match request {
                TIOCGSID if state.session == 0 => Err(ENOTTY),
                TIOCGSID => Ok(state.session as u32),
                _ => Ok(state.foreground as u32),
            }
        })
        .map(give),
        // As Linux's tiocspgrp: a group that exists, in the caller's
        // session, which must be the terminal's.
        TIOCSPGRP => on(fd, |terminal, _| {
            let session = scheduler::current_sid();
            if terminal.session() != session {
                return Err(ENOTTY);
            }
            if int < 0 {
                return Err(EINVAL);
            }
            match scheduler::group_session(int as u64) {
                None => Err(ESRCH),
                Some(other) if other != session => Err(EPERM),
                Some(_) => {
                    terminal.set_foreground_group(int as u64);
                    Ok(0)
                }
            }
        }),
        TIOCGPTN | TIOCGPTLCK if master => on(fd, |terminal, _| {
            let pty = terminal.pty().ok_or(ENOTTY)?;
            Ok(if request == TIOCGPTN { pty.index } else { pty.locked() as u32 })
        })
        .map(give),
        TIOCSPTLCK if master => on(fd, |terminal, _| {
            terminal.pty().ok_or(ENOTTY)?.lock(int != 0);
            Ok(0)
        }),
        TIOCSIG if master => on(fd, |terminal, _| {
            use crate::signal::{SIGINT, SIGQUIT, SIGTSTP};
            let signal = [SIGINT, SIGQUIT, SIGTSTP].into_iter().find(|&signal| signal as u64 == arg).ok_or(EINVAL)?;
            crate::signal::send_to_group(terminal.foreground_group(), signal);
            Ok(0)
        }),
        TIOCGPTPEER if master => return kernel(|| file::open_peer(fd, arg).map(|fd| fd as i64)),
        _ => Err(ENOTTY),
    };
    result.unwrap_or_else(|errno| -errno)
}

/// prctl(option, arg): the process name (PR_SET_NAME / PR_GET_NAME), which
/// `/proc/<pid>/comm` and `ps` show; and which privileges it can keep or
/// get.
fn linux_prctl(option: u64, arg: u64) -> i64 {
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    const PR_GET_DUMPABLE: u64 = 3;
    const PR_SET_DUMPABLE: u64 = 4;
    const PR_GET_KEEPCAPS: u64 = 7;
    const PR_SET_KEEPCAPS: u64 = 8;
    const PR_CAPBSET_READ: u64 = 23;
    const PR_CAPBSET_DROP: u64 = 24;
    const PR_SET_NO_NEW_PRIVS: u64 = 38;
    const PR_GET_NO_NEW_PRIVS: u64 = 39;
    match option {
        PR_SET_NAME => {
            let mut name = [0u8; 256];
            match copy_c_string(arg, &mut name) {
                Ok(len) => {
                    scheduler::set_current_name(&name[..len]);
                    0
                }
                Err(errno) => -errno,
            }
        }
        PR_GET_NAME => {
            if !user_range_ok(arg, 16, true) {
                return -EFAULT;
            }
            copy_to_user(arg, &scheduler::current_name());
            0
        }
        PR_GET_DUMPABLE => scheduler::dumpable() as i64,
        PR_SET_DUMPABLE if arg > 1 => -EINVAL,
        PR_SET_DUMPABLE => {
            scheduler::set_dumpable(arg == 1);
            0
        }
        PR_GET_KEEPCAPS => cred::current().keep_capabilities as i64,
        PR_SET_KEEPCAPS if arg > 1 => -EINVAL,
        PR_SET_KEEPCAPS => change_ids(|who| {
            who.keep_capabilities = arg == 1;
            Ok(())
        }),
        PR_GET_NO_NEW_PRIVS => cred::current().no_new_privileges as i64,
        PR_SET_NO_NEW_PRIVS if arg != 1 => -EINVAL,
        PR_SET_NO_NEW_PRIVS => change_ids(|who| {
            who.no_new_privileges = true; // for good
            Ok(())
        }),
        PR_CAPBSET_READ | PR_CAPBSET_DROP if arg > cred::CAP_LAST as u64 => -EINVAL,
        PR_CAPBSET_READ => (cred::current().bounding >> arg & 1) as i64,
        PR_CAPBSET_DROP => change_ids(|who| {
            if !who.capable(cred::CAP_SETPCAP) {
                return Err(EPERM);
            }
            who.bounding &= !(1 << arg);
            Ok(())
        }),
        _ => -EINVAL,
    }
}

/// A poll/select timeout, read in: its deadline in nanoseconds since
/// boot, and whether it was zero (Linux leaves a zero timeout as it is
/// rather than writing back the time left).
#[derive(Clone, Copy)]
struct Timeout {
    deadline: u64,
    zero: bool,
}

impl Timeout {
    fn after(nanos: u64) -> Timeout {
        Timeout { deadline: crate::time::uptime_nanos().saturating_add(nanos), zero: nanos == 0 }
    }

    /// The time left before the deadline, in nanoseconds (0 once past).
    fn left(&self) -> u64 {
        self.deadline.saturating_sub(crate::time::uptime_nanos())
    }
}

/// Read a timeout of two i64 words at `ptr` (NULL: none, wait forever):
/// seconds and then a fraction counted in units of `unit` nanoseconds,
/// `struct timespec` (unit 1) or `struct timeval` (unit 1000). EINVAL if
/// either is negative; a timespec's nanoseconds must also be under a
/// second, while a timeval's microseconds may run over, as Linux's select
/// allows.
fn read_timeout(ptr: u64, unit: u64) -> Result<Option<Timeout>, Error> {
    if ptr == 0 {
        return Ok(None);
    }
    if !user_range_ok(ptr, 16, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 16];
    copy_from_user(ptr, &mut raw);
    let seconds = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let fraction = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    if seconds < 0 || fraction < 0 || (unit == 1 && fraction >= 1_000_000_000) {
        return Err(EINVAL);
    }
    let nanos = (seconds as u64).saturating_mul(1_000_000_000).saturating_add((fraction as u64).saturating_mul(unit));
    Ok(Some(Timeout::after(nanos)))
}

/// Write the time left back to the timeout at `ptr`, in the same form
/// `read_timeout` read it, as Linux's poll family does (so a program
/// calling select in a loop can see what's left). Not for a zero timeout,
/// nor if the memory has become unwritable since.
fn write_timeout_left(ptr: u64, timeout: Option<Timeout>, unit: u64) {
    let Some(timeout) = timeout.filter(|t| !t.zero) else { return };
    let left = timeout.left();
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&(left / 1_000_000_000).to_le_bytes());
    raw[8..16].copy_from_slice(&((left % 1_000_000_000) / unit).to_le_bytes());
    if user_range_ok(ptr, 16, true) {
        copy_to_user(ptr, &raw);
    }
}

/// Run `wait` under the signal mask at `mask_ptr` (`size` bytes; none if
/// NULL), restoring the old one afterwards unless a signal interrupted it
/// (see `process::end_wait_mask`). For ppoll and pselect6, whose point is
/// unblocking a signal only while waiting, with no gap between the two.
fn with_wait_mask(mask_ptr: u64, size: u64, wait: impl FnOnce() -> i64) -> i64 {
    let installed = match process::begin_wait_mask(mask_ptr, size) {
        Ok(installed) => installed,
        Err(errno) => return -errno,
    };
    let result = wait();
    process::end_wait_mask(installed, result);
    result
}

/// ppoll(fds, nfds, timeout, sigmask, sigsetsize): poll with a `struct
/// timespec` timeout (NULL for none), waiting under `sigmask` if given.
fn linux_ppoll(fds: u64, count: u64, timeout_ptr: u64, mask: u64, mask_size: u64) -> i64 {
    let timeout = match read_timeout(timeout_ptr, 1) {
        Ok(timeout) => timeout,
        Err(errno) => return -errno,
    };
    let result = with_wait_mask(mask, mask_size, || process::poll_until(fds, count, timeout.map(|t| t.deadline)));
    write_timeout_left(timeout_ptr, timeout, 1);
    result
}

/// select(n, readfds, writefds, exceptfds, timeout): `process::select`
/// with a `struct timeval` timeout (NULL for none).
fn linux_select(n: u64, read: u64, write: u64, except: u64, timeout_ptr: u64) -> i64 {
    let timeout = match read_timeout(timeout_ptr, 1000) {
        Ok(timeout) => timeout,
        Err(errno) => return -errno,
    };
    let result = process::select(n, [read, write, except], timeout.map(|t| t.deadline));
    write_timeout_left(timeout_ptr, timeout, 1000);
    result
}

/// pselect6(n, readfds, writefds, exceptfds, timeout, sigmask): select
/// with a `struct timespec` timeout, waiting under a signal mask. The
/// sixth argument points at a pair (mask pointer, mask size), since a
/// syscall has only six arguments; NULL for no mask.
fn linux_pselect6(n: u64, read: u64, write: u64, except: u64, timeout_ptr: u64, mask_pair: u64) -> i64 {
    let timeout = match read_timeout(timeout_ptr, 1) {
        Ok(timeout) => timeout,
        Err(errno) => return -errno,
    };
    let (mut mask, mut mask_size) = (0, 0);
    if mask_pair != 0 {
        if !user_range_ok(mask_pair, 16, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 16];
        copy_from_user(mask_pair, &mut raw);
        mask = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        mask_size = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    }
    let result = with_wait_mask(mask, mask_size, || {
        process::select(n, [read, write, except], timeout.map(|t| t.deadline))
    });
    write_timeout_left(timeout_ptr, timeout, 1);
    result
}

/// epoll_wait / epoll_pwait(epfd, events, maxevents, timeout_ms, sigmask,
/// sigsetsize): `epoll::wait` with a timeout in milliseconds (negative
/// for none), waiting under `sigmask` if given.
fn linux_epoll_pwait(epfd: u64, events: u64, max: u64, timeout_ms: u64, mask: u64, mask_size: u64) -> i64 {
    let timeout_ms = timeout_ms as i32;
    let deadline = (timeout_ms >= 0).then(|| Timeout::after(timeout_ms as u64 * 1_000_000).deadline);
    with_wait_mask(mask, mask_size, || crate::epoll::wait(epfd, events, max, deadline))
}

/// epoll_pwait2: epoll_pwait with a `struct timespec` timeout (NULL for
/// none). The time left isn't written back, as on Linux.
fn linux_epoll_pwait2(epfd: u64, events: u64, max: u64, timeout_ptr: u64, mask: u64, mask_size: u64) -> i64 {
    let timeout = match read_timeout(timeout_ptr, 1) {
        Ok(timeout) => timeout,
        Err(errno) => return -errno,
    };
    with_wait_mask(mask, mask_size, || crate::epoll::wait(epfd, events, max, timeout.map(|t| t.deadline)))
}

/// getresuid and getresgid: the real, effective and saved ids.
fn linux_getresid(ids: cred::Ids, to: [u64; 3]) -> i64 {
    for (ptr, id) in to.into_iter().zip([ids.real, ids.effective, ids.saved]) {
        if !user_range_ok(ptr, 4, true) {
            return -EFAULT;
        }
        copy_to_user(ptr, &id.to_le_bytes());
    }
    0
}

/// close_range(first, last, flags): the descriptors are ints, but `last`
/// is usually given as the largest unsigned one.
fn linux_close_range(first: u64, last: u64, flags: u64) -> i64 {
    /// Its own copy of the table first: only for threads sharing it, which
    /// this doesn't support.
    const CLOSE_RANGE_UNSHARE: u64 = 2;
    const CLOSE_RANGE_CLOEXEC: u64 = 4;
    let (first, last) = (first as u32 as u64, last as u32 as u64);
    let shared = flags & CLOSE_RANGE_UNSHARE != 0 && scheduler::has_sibling_threads();
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 || first > last || shared {
        return -EINVAL;
    }
    with_kernel_page_table(|| file::close_range(first, last, flags & CLOSE_RANGE_CLOEXEC != 0));
    0
}

/// setuid and its relatives.
fn change_ids(change: impl FnOnce(&mut cred::Credentials) -> Result<(), Error>) -> i64 {
    match cred::update(change) {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// getgroups(size, list): the groups besides its own, or with size 0 only
/// how many.
fn linux_getgroups(size: u64, list: u64) -> i64 {
    let who = cred::current();
    let groups = who.groups();
    let size = size as i32;
    if size < 0 || (size != 0 && (size as usize) < groups.len()) {
        return -EINVAL;
    }
    if size != 0 && !groups.is_empty() {
        if !user_range_ok(list, groups.len() * 4, true) {
            return -EFAULT;
        }
        for (i, group) in groups.iter().enumerate() {
            copy_to_user(list + i as u64 * 4, &group.to_le_bytes());
        }
    }
    groups.len() as i64
}

/// setgroups(size, list).
fn linux_setgroups(size: u64, list: u64) -> i64 {
    if let Err(errno) = cred::require(cred::CAP_SETGID) {
        return -errno;
    }
    let size = size as u32 as usize;
    if size > cred::MAX_GROUPS {
        return -EINVAL;
    }
    let mut raw = [0u8; cred::MAX_GROUPS * 4];
    if size > 0 {
        if !user_range_ok(list, size * 4, false) {
            return -EFAULT;
        }
        copy_from_user(list, &mut raw[..size * 4]);
    }
    let mut groups = [0u32; cred::MAX_GROUPS];
    for (group, bytes) in groups.iter_mut().zip(raw.chunks_exact(4)) {
        *group = u32::from_le_bytes(bytes.try_into().unwrap());
    }
    change_ids(|who| who.setgroups(&groups[..size]))
}

/// The header capget and capset start with: how many 32-bit words each set
/// takes, and the process. An unknown version is EINVAL, with the current
/// one written back.
fn capability_header(header: u64) -> Result<(usize, i32), Error> {
    const VERSION_1: u32 = 0x1998_0330;
    const VERSION_2: u32 = 0x2007_1026;
    const VERSION_3: u32 = 0x2008_0522;
    if !user_range_ok(header, 8, true) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 8];
    copy_from_user(header, &mut raw);
    let words = match u32::from_le_bytes(raw[..4].try_into().unwrap()) {
        VERSION_1 => 1,
        VERSION_2 | VERSION_3 => 2,
        _ => {
            copy_to_user(header, &VERSION_3.to_le_bytes());
            return Err(EINVAL);
        }
    };
    Ok((words, i32::from_le_bytes(raw[4..].try_into().unwrap())))
}

/// capget(header, data): a process's capabilities, as effective, permitted
/// and inheritable for each 32 of them.
fn linux_capget(header: u64, data: u64) -> i64 {
    let (words, pid) = match capability_header(header) {
        Ok(found) => found,
        // Without data, it's only asking for the version.
        Err(EINVAL) if data == 0 => return 0,
        Err(errno) => return -errno,
    };
    if pid < 0 {
        return -EINVAL;
    }
    let Some(who) = scheduler::credentials_of(pid as u64) else { return -ESRCH };
    if data == 0 {
        return 0;
    }
    if !user_range_ok(data, words * 12, true) {
        return -EFAULT;
    }
    for word in 0..words {
        for (i, set) in [who.effective, who.permitted, who.inheritable].into_iter().enumerate() {
            copy_to_user(data + (word * 12 + i * 4) as u64, &((set >> (32 * word)) as u32).to_le_bytes());
        }
    }
    0
}

/// capset(header, data): change its own.
fn linux_capset(header: u64, data: u64) -> i64 {
    let (words, pid) = match capability_header(header) {
        Ok(found) => found,
        Err(errno) => return -errno,
    };
    if pid != 0 && pid as u64 != scheduler::current_tgid() {
        return -EPERM;
    }
    if !user_range_ok(data, words * 12, false) {
        return -EFAULT;
    }
    let mut raw = [0u8; 24];
    copy_from_user(data, &mut raw[..words * 12]);
    let set = |i: usize| {
        let word = |w: usize| u32::from_le_bytes(raw[w * 12 + i * 4..][..4].try_into().unwrap()) as u64;
        word(0) | word(1) << 32
    };
    change_ids(|who| who.capset(set(0), set(1), set(2)))
}

/// getrlimit, setrlimit and prlimit64(pid, resource, new, old), as Linux's
/// `do_prlimit`. RLIMIT_NOFILE is real: 1024 soft and 4096 hard to start
/// with, inherited by `fork`, kept by `execve`, and what every call that
/// makes a descriptor is held to. Of the rest, the stack's soft limit is
/// `elf::STACK_LIMIT` (8 MiB) and everything else is unlimited; setting
/// them is checked and accepted, and changes nothing. Only root
/// (CAP_SYS_RESOURCE) may raise a hard limit, up to `scheduler::NR_OPEN`
/// for RLIMIT_NOFILE (EPERM past it), or touch another user's process.
///
/// `new` is read first (EFAULT), then the process found (ESRCH), then the
/// resource and values checked (EINVAL), then `old` written (EFAULT).
/// `getrlimit` (`old_required`) faults on a NULL `old`.
fn linux_prlimit(pid: u64, resource: u64, new: u64, old: u64, old_required: bool) -> i64 {
    const RLIMIT_STACK: u64 = 3;
    const RLIMIT_NOFILE: u64 = 7;
    const RLIM_NLIMITS: u64 = 16;
    let resource = resource as u32 as u64;
    let pid = pid as i32;
    let wanted = if new != 0 {
        if !user_range_ok(new, 16, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 16];
        copy_from_user(new, &mut raw);
        Some((u64::from_le_bytes(raw[0..8].try_into().unwrap()), u64::from_le_bytes(raw[8..16].try_into().unwrap())))
    } else {
        None
    };
    if pid < 0 || (pid != 0 && !scheduler::pid_exists(pid as u64)) {
        return -ESRCH;
    }
    let who = cred::current();
    if pid != 0
        && pid as u64 != scheduler::current_tgid()
        && scheduler::credentials_of(pid as u64).is_some_and(|target| !who.may_limit(&target))
    {
        return -EPERM;
    }
    if resource >= RLIM_NLIMITS {
        return -EINVAL;
    }
    if let Some((soft, hard)) = wanted {
        if soft > hard {
            return -EINVAL;
        }
        if resource == RLIMIT_NOFILE && hard > scheduler::NR_OPEN {
            return -EPERM;
        }
        // Of the others, the hard limit is infinity already.
        if resource == RLIMIT_NOFILE
            && !who.capable(cred::CAP_SYS_RESOURCE)
            && scheduler::nofile(pid as u64, None).is_ok_and(|(_, most)| hard > most)
        {
            return -EPERM;
        }
    }
    let current = match resource {
        RLIMIT_NOFILE => match scheduler::nofile(pid as u64, wanted) {
            Ok(limits) => limits,
            Err(errno) => return -errno,
        },
        RLIMIT_STACK => (crate::elf::STACK_LIMIT, u64::MAX),
        _ => (u64::MAX, u64::MAX), // RLIM_INFINITY
    };
    if old != 0 || old_required {
        if !user_range_ok(old, 16, true) {
            return -EFAULT;
        }
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&current.0.to_le_bytes());
        out[8..16].copy_from_slice(&current.1.to_le_bytes());
        copy_to_user(old, &out);
    }
    0
}

/// The size of a CPU mask in bytes, as Linux's `cpumask_size()`: enough
/// whole `long`s for every core there can be.
const CPUMASK_SIZE: u64 = (this_core::MAX as u64).div_ceil(64) * 8;

/// getcpu(cpu, node): which core this runs on, and which memory is near it
/// (there's only one kind).
fn linux_getcpu(cpu: u64, node: u64) -> i64 {
    let core = x86_64::instructions::interrupts::without_interrupts(this_core::number) as u32;
    for (at, value) in [(cpu, core), (node, 0)] {
        if at == 0 {
            continue;
        }
        if !user_range_ok(at, 4, true) {
            return -EFAULT;
        }
        copy_to_user(at, &value.to_le_bytes());
    }
    0
}

/// sched_getaffinity(pid, len, mask): which CPUs `pid` (a thread, or 0
/// for the caller) may run on, as Linux's: EINVAL if `len` is too small
/// for every CPU or not a whole number of `long`s, ESRCH for no such
/// thread; writes and returns min(len, the mask's size) bytes.
fn linux_sched_getaffinity(pid: u64, len: u64, mask: u64) -> i64 {
    let (pid, len) = (pid as i32, len as u32 as u64);
    let cores = 64 - this_core::used().leading_zeros() as u64;
    if len * 8 < cores || len & 7 != 0 {
        return -EINVAL;
    }
    if pid < 0 || (pid != 0 && !scheduler::pid_exists(pid as u64)) {
        return -ESRCH;
    }
    let size = len.min(CPUMASK_SIZE) as usize;
    // (One that has ended, but hasn't been waited for, may as well say all.)
    let bits: [u8; CPUMASK_SIZE as usize] = scheduler::affinity_of(pid as u64).unwrap_or(this_core::used()).to_le_bytes();
    if !user_range_ok(mask, size, true) {
        return -EFAULT;
    }
    copy_to_user(mask, &bits[..size]);
    size as i64
}

/// sched_setaffinity(pid, len, mask): as Linux's, the mask is read first
/// (a short one counts as zeros past its end, a long one is cut to the
/// mask's size; EFAULT), then the thread found (ESRCH); EINVAL unless it
/// names a CPU there is.
fn linux_sched_setaffinity(pid: u64, len: u64, mask: u64) -> i64 {
    let (pid, len) = (pid as i32, len as u32 as u64);
    let size = len.min(CPUMASK_SIZE) as usize;
    let mut bits = [0u8; CPUMASK_SIZE as usize];
    if size > 0 {
        if !user_range_ok(mask, size, false) {
            return -EFAULT;
        }
        copy_from_user(mask, &mut bits[..size]);
    }
    if pid < 0 || (pid != 0 && !scheduler::pid_exists(pid as u64)) {
        return -ESRCH;
    }
    if scheduler::credentials_of(pid as u64).is_some_and(|target| !cred::current().may_schedule(&target)) {
        return -EPERM;
    }
    let cores = u64::from_le_bytes(bits) & this_core::used();
    if cores == 0 {
        return -EINVAL; // no CPU it may run on
    }
    scheduler::set_affinity(pid as u64, cores);
    0
}

/// arch_prctl(code, addr): get or set the FS base, which C libraries point
/// at their thread-local storage, or the GS base, which few programs use.
fn linux_arch_prctl(code: u64, addr: u64) -> i64 {
    match code {
        ARCH_SET_FS => match VirtAddr::try_new(addr) {
            Ok(base) if addr < 0x0000_8000_0000_0000 => {
                scheduler::set_current_fs_base(base);
                0
            }
            _ => -EINVAL,
        },
        ARCH_GET_FS => {
            let base = x86_64::registers::model_specific::FsBase::read().as_u64();
            copy_to_user(addr, &base.to_le_bytes());
            0
        }
        ARCH_SET_GS => match VirtAddr::try_new(addr) {
            Ok(base) if addr < 0x0000_8000_0000_0000 => {
                x86_64::registers::model_specific::GsBase::write(base);
                0
            }
            _ => -EPERM,
        },
        ARCH_GET_GS => {
            let base = x86_64::registers::model_specific::GsBase::read().as_u64();
            copy_to_user(addr, &base.to_le_bytes());
            0
        }
        _ => -EINVAL,
    }
}

/// uname(buf): struct utsname is six 65-byte strings.
fn linux_uname(buf: u64) -> i64 {
    // sysname, nodename (hostname), release, version, machine, domainname.
    let fields = ["Velora", "velora", env!("CARGO_PKG_VERSION"), "#1", "x86_64", "(none)"];
    let mut out = [0u8; 6 * 65];
    for (i, field) in fields.iter().enumerate() {
        out[i * 65..i * 65 + field.len()].copy_from_slice(field.as_bytes());
    }
    copy_to_user(buf, &out);
    0
}

/// syslog(type, buf, len), for `dmesg`: the kernel's own messages. Reading
/// all that's kept (3), and how much that can be (10), are for anyone, as
/// on Linux by default; what the console shows (6 to 8) is accepted and
/// changes nothing. There's no reading as they come, and no clearing.
fn linux_syslog(kind: u64, buf: u64, len: u64) -> i64 {
    match kind as u32 {
        3 => {
            if buf == 0 || (len as i32) < 0 {
                return -EINVAL;
            }
            let end = crate::serial::messages_end();
            let start = end - end.min(len as usize).min(crate::serial::LOG_SIZE);
            // In parts, as the kernel's stack is small.
            let mut part = [0u8; 1024];
            let mut at = start;
            while at < end {
                let count = crate::serial::read_messages(at, &mut part[..(end - at).min(1024)]);
                copy_to_user(buf + (at - start) as u64, &part[..count]);
                at += count;
            }
            (end - start) as i64
        }
        6..=8 => 0,
        10 => crate::serial::LOG_SIZE as i64,
        _ => -EINVAL,
    }
}

/// The clocks there are, by id (a `clockid_t`, an int), as Linux's
/// `posix_clocks` table has them: REALTIME 0, MONOTONIC 1,
/// PROCESS_CPUTIME_ID 2, THREAD_CPUTIME_ID 3, MONOTONIC_RAW 4,
/// REALTIME_COARSE 5, MONOTONIC_COARSE 6, BOOTTIME 7, REALTIME_ALARM 8,
/// BOOTTIME_ALARM 9 and TAI 11; 10 was SGI_CYCLE, and is gone. Negative
/// ids name another process's or thread's CPU clock, or a clock device;
/// Velora has neither, so they're EINVAL too.
#[derive(Clone, Copy, PartialEq)]
enum Clock {
    /// The wall clock: REALTIME, REALTIME_COARSE, REALTIME_ALARM, and TAI
    /// (which is the wall clock plus the TAI offset, 0 until NTP sets it).
    Wall,
    /// Time since boot: the rest. Velora doesn't stop while suspended
    /// (BOOTTIME) or count CPU time yet (the CPUTIME clocks).
    SinceBoot,
}

fn clock_of(id: u64) -> Result<Clock, Error> {
    match id as i32 {
        0 | 5 | 8 | 11 => Ok(Clock::Wall),
        1..=4 | 6 | 7 | 9 => Ok(Clock::SinceBoot),
        _ => Err(EINVAL),
    }
}

/// clock_gettime(clock, ts): EINVAL for a clock there isn't (`clock_of`),
/// EFAULT if `ts` can't be written.
fn linux_clock_gettime(clock: u64, ts: u64) -> i64 {
    let (seconds, nanos) = match clock_of(clock) {
        Err(errno) => return -errno,
        Ok(Clock::Wall) => crate::time::now(),
        Ok(Clock::SinceBoot) => {
            let uptime = crate::time::uptime_nanos();
            (uptime / 1_000_000_000, uptime % 1_000_000_000)
        }
    };
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&seconds.to_le_bytes());
    out[8..16].copy_from_slice(&nanos.to_le_bytes());
    if !user_range_ok(ts, 16, true) {
        return -EFAULT;
    }
    copy_to_user(ts, &out);
    0
}

/// clock_getres(clock, res): every clock reads the timestamp counter, to
/// the nanosecond, so each one's resolution is 1 ns. (Linux's COARSE
/// clocks only move at its timer tick, and report its period; Velora's
/// move with the others.) EINVAL for a clock there isn't, before `res` is
/// looked at; no `res` is fine; EFAULT if it can't be written.
fn linux_clock_getres(clock: u64, res: u64) -> i64 {
    if let Err(errno) = clock_of(clock) {
        return -errno;
    }
    if res == 0 {
        return 0;
    }
    if !user_range_ok(res, 16, true) {
        return -EFAULT;
    }
    let mut out = [0u8; 16];
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    copy_to_user(res, &out);
    0
}

/// timerfd_create(clock, flags): EINVAL for a clock that timers can't have
/// (Linux's five), EPERM for one that would wake the PC up, unless it's
/// root's.
fn linux_timerfd_create(clock: u64, flags: u64) -> i64 {
    const REALTIME: i32 = 0;
    const MONOTONIC: i32 = 1;
    const BOOTTIME: i32 = 7;
    const REALTIME_ALARM: i32 = 8;
    const BOOTTIME_ALARM: i32 = 9;
    let (clock, flags) = (clock as i32, flags as u32 as u64);
    if flags & !(file::O_CLOEXEC | file::O_NONBLOCK) != 0 || !matches!(clock, REALTIME | MONOTONIC | BOOTTIME | REALTIME_ALARM | BOOTTIME_ALARM) {
        return -EINVAL;
    }
    if matches!(clock, REALTIME_ALARM | BOOTTIME_ALARM) && !crate::scheduler::current_credentials().capable(crate::cred::CAP_WAKE_ALARM) {
        return -EPERM;
    }
    let wall = matches!(clock, REALTIME | REALTIME_ALARM);
    kernel(|| {
        let handle = file::timer(flags, wall);
        let fd = crate::scheduler::fd_install(handle, flags & file::O_CLOEXEC != 0, 0).ok_or(EMFILE)?;
        Ok(fd as i64)
    })
}

/// timerfd_settime(fd, flags, new, old): the new value is read and checked
/// first, then `fd`, and the old value is written back after the timer is
/// set. TFD_TIMER_CANCEL_ON_SET is taken, but the clock is never set here.
fn linux_timerfd_settime(fd: u64, flags: u64, new: u64, old: u64) -> i64 {
    const ABSOLUTE: u32 = 1;
    const CANCEL_ON_SET: u32 = 2;
    if !user_range_ok(new, 32, false) {
        return -EFAULT;
    }
    let mut raw = [0u8; 32];
    copy_from_user(new, &mut raw);
    let word = |at: usize| i64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
    let nanos = |at: usize| (word(at) >= 0 && (0..1_000_000_000).contains(&word(at + 8))).then(|| word(at).saturating_mul(1_000_000_000).saturating_add(word(at + 8)));
    let (Some(interval), Some(value)) = (nanos(0), nanos(16)) else { return -EINVAL };
    let flags = flags as u32;
    if flags & !(ABSOLUTE | CANCEL_ON_SET) != 0 {
        return -EINVAL;
    }
    let previous = with_kernel_page_table(|| file::with_timer(fd, |timer| {
        let now = crate::timerfd::now();
        let previous = timer.left(now);
        let next = match flags & ABSOLUTE != 0 {
            // (A wall clock's time is counted from 1970, not since boot.)
            true if timer.wall => value.saturating_sub(crate::time::boot_epoch_seconds() as i64 * 1_000_000_000),
            true => value,
            false => now.saturating_add(value),
        };
        timer.set((value != 0).then_some(next), interval);
        previous
    }));
    match previous {
        Err(errno) => -errno,
        Ok(_) if old == 0 => 0,
        Ok(previous) => write_itimerspec(old, previous),
    }
}

/// timerfd_gettime(fd, value).
fn linux_timerfd_gettime(fd: u64, value: u64) -> i64 {
    match with_kernel_page_table(|| file::with_timer(fd, |timer| timer.left(crate::timerfd::now()))) {
        Err(errno) => -errno,
        Ok(left) => write_itimerspec(value, left),
    }
}

/// A `struct itimerspec`: the interval, then the time left.
fn write_itimerspec(ptr: u64, (value, interval): (i64, i64)) -> i64 {
    if !user_range_ok(ptr, 32, true) {
        return -EFAULT;
    }
    let mut out = [0u8; 32];
    let words = [interval / 1_000_000_000, interval % 1_000_000_000, value / 1_000_000_000, value % 1_000_000_000];
    for (to, word) in out.chunks_exact_mut(8).zip(words) {
        to.copy_from_slice(&word.to_le_bytes());
    }
    copy_to_user(ptr, &out);
    0
}

/// An itimerval from the program: its (value, interval) in nanoseconds.
/// EINVAL for a negative second count or microseconds past 999999, as
/// `get_itimerval` checks.
fn read_itimerval(ptr: u64) -> Result<(u64, u64), Error> {
    if !user_range_ok(ptr, 32, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 32];
    copy_from_user(ptr, &mut raw);
    let word = |at: usize| i64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
    let nanos = |sec: i64, usec: i64| -> Result<u64, Error> {
        if sec < 0 || !(0..1_000_000).contains(&usec) {
            return Err(EINVAL);
        }
        Ok((sec as u64).saturating_mul(1_000_000_000).saturating_add(usec as u64 * 1000))
    };
    let interval = nanos(word(0), word(8))?;
    let value = nanos(word(16), word(24))?;
    Ok((value, interval))
}

fn write_itimerval(ptr: u64, (value, interval): (u64, u64)) -> Result<(), Error> {
    if !user_range_ok(ptr, 32, true) {
        return Err(EFAULT);
    }
    let mut out = [0u8; 32];
    let put = |out: &mut [u8; 32], at: usize, ns: u64| {
        out[at..at + 8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
        out[at + 8..at + 16].copy_from_slice(&((ns % 1_000_000_000 / 1000) as i64).to_le_bytes());
    };
    put(&mut out, 0, interval);
    put(&mut out, 16, value);
    copy_to_user(ptr, &out);
    Ok(())
}

/// getitimer(which, value): EINVAL for a `which` other than ITIMER_REAL,
/// ITIMER_VIRTUAL and ITIMER_PROF, then EFAULT.
fn linux_getitimer(which: u64, value: u64) -> i64 {
    let which = which as i32;
    if !(0..=2).contains(&which) {
        return -EINVAL;
    }
    match write_itimerval(value, crate::scheduler::get_itimer(which as usize)) {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// setitimer(which, new, old), as Linux's: the new value is read and
/// checked first (no new value, NULL, means 0: disarm), then `which`,
/// and the old value is written back after the timer is set.
fn linux_setitimer(which: u64, new: u64, old: u64) -> i64 {
    let (value, interval) = if new == 0 {
        (0, 0)
    } else {
        match read_itimerval(new) {
            Ok(found) => found,
            Err(errno) => return -errno,
        }
    };
    let which = which as i32;
    if !(0..=2).contains(&which) {
        return -EINVAL;
    }
    let previous = crate::scheduler::set_itimer(which as usize, value, interval);
    if old != 0 {
        if let Err(errno) = write_itimerval(old, previous) {
            return -errno;
        }
    }
    0
}

/// alarm(seconds): ITIMER_REAL set to `seconds` with no interval. It
/// returns the seconds that were left, rounded to the nearest, and never
/// 0 for an alarm that was still due (`alarm_setitimer`).
fn linux_alarm(seconds: u64) -> i64 {
    let seconds = seconds as u32 as u64;
    let (left, _) = crate::scheduler::set_itimer(0, seconds * 1_000_000_000, 0);
    let (sec, nsec) = (left / 1_000_000_000, left % 1_000_000_000);
    (if (sec == 0 && nsec != 0) || nsec >= 500_000_000 { sec + 1 } else { sec }) as i64
}

/// getrandom's flags.
const GRND_NONBLOCK: u64 = 1;
const GRND_RANDOM: u64 = 2;
const GRND_INSECURE: u64 = 4;
/// The most one read or write moves, as Linux's MAX_RW_COUNT (INT_MAX
/// rounded down to a page).
const MAX_RW_COUNT: u64 = 0x7fff_f000;
/// Where the user half of the address space ends (TASK_SIZE_MAX).
const USER_END: u64 = 0x7fff_ffff_f000;

/// getrandom(buf, len, flags): `len` random bytes into `buf`
/// (src/random.rs), as Linux's: EINVAL for an unknown flag, or
/// GRND_INSECURE with GRND_RANDOM (insecure and blocking); the generator
/// is always ready, so the others change nothing. At most MAX_RW_COUNT
/// bytes; EFAULT if the range isn't in the user half at all. Otherwise
/// bytes go in until a page can't be written (EFAULT if that's the
/// first), or a signal arrives after a page or more (a short count).
fn linux_getrandom(buf: u64, len: u64, flags: u64) -> i64 {
    if flags & !(GRND_NONBLOCK | GRND_RANDOM | GRND_INSECURE) != 0
        || flags & (GRND_INSECURE | GRND_RANDOM) == GRND_INSECURE | GRND_RANDOM
    {
        return -EINVAL;
    }
    let len = len.min(MAX_RW_COUNT);
    match buf.checked_add(len) {
        Some(end) if end <= USER_END => {}
        _ => return -EFAULT,
    }
    if len == 0 {
        return 0;
    }
    let mut stream = crate::random::Stream::new();
    let mut staged = [0u8; 4096];
    let mut done = 0u64;
    while done < len {
        // A piece at a time, each within one page, so what's written
        // stops exactly where the unwritable page starts.
        let at = buf + done;
        let count = (len - done).min(4096 - at % 4096) as usize;
        if !user_range_ok(at, count, true) {
            break;
        }
        stream.fill(&mut staged[..count]);
        copy_to_user(at, &staged[..count]);
        done += count as u64;
        if done < len && done % 4096 < count as u64 && process::interrupted() {
            break; // a page or more done, and a signal waiting
        }
    }
    staged.fill(0);
    if done == 0 {
        -EFAULT
    } else {
        done as i64
    }
}

/// gettimeofday(tv, tz): the wall clock in seconds and microseconds.
fn linux_gettimeofday(tv: u64) -> i64 {
    if tv != 0 {
        let (seconds, nanos) = crate::time::now();
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&seconds.to_le_bytes());
        out[8..16].copy_from_slice(&(nanos / 1000).to_le_bytes());
        copy_to_user(tv, &out);
    }
    0
}

/// nanosleep(req, rem) and clock_nanosleep(clock, flags, req, rem): wait
/// until the requested time has passed, letting other threads run
/// meanwhile. With TIMER_ABSTIME in `flags`, `req` is a time on `clock` to
/// wait until rather than a duration. A signal cuts it short with EINTR,
/// and then a relative sleep writes the time it had left to `rem` (if
/// there is one), as `hrtimer_nanosleep`; EFAULT if it can't.
fn linux_nanosleep(clock: u64, flags: u64, req: u64, rem: u64) -> i64 {
    const TIMER_ABSTIME: u64 = 1;
    let mut ts = [0u8; 16];
    if !user_range_ok(req, 16, false) {
        return -EFAULT;
    }
    copy_from_user(req, &mut ts);
    let seconds = i64::from_le_bytes(ts[0..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(ts[8..16].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return -EINVAL;
    }
    let requested = (seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64);

    let deadline = if flags & TIMER_ABSTIME != 0 {
        // Convert a time on `clock` into one on the uptime clock.
        let now_on_clock = if clock == 0 {
            let (s, n) = crate::time::now();
            s * 1_000_000_000 + n
        } else {
            crate::time::uptime_nanos()
        };
        crate::time::uptime_nanos().saturating_add(requested.saturating_sub(now_on_clock))
    } else {
        crate::time::uptime_nanos().saturating_add(requested)
    };
    let wait = scheduler::Wait::new(&[], Some(deadline));
    while crate::time::uptime_nanos() < deadline {
        if process::interrupted() {
            if rem != 0 && flags & TIMER_ABSTIME == 0 {
                if !user_range_ok(rem, 16, true) {
                    return -EFAULT;
                }
                let left = deadline.saturating_sub(crate::time::uptime_nanos());
                let mut out = [0u8; 16];
                out[0..8].copy_from_slice(&(left / 1_000_000_000).to_le_bytes());
                out[8..16].copy_from_slice(&(left % 1_000_000_000).to_le_bytes());
                copy_to_user(rem, &out);
            }
            return -EINTR;
        }
        wait.sleep();
    }
    0
}

/// sysinfo(info): uptime, memory and process count. struct sysinfo on
/// x86-64: uptime (i64), loads[3] (u64), totalram, freeram, sharedram,
/// bufferram, totalswap, freeswap (u64 each), procs (u16), padding,
/// totalhigh, freehigh (u64), mem_unit (u32): 112 bytes in all.
fn linux_sysinfo(info: u64) -> i64 {
    // The memory map and free list live in kernel-only memory.
    let (total, free) = with_kernel_page_table(crate::memory::memory_stats);
    let mut out = [0u8; 112];
    out[0..8].copy_from_slice(&(crate::time::uptime_nanos() / 1_000_000_000).to_le_bytes());
    // loads stay 0: no load average is kept.
    out[32..40].copy_from_slice(&total.to_le_bytes());
    out[40..48].copy_from_slice(&free.to_le_bytes());
    out[80..82].copy_from_slice(&1u16.to_le_bytes()); // procs: no process list to count yet
    out[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit: sizes are in bytes
    copy_to_user(info, &out);
    0
}

fn page_align_up(value: u64) -> Option<u64> {
    Some(value.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1))
}

/// brk(addr): move the end of the heap to `addr` and return the new end, or
/// return the current end unchanged if `addr` is 0, out of range, or can't
/// be satisfied (that's how Linux reports failure here, not -errno). C
/// libraries call brk(0) first to learn where the heap is. Shrinking
/// unmaps the pages given back, as Linux does, so growing again maps
/// fresh zeroed ones.
fn linux_brk(addr: u64) -> i64 {
    let mut memory = scheduler::current_user_memory();
    if memory.brk_start == 0 || addr < memory.brk_start || addr > memory.brk_start + BRK_MAX {
        return memory.brk as i64;
    }
    let (Some(mapped_end), Some(wanted_end)) = (page_align_up(memory.brk), page_align_up(addr)) else {
        return memory.brk as i64;
    };
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    if wanted_end > mapped_end {
        let count = (wanted_end - mapped_end) / PAGE_SIZE;
        if !with_kernel_page_table(|| crate::memory::map_user_pages(table, mapped_end, count, offset)) {
            return memory.brk as i64;
        }
    } else if wanted_end < mapped_end {
        let count = (mapped_end - wanted_end) / PAGE_SIZE;
        with_kernel_page_table(|| crate::memory::unmap_user_pages(table, wanted_end, count, offset));
    }
    memory.brk = addr;
    scheduler::set_current_user_memory(memory);
    addr as i64
}

/// reboot(magic1, magic2, cmd, arg): restart, power off or halt the
/// machine at once (src/power.rs), as `reboot -f` asks, once what's been
/// written is on the disk. (Linux leaves that to the caller; BusyBox calls
/// `sync` first anyway.) Or turn Ctrl+Alt+Del's
/// immediate restart on or off. EINVAL for the wrong magic numbers or an
/// unknown command, as on Linux; EPERM for anyone but root.
fn linux_reboot(magic1: u64, magic2: u64, cmd: u64) -> i64 {
    const MAGIC1: u32 = 0xFEE1_DEAD;
    if let Err(errno) = cred::require(cred::CAP_SYS_BOOT) {
        return -errno;
    }
    // Linus Torvalds' and his daughters' birthdays, as Linux checks.
    const MAGIC2: [u32; 4] = [672_274_793, 85_072_278, 369_367_448, 537_993_216];
    if magic1 as u32 != MAGIC1 || !MAGIC2.contains(&(magic2 as u32)) {
        return -EINVAL;
    }
    use crate::power::{perform, set_ctrl_alt_del_restarts, Action};
    if !matches!(cmd as u32, 0 | 0x89AB_CDEF) {
        with_kernel_page_table(|| {
            crate::cache::sync_all();
            let _ = crate::usb::files::flush_all();
        });
    }
    match cmd as u32 {
        0x0123_4567 | 0xA1B2_C3D4 => perform(Action::Restart), // RESTART, RESTART2
        0x4321_FEDC => perform(Action::PowerOff),
        0xCDEF_0123 => perform(Action::Halt),
        0x89AB_CDEF => {
            set_ctrl_alt_del_restarts(true);
            0
        }
        0 => {
            set_ctrl_alt_del_restarts(false);
            0
        }
        _ => -EINVAL,
    }
}

/// mmap(addr, length, prot, flags, fd, offset). Without MAP_FIXED, the
/// address hint is taken if nothing is mapped there (a dynamic linker run
/// as a command asks for a fixed-address program's own address this way,
/// and gives up if it lands elsewhere), except over the stack's reserved
/// region; otherwise the lowest free range of the `mmap` region
/// (`memory::find_free_range`), so a range `munmap` freed is handed out
/// again. MAP_FIXED maps exactly at `addr`, replacing whatever the
/// program had mapped there: how a dynamic linker lays out a library's
/// segments in the space it reserved with a first `mmap`, or, run as a
/// command, places a program at its fixed address. Anywhere in the user
/// half, except over the kernel's own pages in the address space
/// (`memory::user_pages_replaceable`): ENOMEM for those.
/// MAP_FIXED_NOREPLACE maps exactly at `addr` too, but only if nothing is
/// there: EEXIST otherwise. MAP_SHARED_VALIDATE refuses, for a file, any
/// flag Linux wouldn't take from it (EOPNOTSUPP); plain MAP_SHARED
/// ignores unknown flags.
///
/// - Anonymous memory (or /dev/zero) is zeroed pages. Private, each gets
///   its memory when it's first touched (`memory::ZERO_FILL`). Shared, it's marked
///   `SHARED_MAPPING`, so a `fork` child shares it rather than copying it.
/// - A file is mapped straight from the page cache (src/cache.rs), each
///   page counted as one more sharer of its frame. Private, it's mapped
///   copy-on-write, so the program's first write to a page gives it its own
///   copy and the file never changes. Shared, a writable mapping writes the
///   cache's page itself, and so the file (written back on `msync`,
///   `munmap`, exit, or whenever the file is), and other processes mapping
///   or reading it see the change at once.
///
/// Pages can be executed only with PROT_EXEC and written only with
/// PROT_WRITE; with none of PROT_READ, PROT_WRITE and PROT_EXEC
/// (PROT_NONE) they can't be touched at all. Pages that start past the end
/// of the file get `memory::PAST_END` markers: part of the mapping, with
/// no memory behind them, so touching one is SIGBUS, as on Linux.
fn linux_mmap(addr: u64, length: u64, prot: u64, flags: u64, fd: u64, offset: u64) -> i64 {
    let replace = flags & MAP_FIXED != 0 && flags & MAP_FIXED_NOREPLACE == 0;
    let exact = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    if length == 0 || offset % PAGE_SIZE != 0 || (exact && addr % PAGE_SIZE != 0) {
        return -EINVAL;
    }
    let shared = match flags & MAP_TYPE {
        MAP_PRIVATE => false,
        MAP_SHARED | MAP_SHARED_VALIDATE => true,
        _ => return -EINVAL,
    };
    if flags & MAP_TYPE == MAP_SHARED_VALIDATE && flags & MAP_ANONYMOUS == 0 && flags & !MAP_LEGACY_FLAGS != 0 {
        return -EOPNOTSUPP;
    }
    // Whichever way this returns, `source` (which may hold a page-cache
    // inode, on the kernel heap) is dropped under the kernel's page table.
    let source = KernelOwned::new(if flags & MAP_ANONYMOUS != 0 {
        file::MmapSource::Zero
    } else {
        match with_kernel_page_table(|| file::mmap_source(fd)) {
            Ok(source) => source,
            Err(errno) => return -errno,
        }
    });
    // Checked before MAP_FIXED unmaps anything, so a refused mapping
    // leaves the old one in place.
    if let file::MmapSource::File(_, writable_fd) | file::MmapSource::Shared(_, writable_fd) | file::MmapSource::Screen(_, writable_fd) = &*source {
        if shared && prot & PROT_WRITE != 0 && !*writable_fd {
            return -EACCES;
        }
    }
    let sealed = matches!(&*source, file::MmapSource::Shared(file, _) if with_kernel_page_table(|| !file.may_write()));
    if sealed && shared && prot & PROT_WRITE != 0 {
        return -EPERM;
    }
    let Some(length) = page_align_up(length) else { return -ENOMEM };
    if let file::MmapSource::Screen(screen, _) = &*source {
        let end = offset.checked_add(length);
        if !shared || end.is_none_or(|end| end > screen.bytes().next_multiple_of(PAGE_SIZE)) {
            return -EINVAL;
        }
    }
    let table = scheduler::current_page_table();
    let physical = crate::memory::physical_memory_offset();
    let pages = length / PAGE_SIZE;
    // Claimed before anything is unmapped or mapped, and held until this
    // returns (`MmapClaim`), so another thread mapping at the same time
    // can't be handed the same addresses.
    let free_at = |busy: &mut dyn FnMut(u64, u64) -> Option<u64>, at: u64| {
        let end = at.checked_add(length).filter(|&end| end <= crate::elf::USER_LIMIT)?;
        (crate::memory::find_free_range(table, at, end, length, physical, busy) == Some(at)).then_some(at)
    };
    if exact && addr.checked_add(length).is_none_or(|end| end > crate::elf::USER_LIMIT) {
        return -ENOMEM;
    }
    let claimed = if replace {
        scheduler::claim_mmap(length, |_| Some(addr))
    } else if exact {
        scheduler::claim_mmap(length, |busy| free_at(busy, addr))
    } else {
        scheduler::claim_mmap(length, |busy| {
            let stack = crate::elf::STACK_END - crate::elf::STACK_LIMIT..crate::elf::USER_LIMIT;
            let hint_ok = addr != 0 && addr % PAGE_SIZE == 0 && addr.saturating_add(length) <= stack.start;
            hint_ok
                .then(|| free_at(busy, addr))
                .flatten()
                .or_else(|| crate::memory::find_free_range(table, MMAP_BASE, MMAP_LIMIT, length, physical, busy))
        })
    };
    let Some(start) = claimed else {
        return if exact { -EEXIST } else { -ENOMEM };
    };
    let _claim = MmapClaim;
    if replace {
        let replaced = with_kernel_page_table(|| {
            if !crate::memory::user_pages_replaceable(table, addr, pages, false, physical) {
                return false;
            }
            sync_mapped_files(table, addr, pages, true); // what a replaced shared mapping wrote
            true
        });
        if !replaced {
            return -ENOMEM;
        }
    }
    // Not a flag to add, but NO_EXECUTE to leave off.
    let executable = if prot & PROT_EXEC != 0 { PageTableFlags::empty() } else { crate::memory::no_execute() };
    let mapped = with_kernel_page_table(|| match &*source {
        file::MmapSource::Zero => {
            if !shared {
                // Each page gets its memory when it's first touched. One
                // mapping asking for more than there is at all is refused,
                // as Linux's heuristic does, unless it's only space.
                let counted = prot & PROT_WRITE != 0 && flags & MAP_NORESERVE == 0;
                if counted && length > crate::memory::memory_stats().0 {
                    return Err(ENOMEM);
                }
                let (writable, executable) = (prot & PROT_WRITE != 0, prot & PROT_EXEC != 0);
                for i in 0..pages {
                    if !crate::memory::map_zero_fill(table, start + i * PAGE_SIZE, physical, writable, executable) {
                        crate::memory::unmap_user_pages(table, start, i, physical);
                        return Err(ENOMEM);
                    }
                }
                return Ok(());
            }
            let extra = crate::memory::SHARED_MAPPING | crate::memory::MAY_WRITE | executable;
            if crate::memory::map_user_pages_with(table, start, pages, physical, extra) { Ok(()) } else { Err(ENOMEM) }
        }
        file::MmapSource::Screen(screen, writable_fd) => {
            let flags = crate::memory::SHARED_MAPPING
                | crate::memory::GATHERED
                | crate::memory::no_execute()
                | if *writable_fd { crate::memory::MAY_WRITE } else { PageTableFlags::empty() }
                | if prot & PROT_WRITE != 0 { PageTableFlags::WRITABLE } else { PageTableFlags::empty() };
            for i in 0..pages {
                let at = x86_64::PhysAddr::new(screen.address + offset + i * PAGE_SIZE);
                let frame = x86_64::structures::paging::PhysFrame::containing_address(at);
                if !crate::memory::map_user_frame(table, start + i * PAGE_SIZE, frame, flags, physical) {
                    crate::memory::unmap_user_pages(table, start, i, physical);
                    return Err(ENOMEM);
                }
            }
            Ok(())
        }
        file::MmapSource::File(_, writable_fd) | file::MmapSource::Shared(_, writable_fd) => {
            let write = prot & PROT_WRITE != 0;
            if shared && write && !*writable_fd {
                return Err(EACCES);
            }
            // A shared mapping of a file open for writing may be made
            // writable later (`mprotect`), so its pages are tracked for
            // write-back from the start.
            let may_write = shared && *writable_fd && !sealed;
            let flags = executable
                | if may_write { crate::memory::MAY_WRITE } else { PageTableFlags::empty() }
                | if shared { PageTableFlags::empty() } else { crate::memory::PRIVATE_FILE }
                | match (shared, write) {
                    (true, true) => crate::memory::SHARED_MAPPING | PageTableFlags::WRITABLE,
                    (true, false) => crate::memory::SHARED_MAPPING,
                    (false, true) => crate::memory::COPY_ON_WRITE,
                    (false, false) => PageTableFlags::empty(),
                };
            // Read when it's touched, if it can only be read or is copied when
            // it's written: a page whose changes go to the file needs its
            // place on the disk now, as there's nobody to tell later that the
            // disk is full.
            let first = offset / PAGE_SIZE;
            if !may_write
                && let file::MmapSource::File(inode, _) = &*source
                && let Some(held) = crate::mapped::hold(inode)
            {
                let end = inode.size().div_ceil(PAGE_SIZE);
                for i in 0..pages {
                    let at = start + i * PAGE_SIZE;
                    let done = if first + i < end {
                        crate::memory::map_file_page(table, at, physical, &held, first + i, flags)
                    } else {
                        crate::memory::map_past_end(table, at, physical)
                    };
                    if !done {
                        crate::memory::unmap_user_pages(table, start, i, physical);
                        return Err(ENOMEM);
                    }
                }
                return Ok(());
            }
            for i in 0..pages {
                let frame = match source.page(offset / PAGE_SIZE + i, may_write) {
                    Ok(frame) => frame,
                    Err(ENXIO) => {
                        // Past the end of the file: the rest are markers.
                        for j in i..pages {
                            if !crate::memory::map_past_end(table, start + j * PAGE_SIZE, physical) {
                                crate::memory::unmap_user_pages(table, start, j, physical);
                                return Err(ENOMEM);
                            }
                        }
                        break;
                    }
                    Err(errno) => {
                        crate::memory::unmap_user_pages(table, start, i, physical);
                        return Err(errno);
                    }
                };
                if !crate::memory::map_user_frame(table, start + i * PAGE_SIZE, frame, flags, physical) {
                    unsafe { crate::memory::GlobalFrameAllocator.deallocate_frame(frame) }; // the share
                    crate::memory::unmap_user_pages(table, start, i, physical);
                    return Err(ENOMEM);
                }
            }
            Ok(())
        }
    });
    if let Err(errno) = mapped {
        return -errno;
    }
    // Anonymous memory is mapped writable, a file as asked; PROT_NONE
    // (a thread stack's guard page, or space reserved for later) and
    // read-only anonymous memory are set now.
    let access = prot & (PROT_READ | PROT_WRITE | PROT_EXEC) != 0;
    let anonymous = matches!(&*source, file::MmapSource::Zero);
    if !access || (anonymous && prot & PROT_WRITE == 0) {
        let protection = crate::memory::Protection { access, write: false, execute: prot & PROT_EXEC != 0 };
        let protected =
            with_kernel_page_table(|| crate::memory::protect_user_pages(table, start, pages, protection, false, physical));
        if protected.is_err() {
            with_kernel_page_table(|| crate::memory::unmap_user_pages(table, start, pages, physical));
            return -ENOMEM;
        }
    }
    start as i64
}

/// Write back the files whose page-cache pages are mapped shared among the
/// `pages` pages from `start` (`msync`), or were, until `unmap` (`munmap`,
/// MAP_FIXED replacing a mapping) took them out. Only those files: not
/// every file some shared mapping wrote to. Under the kernel's page table.
fn sync_mapped_files(table: x86_64::structures::paging::PhysFrame, start: u64, pages: u64, unmap: bool) {
    let physical = crate::memory::physical_memory_offset();
    let frames = crate::memory::shared_frames(table, start, pages, physical);
    if unmap {
        crate::memory::unmap_user_pages(table, start, pages, physical);
    }
    crate::cache::sync_frames(&frames);
}

/// A value that lives on the kernel heap (or owns something there),
/// dropped under the kernel's page table whenever it goes, so a syscall
/// that holds one can return early under the program's page table, which
/// doesn't map the heap.
struct KernelOwned<T>(core::mem::ManuallyDrop<T>);

impl<T> KernelOwned<T> {
    fn new(value: T) -> Self {
        KernelOwned(core::mem::ManuallyDrop::new(value))
    }
}

impl<T> core::ops::Deref for KernelOwned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Drop for KernelOwned<T> {
    fn drop(&mut self) {
        // SAFETY: dropped once, here, and never used again.
        with_kernel_page_table(|| unsafe { core::mem::ManuallyDrop::drop(&mut self.0) });
    }
}

/// Holds the running thread's `scheduler::claim_mmap` claim until it's
/// dropped, whichever way `linux_mmap` returns.
struct MmapClaim;

impl Drop for MmapClaim {
    fn drop(&mut self) {
        scheduler::finish_mmap();
    }
}

/// mprotect(addr, length, prot): change whether pages can be written or
/// executed (`memory::protect_user_pages`, which says what can't change).
/// Any page the program has mapped counts: its code, data, heap, stack
/// and `mmap` memory alike, as on Linux. PROT_GROWSDOWN asks for the
/// change to reach down to the bottom of memory that grows down: only the
/// stack does (from the bottom of its reserved region, skipping what it
/// hasn't grown into yet); anywhere else it's EINVAL, as is PROT_GROWSUP,
/// which nothing on x86-64 has.
fn linux_mprotect(addr: u64, length: u64, prot: u64) -> i64 {
    const PROT_GROWSDOWN: u64 = 0x0100_0000;
    const PROT_GROWSUP: u64 = 0x0200_0000;
    let grows = prot & (PROT_GROWSDOWN | PROT_GROWSUP);
    let prot = prot & !grows;
    if addr % PAGE_SIZE != 0 || prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 || grows & PROT_GROWSUP != 0 {
        return -EINVAL;
    }
    if length == 0 {
        return 0;
    }
    let Some(length) = page_align_up(length) else { return -ENOMEM };
    let end = match addr.checked_add(length) {
        Some(end) if end <= crate::elf::USER_LIMIT => end,
        _ => return -ENOMEM,
    };
    let stack = crate::elf::STACK_END - crate::elf::STACK_LIMIT..crate::elf::STACK_END;
    let (addr, length, growing) = if grows == 0 {
        (addr, length, false)
    } else if stack.contains(&addr) && end <= stack.end {
        (stack.start, end - stack.start, true)
    } else {
        return -EINVAL;
    };
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    let result = with_kernel_page_table(|| {
        let protection = crate::memory::Protection {
            access: prot != 0,
            write: prot & PROT_WRITE != 0,
            execute: prot & PROT_EXEC != 0,
        };
        crate::memory::protect_user_pages(table, addr, length / PAGE_SIZE, protection, growing, offset)
    });
    match result {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// munmap(addr, length): unmap whatever the program has mapped in that
/// range of the user half, its code and stack included, as on Linux, and
/// free the page tables that leaves empty; a range with nothing mapped is
/// fine. The kernel's own pages there (a thread's kernel stack) stay
/// (`memory::unmap_user_pages`).
fn linux_munmap(addr: u64, length: u64) -> i64 {
    if addr % PAGE_SIZE != 0 || length == 0 {
        return -EINVAL;
    }
    let Some(length) = page_align_up(length) else { return -EINVAL };
    match addr.checked_add(length) {
        Some(end) if end <= crate::elf::USER_LIMIT => {}
        _ => return -EINVAL,
    }
    let table = scheduler::current_page_table();
    with_kernel_page_table(|| sync_mapped_files(table, addr, length / PAGE_SIZE, true));
    0
}

/// mremap(old, old_length, new_length, flags, new): make a mapping longer or
/// shorter, where it is if there's room, and otherwise, with MREMAP_MAYMOVE,
/// elsewhere; with MREMAP_FIXED, at `new`. Its pages move, nothing is copied:
/// how `realloc` grows something large.
///
/// Only private memory that began as zeros can grow: the pages of a file
/// don't say which file it was, so that's ENOMEM, and programs map the file
/// again. MREMAP_DONTUNMAP is EINVAL, as on a Linux before 5.7.
fn linux_mremap(old: u64, old_length: u64, new_length: u64, flags: u64, new: u64) -> i64 {
    const MAYMOVE: u64 = 1;
    const FIXED: u64 = 2;
    let fixed = flags & FIXED != 0;
    if flags & !(MAYMOVE | FIXED) != 0 || (fixed && flags & MAYMOVE == 0) || old % PAGE_SIZE != 0 {
        return -EINVAL;
    }
    let (Some(old_length), Some(new_length)) = (page_align_up(old_length), page_align_up(new_length)) else { return -EINVAL };
    let inside = |start: u64, length: u64| start.checked_add(length).is_some_and(|end| end <= crate::elf::USER_LIMIT);
    if new_length == 0 || old_length == 0 {
        return -EINVAL; // (from 0: a second mapping of shared memory)
    }
    if fixed && (new % PAGE_SIZE != 0 || !inside(new, new_length) || (new < old.saturating_add(old_length) && old < new + new_length)) {
        return -EINVAL;
    }
    if !inside(old, old_length) {
        return -EFAULT;
    }
    let table = scheduler::current_page_table();
    let physical = crate::memory::physical_memory_offset();
    let (old_pages, new_pages) = (old_length / PAGE_SIZE, new_length / PAGE_SIZE);
    if !with_kernel_page_table(|| crate::memory::all_programs_pages(table, old, old_pages, physical)) {
        return -EFAULT;
    }
    // New pages are like the last one.
    let last = old + old_length - PAGE_SIZE;
    let grows = new_length > old_length;
    let protection = with_kernel_page_table(|| crate::memory::protection_at(table, last, physical));
    if grows {
        let may = with_kernel_page_table(|| {
            crate::memory::grows_with_zeros(table, last, physical) && new_length <= crate::memory::memory_stats().0
        });
        if !may || protection.is_none() {
            return -ENOMEM;
        }
    }
    // The pages from `start` on that are more than there were.
    let add = |start: u64| -> bool {
        let Some(protection) = protection else { return false };
        with_kernel_page_table(|| {
            for i in old_pages..new_pages {
                if !crate::memory::map_zero_fill(table, start + i * PAGE_SIZE, physical, protection.write, protection.execute) {
                    crate::memory::unmap_user_pages(table, start + old_length, i - old_pages, physical);
                    return false;
                }
            }
            protection.access || crate::memory::protect_user_pages(table, start + old_length, new_pages - old_pages, protection, false, physical).is_ok()
        })
    };
    if !grows {
        // What's too much goes first, wherever the rest will be.
        with_kernel_page_table(|| sync_mapped_files(table, old + new_length, old_pages - new_pages, true));
        if !fixed {
            return old as i64;
        }
    } else if !fixed {
        // Where it is, if the addresses after it are free.
        let (start, more) = (old + old_length, new_length - old_length);
        let room = inside(start, more)
            && scheduler::claim_mmap(more, |busy| {
                crate::memory::find_free_range(table, start, start + more, more, physical, busy).filter(|&found| found == start)
            })
            .is_some();
        if room {
            let _claim = MmapClaim;
            return if add(old) { old as i64 } else { -ENOMEM };
        }
        if flags & MAYMOVE == 0 {
            return -ENOMEM;
        }
    }
    let claimed = scheduler::claim_mmap(new_length, |busy| {
        if fixed { Some(new) } else { crate::memory::find_free_range(table, MMAP_BASE, MMAP_LIMIT, new_length, physical, busy) }
    });
    let Some(start) = claimed else { return -ENOMEM };
    let _claim = MmapClaim;
    if fixed {
        let replaced = with_kernel_page_table(|| {
            let may = crate::memory::user_pages_replaceable(table, start, new_pages, false, physical);
            if may {
                sync_mapped_files(table, start, new_pages, true);
            }
            may
        });
        if !replaced {
            return -ENOMEM;
        }
    }
    if grows && !add(start) {
        return -ENOMEM;
    }
    if !with_kernel_page_table(|| crate::memory::move_user_pages(table, old, start, old_pages.min(new_pages), physical)) {
        with_kernel_page_table(|| crate::memory::unmap_user_pages(table, start, new_pages, physical));
        return -ENOMEM;
    }
    start as i64
}

/// madvise(addr, length, advice). Most advice is only that, and nothing
/// needs doing. MADV_DONTNEED is a promise: private anonymous memory reads
/// as zeros afterwards (`memory::discard_user_pages`). MADV_FREE lets the
/// kernel take the pages whenever it likes, so it takes them at once.
/// Advice that promises something Velora doesn't do (MADV_WIPEONFORK,
/// MADV_DONTFORK, MADV_REMOVE, guard pages) is EINVAL, as on a Linux that
/// doesn't have it, so programs do without.
fn linux_madvise(addr: u64, length: u64, advice: u64) -> i64 {
    const MADV_DONTNEED: u32 = 4;
    const MADV_FREE: u32 = 8;
    const MADV_DONTNEED_LOCKED: u32 = 24;
    let discard = match advice as u32 {
        MADV_DONTNEED | MADV_FREE | MADV_DONTNEED_LOCKED => true,
        // NORMAL, RANDOM, SEQUENTIAL, WILLNEED; HUGEPAGE, NOHUGEPAGE,
        // DONTDUMP, DODUMP; COLD, PAGEOUT, POPULATE_READ, POPULATE_WRITE
        0..=3 | 14..=17 | 20..=23 => false,
        _ => return -EINVAL,
    };
    if addr % PAGE_SIZE != 0 {
        return -EINVAL;
    }
    let Some(length) = page_align_up(length) else { return -EINVAL };
    let Some(end) = addr.checked_add(length) else { return -EINVAL };
    if length == 0 || !discard {
        return 0;
    }
    if end > crate::elf::USER_LIMIT {
        return -ENOMEM;
    }
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    let all = with_kernel_page_table(|| crate::memory::discard_user_pages(table, addr, length / PAGE_SIZE, offset));
    if all { 0 } else { -ENOMEM }
}

/// msync(addr, length, flags): write back the files shared mappings in
/// that range map (`sync_mapped_files`). Writes are always finished when
/// it returns, so MS_ASYNC is as good as MS_SYNC; MS_INVALIDATE has
/// nothing to do, since a shared mapping is the page cache itself. A range
/// with a page the program hasn't mapped is ENOMEM, as on Linux, after
/// the rest is written back.
fn linux_msync(addr: u64, length: u64, flags: u64) -> i64 {
    const MS_ASYNC: u64 = 1;
    const MS_INVALIDATE: u64 = 2;
    const MS_SYNC: u64 = 4;
    if addr % PAGE_SIZE != 0 || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0 || flags & (MS_ASYNC | MS_SYNC) == (MS_ASYNC | MS_SYNC) {
        return -EINVAL;
    }
    let Some(length) = page_align_up(length) else { return -ENOMEM };
    if addr.checked_add(length).is_none_or(|end| end > crate::elf::USER_LIMIT) {
        return -ENOMEM;
    }
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    let mapped = with_kernel_page_table(|| {
        let mapped = crate::memory::all_programs_pages(table, addr, length / PAGE_SIZE, offset);
        sync_mapped_files(table, addr, length / PAGE_SIZE, false);
        mapped
    });
    if mapped { 0 } else { -ENOMEM }
}
