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

use crate::fs;
use crate::scheduler;
use crate::syscall::{copy_from_user, copy_to_user, user_range_ok};
use core::arch::naked_asm;
use x86_64::VirtAddr;
use x86_64::registers::control::Cr3;
use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

// Syscall numbers (arch/x86/entry/syscalls/syscall_64.tbl).
const SYS_READ: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_OPEN: u64 = 2;
const SYS_CLOSE: u64 = 3;
const SYS_MMAP: u64 = 9;
const SYS_MPROTECT: u64 = 10;
const SYS_MUNMAP: u64 = 11;
const SYS_BRK: u64 = 12;
const SYS_IOCTL: u64 = 16;
const SYS_WRITEV: u64 = 20;
const SYS_GETPID: u64 = 39;
const SYS_EXIT: u64 = 60;
const SYS_ARCH_PRCTL: u64 = 158;
const SYS_GETTID: u64 = 186;
const SYS_SET_TID_ADDRESS: u64 = 218;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_OPENAT: u64 = 257;

// errno values, returned negated.
const ENOENT: i64 = 2;
const EBADF: i64 = 9;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const ENOTTY: i64 = 25;
const EROFS: i64 = 30;
const ENAMETOOLONG: i64 = 36;
const ENOSYS: i64 = 38;
const ENOMEM: i64 = 12;
const ENODEV: i64 = 19;

const ARCH_SET_FS: u64 = 0x1002;
const ARCH_GET_FS: u64 = 0x1003;
const TIOCGWINSZ: u64 = 0x5413;
const AT_FDCWD: i64 = -100;
const O_ACCMODE: u64 = 3;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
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
    let (a1, a2, a3) = (frame.rdi, frame.rsi, frame.rdx);
    let result: i64 = match frame.rax {
        SYS_READ => linux_read(a1, a2, a3),
        SYS_WRITE => linux_write(a1, a2, a3),
        SYS_OPEN => linux_open(a1, a2),
        SYS_OPENAT => {
            if a1 as i64 != AT_FDCWD && !path_is_absolute(a2) {
                -ENOSYS // relative to a directory fd: no directory fds yet
            } else {
                linux_open(a2, a3)
            }
        }
        SYS_CLOSE => linux_close(a1),
        SYS_BRK => linux_brk(a1),
        SYS_MMAP => linux_mmap(a1, a2, a3, frame.r10, frame.r8, frame.r9),
        SYS_MUNMAP => linux_munmap(a1, a2),
        // No NX yet, and nothing maps pages read-only that a program later
        // asks to make writable, so there's nothing to change: succeed.
        SYS_MPROTECT => 0,
        SYS_IOCTL => linux_ioctl(a1, a2, a3),
        SYS_WRITEV => linux_writev(a1, a2, a3),
        SYS_GETPID | SYS_GETTID | SYS_SET_TID_ADDRESS => scheduler::current_pid() as i64,
        SYS_ARCH_PRCTL => linux_arch_prctl(a1, a2),
        SYS_EXIT | SYS_EXIT_GROUP => scheduler::exit_current_thread(),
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

/// Run `f` with the kernel's own page table active, then switch back.
/// Needed for anything touching the kernel heap (the filesystem, open-file
/// buffers), which a process's own page table doesn't map.
fn with_kernel_page_table<T>(f: impl FnOnce() -> T) -> T {
    let (caller, flags) = Cr3::read();
    let kernel = scheduler::kernel_page_table();
    if caller != kernel {
        unsafe { Cr3::write(kernel, flags) };
    }
    let result = f();
    if caller != kernel {
        unsafe { Cr3::write(caller, flags) };
    }
    result
}

/// read(fd, buf, count). Unlike Velora's own `read`, this blocks until at
/// least one byte is available on stdin, as Linux's does: programs reading
/// input expect to wait for it. Returns whatever's there once anything is
/// (no line buffering yet, so `fgets` and friends see keys as typed, and
/// Backspace arrives as a 0x08 byte rather than editing the line).
fn linux_read(fd: u64, buf: u64, count: u64) -> i64 {
    let count = count.min(256) as usize;
    if count == 0 {
        return 0;
    }
    match fd {
        0 => loop {
            let read = crate::syscall::sys_read_stdin(buf, count);
            if read > 0 {
                return read as i64;
            }
            scheduler::yield_now();
        },
        fd if fd >= scheduler::FIRST_FILE_FD => match crate::syscall::sys_read_file(fd, buf, count) {
            u64::MAX => -EBADF,
            read => read as i64,
        },
        _ => -EBADF,
    }
}

/// write(fd, buf, count): stdout and stderr both go to the screen.
fn linux_write(fd: u64, buf: u64, count: u64) -> i64 {
    if fd != 1 && fd != 2 {
        return -EBADF;
    }
    let mut written = 0u64;
    let mut staged = [0u8; 512];
    while written < count {
        let chunk = (count - written).min(staged.len() as u64) as usize;
        copy_from_user(buf + written, &mut staged[..chunk]);
        print_bytes(&staged[..chunk]);
        written += chunk as u64;
    }
    written as i64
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

fn path_is_absolute(ptr: u64) -> bool {
    let mut first = [0u8; 1];
    user_range_ok(ptr, 1, false) && {
        copy_from_user(ptr, &mut first);
        first[0] == b'/'
    }
}

/// open(path, flags). Read-only for now: the whole file is read in and
/// buffered, as Velora's own `open` does. Opening for writing returns
/// -EROFS until per-descriptor write support exists. There's no current
/// directory yet, so relative paths are taken from the root.
fn linux_open(path_ptr: u64, flags: u64) -> i64 {
    if flags & O_ACCMODE != 0 || flags & (O_CREAT | O_TRUNC) != 0 {
        return -EROFS;
    }
    let mut path_buf = [0u8; 256];
    let len = match copy_c_string(path_ptr, &mut path_buf) {
        Ok(len) => len,
        Err(errno) => return errno,
    };
    let Ok(path) = core::str::from_utf8(&path_buf[..len]) else {
        return -ENOENT;
    };
    let Some(data) = with_kernel_page_table(|| fs::read_file(path)) else {
        return -ENOENT;
    };
    match scheduler::open_file(data) {
        Some(fd) => fd as i64,
        None => -EMFILE,
    }
}

fn linux_close(fd: u64) -> i64 {
    match fd {
        0..=2 => 0, // the console stays usable; closing it is a no-op
        _ if crate::syscall::sys_close(fd) == 0 => 0,
        _ => -EBADF,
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
