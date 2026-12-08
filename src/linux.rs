// ============================================================
// linux.rs
// The Linux x86-64 system-call interface: the `syscall` instruction, Linux's
// syscall numbers, and Linux's register convention (RAX = number, then
// RDI, RSI, RDX, R10, R8, R9; result in RAX, negative errno on failure;
// every register except RAX, RCX and R11 preserved). That's what a
// statically linked Linux program, and the C library inside it, uses, so
// this is what lets such programs run here unmodified.
//
// It sits alongside Velora's own interface (`int 0x80`, src/syscall.rs)
// rather than replacing it: the two are told apart by the instruction a
// program uses, so the shell and the other disk/*.s programs keep working
// exactly as before.
//
// Only what C library startup and simple programs need so far. Anything
// else returns -ENOSYS and is logged to serial, which is how to find out
// what the next program needs.
//
// Interface only: nothing here is taken from Linux's source. The numbers
// and behaviors follow the documented ABI (syscall(2), the x86-64 psABI,
// and the individual man pages).
// ============================================================

use crate::file::{self, EBADF, EINVAL, ENOENT};
use crate::scheduler::{self, with_kernel_page_table};
use crate::syscall::{copy_from_user, copy_to_user, user_range_ok};
use core::arch::naked_asm;
use x86_64::VirtAddr;
use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

// Syscall numbers (arch/x86/entry/syscalls/syscall_64.tbl).
const SYS_READ: u64 = 0;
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
const SYS_BRK: u64 = 12;
const SYS_RT_SIGACTION: u64 = 13;
const SYS_RT_SIGPROCMASK: u64 = 14;
const SYS_IOCTL: u64 = 16;
const SYS_WRITEV: u64 = 20;
const SYS_ACCESS: u64 = 21;
const SYS_NANOSLEEP: u64 = 35;
const SYS_GETPID: u64 = 39;
const SYS_SENDFILE: u64 = 40;
const SYS_EXIT: u64 = 60;
const SYS_UNAME: u64 = 63;
const SYS_FCNTL: u64 = 72;
const SYS_FSYNC: u64 = 74;
const SYS_FDATASYNC: u64 = 75;
const SYS_GETCWD: u64 = 79;
const SYS_CHDIR: u64 = 80;
const SYS_RENAME: u64 = 82;
const SYS_MKDIR: u64 = 83;
const SYS_RMDIR: u64 = 84;
const SYS_UNLINK: u64 = 87;
const SYS_READLINK: u64 = 89;
const SYS_UMASK: u64 = 95;
const SYS_GETTIMEOFDAY: u64 = 96;
const SYS_SYSINFO: u64 = 99;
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

// errno values, returned negated. (File-related ones come from src/file.rs.)
const EFAULT: i64 = 14;
const ENOTTY: i64 = 25;
const ENAMETOOLONG: i64 = 36;
const ENOSYS: i64 = 38;
const ENOMEM: i64 = 12;
const ENODEV: i64 = 19;

const ARCH_SET_FS: u64 = 0x1002;
const ARCH_GET_FS: u64 = 0x1003;
const TIOCGWINSZ: u64 = 0x5413;
const AT_FDCWD: i64 = -100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;
const F_GETFD: u64 = 1;
const F_GETFL: u64 = 3;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;

const PAGE_SIZE: u64 = 4096;
/// Where each process's anonymous `mmap` memory starts: well above any
/// program and its heap, well below its stack (see src/elf.rs's layout).
pub const MMAP_BASE: u64 = 0x0000_6000_0000_0000;
const MMAP_LIMIT: u64 = 0x0000_7000_0000_0000;
/// How far the heap may grow past the program: plenty, and it keeps the
/// heap well clear of the `mmap` region.
const BRK_MAX: u64 = 1 << 30;

/// Turn on the `syscall` instruction and point it at `syscall_entry`.
/// Called once from `crate::init`, after the GDT is loaded.
pub fn init() {
    let (user_code, user_data, kernel_code, kernel_data) = crate::gdt::syscall_selectors();
    Star::write(user_code, user_data, kernel_code, kernel_data)
        .expect("GDT layout doesn't satisfy syscall/sysret's ordering (see gdt.rs)");
    LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
    // Flags cleared on entry. Interrupts above all: the entry stub runs on
    // the user's stack for its first instructions (see below), and an
    // interrupt there would be handled on it.
    SFMask::write(
        RFlags::INTERRUPT_FLAG
            | RFlags::TRAP_FLAG
            | RFlags::DIRECTION_FLAG
            | RFlags::ALIGNMENT_CHECK
            | RFlags::NESTED_TASK,
    );
    unsafe { Efer::update(|flags| flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
}

/// The user's RSP, parked for the two instructions between `syscall` (which
/// leaves RSP pointing at the user's stack) and the stub pushing it onto
/// the kernel stack. One slot is enough: single CPU, interrupts off.
static mut USER_RSP_SCRATCH: u64 = 0;

/// Every register the entry stub saves, in memory order (the stub pushes
/// them in reverse). `linux_dispatch` gets a pointer to this.
#[repr(C)]
struct SyscallFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbx: u64,
    rbp: u64,
    r9: u64,
    r8: u64,
    r10: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rax: u64,
    r11: u64, // user RFLAGS, saved there by `syscall`
    rcx: u64, // user RIP to return to, saved there by `syscall`
    user_rsp: u64,
}

/// Where `syscall` lands (LSTAR). `syscall` switches CS/SS and puts the
/// return address in RCX and RFLAGS in R11, but doesn't touch RSP, so the
/// first job is getting onto this thread's kernel stack (the same RSP0 the
/// CPU itself uses for interrupts from ring 3; see `gdt::set_rsp0`). Then
/// it saves every register (Linux preserves all but RAX/RCX/R11, so a C
/// library keeps values in RDI etc. across a syscall), calls
/// `linux_dispatch` with a pointer to them, restores them, and returns to
/// ring 3 with `sysretq`.
#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    naked_asm!(
        "mov qword ptr [rip + {scratch}], rsp",
        "mov rsp, qword ptr [rip + {kernel_rsp}]",
        "push qword ptr [rip + {scratch}]",
        "push rcx",
        "push r11",
        "push rax",
        "push rdi",
        "push rsi",
        "push rdx",
        "push r10",
        "push r8",
        "push r9",
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // 16 pushes onto a 16-aligned stack top: still 16-aligned here, as
        // the call below requires.
        "mov rdi, rsp",
        "call {dispatch}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "pop r9",
        "pop r8",
        "pop r10",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "add rsp, 8", // the saved RAX: the result in RAX replaces it
        "pop r11",
        "pop rcx",
        "pop rsp", // back on the user's stack, interrupts still off...
        "sysretq", // ...until here, which restores RFLAGS from R11
        scratch = sym USER_RSP_SCRATCH,
        kernel_rsp = sym crate::gdt::SYSCALL_KERNEL_RSP,
        dispatch = sym linux_dispatch,
    );
}

extern "C" fn linux_dispatch(frame: &mut SyscallFrame) -> u64 {
    let (a1, a2, a3, a4) = (frame.rdi, frame.rsi, frame.rdx, frame.r10);
    let result: i64 = match frame.rax {
        // Files and directories.
        SYS_READ => linux_read(a1, a2, a3),
        SYS_WRITE => linux_write(a1, a2, a3),
        SYS_WRITEV => linux_writev(a1, a2, a3),
        SYS_SENDFILE => linux_sendfile(a1, a2, a3, a4),
        SYS_OPEN => with_path(a1, |path| open(path, a2)),
        SYS_OPENAT => with_at_path(a1, a2, |path| open(path, a3)),
        SYS_CLOSE => linux_close(a1),
        SYS_LSEEK => kernel(|| file::lseek(a1, a2 as i64, a3).map(|p| p as i64)),
        SYS_FSYNC | SYS_FDATASYNC => kernel(|| file::sync(a1).map(|_| 0)),
        SYS_GETDENTS64 => linux_getdents64(a1, a2, a3),
        SYS_STAT | SYS_LSTAT => with_path(a1, |path| stat_path(path, a2)),
        SYS_FSTAT => linux_fstat(a1, a2),
        SYS_NEWFSTATAT => {
            if a4 & AT_EMPTY_PATH != 0 && c_string_is_empty(a2) {
                linux_fstat(a1, a3)
            } else {
                with_at_path(a1, a2, |path| stat_path(path, a3))
            }
        }
        SYS_ACCESS => with_path(a1, |path| kernel(|| file::stat(path).map(|_| 0))),
        SYS_FACCESSAT => with_at_path(a1, a2, |path| kernel(|| file::stat(path).map(|_| 0))),
        SYS_MKDIR => with_path(a1, |path| kernel(|| file::mkdir(path).map(|_| 0))),
        SYS_MKDIRAT => with_at_path(a1, a2, |path| kernel(|| file::mkdir(path).map(|_| 0))),
        SYS_RMDIR => with_path(a1, |path| kernel(|| file::remove(path, true).map(|_| 0))),
        SYS_UNLINK => with_path(a1, |path| kernel(|| file::remove(path, false).map(|_| 0))),
        SYS_UNLINKAT => {
            with_at_path(a1, a2, |path| kernel(|| file::remove(path, a3 & AT_REMOVEDIR != 0).map(|_| 0)))
        }
        SYS_RENAME => linux_rename(AT_FDCWD as u64, a1, AT_FDCWD as u64, a2),
        SYS_RENAMEAT | SYS_RENAMEAT2 => linux_rename(a1, a2, a3, a4),
        SYS_CHDIR => with_path(a1, |path| kernel(|| file::chdir(path).map(|_| 0))),
        SYS_GETCWD => linux_getcwd(a1, a2),
        SYS_READLINK => -EINVAL, // no symbolic links on FAT
        SYS_FCNTL => linux_fcntl(a1, a2),
        SYS_IOCTL => linux_ioctl(a1, a2, a3),

        // Memory.
        SYS_BRK => linux_brk(a1),
        SYS_MMAP => linux_mmap(a1, a2, a3, frame.r10, frame.r8, frame.r9),
        SYS_MUNMAP => linux_munmap(a1, a2),
        // No NX yet, and nothing maps pages read-only that a program later
        // asks to make writable, so there's nothing to change: succeed.
        SYS_MPROTECT => 0,

        // Processes and identity. Everything runs as root (uid/gid 0);
        // there's no parent process to report, so getppid gives 1, as for
        // a process whose parent has gone.
        SYS_GETPID | SYS_GETTID | SYS_SET_TID_ADDRESS => scheduler::current_pid() as i64,
        SYS_GETPPID => 1,
        SYS_GETUID | SYS_GETGID | SYS_GETEUID | SYS_GETEGID => 0,
        SYS_UMASK => 0o022,
        SYS_ARCH_PRCTL => linux_arch_prctl(a1, a2),
        SYS_UNAME => linux_uname(a1),
        SYS_EXIT | SYS_EXIT_GROUP => {
            kernel(|| {
                file::close_all();
                Ok(0)
            });
            scheduler::exit_current_thread()
        }
        // No signals yet, so there's nothing to install or mask. Saying
        // yes keeps programs that set handlers up at startup going.
        SYS_RT_SIGACTION | SYS_RT_SIGPROCMASK => 0,

        // Time.
        SYS_CLOCK_GETTIME => linux_clock_gettime(a1, a2),
        SYS_GETTIMEOFDAY => linux_gettimeofday(a1),
        SYS_NANOSLEEP => linux_nanosleep(0, 0, a1),
        SYS_CLOCK_NANOSLEEP => linux_nanosleep(a1, a2, a3),
        SYS_SYSINFO => linux_sysinfo(a1),
        // File times aren't kept (FAT's are coarse, and nothing reads them
        // back yet), so setting them only has to check the file exists.
        // `touch` creates a missing file itself, with open(O_CREAT).
        SYS_UTIMES => with_path(a1, exists),
        SYS_FUTIMESAT => with_at_path(a1, a2, exists),
        SYS_UTIMENSAT => {
            if a2 == 0 {
                kernel(|| file::fstat(a1).map(|_| 0)) // futimens(fd)
            } else {
                with_at_path(a1, a2, exists)
            }
        }

        number => {
            crate::serial_println!(
                "[linux] unimplemented syscall {} (args {:#x}, {:#x}, {:#x})",
                number, a1, a2, a3
            );
            -ENOSYS
        }
    };

    // `sysret` to a non-canonical RIP faults in ring 0 on Intel CPUs, with
    // the user's RSP already loaded. RCX holds the address after the
    // `syscall` instruction, so this only happens if that instruction was
    // the very last one before the canonical hole; refuse rather than risk
    // it.
    if VirtAddr::try_new(frame.rcx).is_err() {
        scheduler::kill_current_thread("syscall returning to a non-canonical address");
    }
    // Interrupts must come back on in ring 3, whatever was in R11.
    frame.r11 |= RFlags::INTERRUPT_FLAG.bits();

    result as u64
}

/// Run a file operation under the kernel's page table and turn its result
/// into a syscall return value (the value, or a negated errno).
fn kernel(f: impl FnOnce() -> Result<i64, i64>) -> i64 {
    match with_kernel_page_table(f) {
        Ok(value) => value,
        Err(errno) => -errno,
    }
}

/// Copy the NUL-terminated path at `ptr` in from the program, then call `f`
/// with it.
fn with_path(ptr: u64, f: impl FnOnce(&str) -> i64) -> i64 {
    let mut buf = [0u8; 256];
    let len = match copy_c_string(ptr, &mut buf) {
        Ok(len) => len,
        Err(errno) => return errno,
    };
    match core::str::from_utf8(&buf[..len]) {
        Ok(path) => f(path),
        Err(_) => -ENOENT,
    }
}

/// `with_path` for the `*at` syscalls. Only AT_FDCWD (or an absolute path,
/// which ignores `dirfd`) is supported: there are no directory-relative
/// lookups yet.
fn with_at_path(dirfd: u64, ptr: u64, f: impl FnOnce(&str) -> i64) -> i64 {
    with_path(ptr, |path| {
        if dirfd as i64 == AT_FDCWD || path.starts_with('/') {
            f(path)
        } else {
            -ENOSYS
        }
    })
}

/// read(fd, buf, count). Stdin blocks until at least one byte is
/// available, as on Linux: programs reading input expect to wait for it.
/// It returns whatever's there once anything is (no line buffering yet, so
/// keys arrive as typed, and Backspace as a 0x08 byte).
fn linux_read(fd: u64, buf: u64, count: u64) -> i64 {
    if count == 0 {
        return 0;
    }
    if fd == 0 {
        let count = count.min(256) as usize;
        loop {
            let read = crate::syscall::sys_read_stdin(buf, count);
            if read > 0 {
                return read as i64;
            }
            scheduler::yield_now();
        }
    }
    if fd < scheduler::FIRST_FILE_FD {
        return -EBADF;
    }
    // Read into a kernel buffer under the kernel's page table, then copy
    // out under the program's. At most a page per call: a short read is
    // allowed, and C libraries loop.
    let mut staged = [0u8; 4096];
    let count = (count as usize).min(staged.len());
    match with_kernel_page_table(|| file::read(fd, &mut staged[..count])) {
        Ok(read) => {
            copy_to_user(buf, &staged[..read]);
            read as i64
        }
        Err(errno) => -errno,
    }
}

/// write(fd, buf, count): stdout and stderr go to the screen; anything
/// else is an open file.
fn linux_write(fd: u64, buf: u64, count: u64) -> i64 {
    let mut written = 0u64;
    let mut staged = [0u8; 4096];
    while written < count {
        let chunk = (count - written).min(staged.len() as u64) as usize;
        copy_from_user(buf + written, &mut staged[..chunk]);
        if let Err(errno) = write_bytes(fd, &staged[..chunk]) {
            return if written > 0 { written as i64 } else { -errno };
        }
        written += chunk as u64;
    }
    written as i64
}

/// Write bytes already in kernel memory to `fd`: the screen for stdout and
/// stderr, otherwise an open file.
fn write_bytes(fd: u64, bytes: &[u8]) -> Result<(), i64> {
    match fd {
        1 | 2 => {
            print_bytes(bytes);
            Ok(())
        }
        0 => Err(EBADF),
        _ => with_kernel_page_table(|| file::write(fd, bytes)).map(|_| ()),
    }
}

/// sendfile(out_fd, in_fd, offset, count): copy from an open file to
/// another descriptor without passing through the program (`cat` and `cp`
/// use it). With a non-NULL `offset`, reads start there and the file's own
/// position is left alone, as on Linux.
fn linux_sendfile(out_fd: u64, in_fd: u64, offset_ptr: u64, count: u64) -> i64 {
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
        if let Err(errno) = write_bytes(out_fd, &staged[..read]) {
            result = -errno;
            break;
        }
        total += read as u64;
    }

    if let Some(saved) = saved_position {
        let end = kernel(|| file::lseek(in_fd, 0, 1).map(|p| p as i64));
        copy_to_user(offset_ptr, &end.to_le_bytes());
        kernel(|| file::lseek(in_fd, saved, 0).map(|_| 0));
    }
    if total > 0 { total as i64 } else { result }
}

/// Print raw bytes. Linux writes bytes, not text, so invalid UTF-8 can't
/// be refused the way Velora's own `write` does; it's shown as U+FFFD
/// (which the VGA writer draws as its placeholder block).
fn print_bytes(bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        crate::print!("{}", chunk.valid());
        if !chunk.invalid().is_empty() {
            crate::print!("\u{FFFD}");
        }
    }
}

/// writev(fd, iov, iovcnt): `write` for each `struct iovec { void *base;
/// size_t len; }` in turn. musl's printf goes through this.
fn linux_writev(fd: u64, iov: u64, iovcnt: u64) -> i64 {
    if iovcnt > 1024 {
        return -EINVAL;
    }
    let mut total = 0i64;
    for i in 0..iovcnt {
        let mut entry = [0u8; 16];
        copy_from_user(iov + i * 16, &mut entry);
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if len == 0 {
            continue;
        }
        let result = linux_write(fd, base, len);
        if result < 0 {
            return result;
        }
        total += result;
    }
    total
}

/// Copy a NUL-terminated string in from user memory, a page at a time so a
/// short string near the end of a mapped page doesn't trip over the
/// (unmapped) page after it. At most 255 bytes, plus the NUL.
fn copy_c_string(ptr: u64, out: &mut [u8; 256]) -> Result<usize, i64> {
    let mut len = 0usize;
    while len < out.len() {
        let addr = ptr.checked_add(len as u64).ok_or(-EFAULT)?;
        let to_page_end = (4096 - addr % 4096) as usize;
        let chunk = to_page_end.min(out.len() - len);
        if !user_range_ok(addr, chunk, false) {
            return Err(-EFAULT);
        }
        copy_from_user(addr, &mut out[len..len + chunk]);
        if let Some(nul) = out[len..len + chunk].iter().position(|&b| b == 0) {
            return Ok(len + nul);
        }
        len += chunk;
    }
    Err(-ENAMETOOLONG)
}

fn c_string_is_empty(ptr: u64) -> bool {
    let mut first = [0u8; 1];
    user_range_ok(ptr, 1, false) && {
        copy_from_user(ptr, &mut first);
        first[0] == 0
    }
}

fn open(path: &str, flags: u64) -> i64 {
    kernel(|| file::open(path, flags).map(|fd| fd as i64))
}

fn linux_close(fd: u64) -> i64 {
    match fd {
        0..=2 => 0, // the console stays usable; closing it is a no-op
        _ => kernel(|| file::close(fd).map(|_| 0)),
    }
}

/// struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen; u8 d_type;
/// char d_name[]; }, each record padded to a multiple of 8 bytes.
///
/// The records are built entirely under the kernel's page table: the
/// entries' names are heap strings, which the program's own page table
/// doesn't map. Only the finished buffer is copied out under the program's.
fn linux_getdents64(fd: u64, buf: u64, count: u64) -> i64 {
    const DT_DIR: u8 = 4;
    const DT_REG: u8 = 8;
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
        for entry in &entries {
            let len = record_len(&entry.name);
            let record = &mut out[offset..offset + len];
            record[0..8].copy_from_slice(&entry.inode.to_le_bytes());
            record[8..16].copy_from_slice(&((offset + len) as i64).to_le_bytes());
            record[16..18].copy_from_slice(&(len as u16).to_le_bytes());
            record[18] = if entry.is_dir { DT_DIR } else { DT_REG };
            record[19..19 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            offset += len;
        }
        Ok::<usize, i64>(offset)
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

/// Fill in a `struct stat` (x86-64 layout, 144 bytes) at `buf`. Every file
/// is reported as owned by root and readable by everyone; programs (see
/// `file::looks_executable`) and directories are executable too. Times are
/// all zero (FAT timestamps aren't kept yet).
fn write_stat(buf: u64, stat: &file::Stat, console: bool) -> i64 {
    let mode: u32 = if console {
        0o020620 // character device
    } else if stat.is_dir {
        0o040755
    } else if stat.executable {
        0o100755
    } else {
        0o100644
    };
    let mut out = [0u8; 144];
    out[0..8].copy_from_slice(&(if console { 5u64 } else { 1 }).to_le_bytes()); // st_dev
    out[8..16].copy_from_slice(&stat.inode.to_le_bytes()); // st_ino
    out[16..24].copy_from_slice(&(if stat.is_dir { 2u64 } else { 1 }).to_le_bytes()); // st_nlink
    out[24..28].copy_from_slice(&mode.to_le_bytes()); // st_mode
    // st_uid, st_gid, padding and st_rdev stay 0.
    out[48..56].copy_from_slice(&stat.size.to_le_bytes()); // st_size
    out[56..64].copy_from_slice(&512u64.to_le_bytes()); // st_blksize
    out[64..72].copy_from_slice(&stat.size.div_ceil(512).to_le_bytes()); // st_blocks
    copy_to_user(buf, &out);
    0
}

fn stat_path(path: &str, buf: u64) -> i64 {
    match with_kernel_page_table(|| file::stat(path)) {
        Ok(stat) => write_stat(buf, &stat, false),
        Err(errno) => -errno,
    }
}

fn linux_fstat(fd: u64, buf: u64) -> i64 {
    if fd <= 2 {
        return write_stat(buf, &file::Stat { is_dir: false, size: 0, inode: fd + 1, executable: false }, true);
    }
    match with_kernel_page_table(|| file::fstat(fd)) {
        Ok(stat) => write_stat(buf, &stat, false),
        Err(errno) => -errno,
    }
}

fn linux_rename(old_dirfd: u64, old_ptr: u64, new_dirfd: u64, new_ptr: u64) -> i64 {
    with_at_path(old_dirfd, old_ptr, |from| {
        let from = stack_copy(from);
        with_at_path(new_dirfd, new_ptr, |to| {
            let from = core::str::from_utf8(&from.0[..from.1]).unwrap_or("");
            kernel(|| file::rename(from, to).map(|_| 0))
        })
    })
}

/// A copy of a short string on the stack, for holding one path while
/// another is read in.
fn stack_copy(s: &str) -> ([u8; 256], usize) {
    let mut buf = [0u8; 256];
    buf[..s.len()].copy_from_slice(s.as_bytes());
    (buf, s.len())
}

/// getcwd(buf, size): returns the length including the NUL, as the raw
/// syscall does.
fn linux_getcwd(buf: u64, size: u64) -> i64 {
    let mut out = [0u8; 256];
    let len = with_kernel_page_table(|| {
        let cwd = scheduler::current_cwd();
        let len = cwd.len().min(255);
        out[..len].copy_from_slice(&cwd.as_bytes()[..len]);
        len
    });
    if size < len as u64 + 1 {
        return -34; // ERANGE
    }
    copy_to_user(buf, &out[..len + 1]);
    len as i64 + 1
}

/// fcntl(fd, cmd): enough for C library startup and `fopen`. F_GETFD says
/// no close-on-exec (there's no exec yet to close anything on); F_GETFL
/// can't recover the open flags yet and says read/write; setting anything
/// is accepted and ignored.
fn linux_fcntl(fd: u64, cmd: u64) -> i64 {
    if fd > 2 && with_kernel_page_table(|| file::fstat(fd)).is_err() {
        return -EBADF;
    }
    match cmd {
        F_GETFD => 0,
        F_GETFL => 2, // O_RDWR
        _ => 0,
    }
}

/// ioctl(fd, request, arg). Only TIOCGWINSZ on the console, which is how a
/// C library's `isatty` decides stdout is a terminal (and so should be
/// line-buffered rather than flushed only at exit).
fn linux_ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    if fd > 2 {
        return if fd >= scheduler::FIRST_FILE_FD { -ENOTTY } else { -EBADF };
    }
    match request {
        TIOCGWINSZ => {
            // struct winsize { rows, cols, xpixel, ypixel }, all u16.
            let mut winsize = [0u8; 8];
            winsize[0..2].copy_from_slice(&25u16.to_le_bytes());
            winsize[2..4].copy_from_slice(&80u16.to_le_bytes());
            copy_to_user(arg, &winsize);
            0
        }
        _ => -ENOTTY,
    }
}

/// arch_prctl(code, addr): get or set the FS base, which C libraries point
/// at their thread-local storage.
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

/// clock_gettime(clock, ts): CLOCK_REALTIME (0) is the wall clock; every
/// other clock (MONOTONIC, BOOTTIME, ...) is time since boot.
fn linux_clock_gettime(clock: u64, ts: u64) -> i64 {
    let (seconds, nanos) = if clock == 0 {
        crate::time::now()
    } else {
        let uptime = crate::time::uptime_nanos();
        (uptime / 1_000_000_000, uptime % 1_000_000_000)
    };
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&seconds.to_le_bytes());
    out[8..16].copy_from_slice(&nanos.to_le_bytes());
    copy_to_user(ts, &out);
    0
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

/// 0 if `path` exists, -ENOENT if not.
fn exists(path: &str) -> i64 {
    kernel(|| file::stat(path).map(|_| 0))
}

/// nanosleep(req, rem) and clock_nanosleep(clock, flags, req, rem): wait
/// until the requested time has passed, letting other threads run
/// meanwhile. With TIMER_ABSTIME in `flags`, `req` is a time on `clock` to
/// wait until rather than a duration. Never interrupted (there are no
/// signals yet), so `rem` is never written.
fn linux_nanosleep(clock: u64, flags: u64, req: u64) -> i64 {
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
        crate::time::uptime_nanos() + requested.saturating_sub(now_on_clock)
    } else {
        crate::time::uptime_nanos().saturating_add(requested)
    };
    while crate::time::uptime_nanos() < deadline {
        scheduler::yield_now();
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
/// libraries call brk(0) first to learn where the heap is. Shrinking keeps
/// the pages mapped; they're freed with the rest of the process.
fn linux_brk(addr: u64) -> i64 {
    let mut memory = scheduler::current_user_memory();
    if memory.brk_start == 0 || addr < memory.brk_start || addr > memory.brk_start + BRK_MAX {
        return memory.brk as i64;
    }
    let (Some(mapped_end), Some(wanted_end)) = (page_align_up(memory.brk), page_align_up(addr)) else {
        return memory.brk as i64;
    };
    if wanted_end > mapped_end {
        let table = scheduler::current_page_table();
        let offset = crate::memory::physical_memory_offset();
        let count = (wanted_end - mapped_end) / PAGE_SIZE;
        if !with_kernel_page_table(|| crate::memory::map_user_pages(table, mapped_end, count, offset)) {
            return memory.brk as i64;
        }
    }
    memory.brk = addr;
    scheduler::set_current_user_memory(memory);
    addr as i64
}

/// mmap(addr, length, prot, flags, fd, offset): private anonymous memory
/// only, which is what C library allocators ask for. Zeroed pages are
/// handed out upward from `MMAP_BASE`; the address hint is ignored, as
/// Linux is allowed to. File mappings and MAP_FIXED aren't supported yet.
fn linux_mmap(_addr: u64, length: u64, _prot: u64, flags: u64, _fd: u64, _offset: u64) -> i64 {
    if flags & MAP_ANONYMOUS == 0 {
        return -ENODEV;
    }
    if flags & MAP_FIXED != 0 || flags & MAP_PRIVATE == 0 || length == 0 {
        return -EINVAL;
    }
    let Some(length) = page_align_up(length) else { return -ENOMEM };
    let mut memory = scheduler::current_user_memory();
    if memory.mmap_next == 0 {
        return -ENOMEM; // not a process with a user heap layout
    }
    let start = memory.mmap_next;
    match start.checked_add(length) {
        Some(end) if end <= MMAP_LIMIT => {}
        _ => return -ENOMEM,
    }
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    if !with_kernel_page_table(|| crate::memory::map_user_pages(table, start, length / PAGE_SIZE, offset)) {
        return -ENOMEM;
    }
    memory.mmap_next = start + length;
    scheduler::set_current_user_memory(memory);
    start as i64
}

/// munmap(addr, length): free pages `mmap` handed out. Anything outside the
/// `mmap` region is refused, so a program can't unmap its own code or
/// stack (or the kernel-stack pages every process has mapped).
fn linux_munmap(addr: u64, length: u64) -> i64 {
    if addr % PAGE_SIZE != 0 || length == 0 {
        return -EINVAL;
    }
    let Some(length) = page_align_up(length) else { return -EINVAL };
    let memory = scheduler::current_user_memory();
    match addr.checked_add(length) {
        Some(end) if addr >= MMAP_BASE && end <= memory.mmap_next => {}
        _ => return -EINVAL,
    }
    let table = scheduler::current_page_table();
    let offset = crate::memory::physical_memory_offset();
    with_kernel_page_table(|| crate::memory::unmap_user_pages(table, addr, length / PAGE_SIZE, offset));
    0
}
