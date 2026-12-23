// ============================================================
// personality/velora.rs
// Velora's own programs, and the calls they make, with `int 0x80`. They
// say they're Velora's in their file: build.rs marks the ones it builds.
//
// Convention (loosely Linux-like, but this kernel's own): RAX holds the
// syscall number going in and the return value coming back out; RDI, RSI,
// RDX, RCX hold up to four arguments. Only SYS_SPAWN currently needs all
// four (see its own doc comment) — everything else ignores the ones it
// doesn't use, the same way it always ignored RDX when it only needed one
// or two.
// ============================================================

use super::Personality;
use crate::entry::SyscallFrame;
use crate::scheduler;
use crate::spawn::spawn_from_path;
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use x86_64::registers::control::Cr3;

pub const SYS_WRITE: u64 = 0;
pub const SYS_READ: u64 = 1;
pub const SYS_EXIT: u64 = 2;
pub const SYS_OPEN: u64 = 3;
pub const SYS_CLOSE: u64 = 4;
pub const SYS_SPAWN: u64 = 5;
pub const SYS_WAIT: u64 = 6;
pub const SYS_SET_ECHO: u64 = 7;

pub static PERSONALITY: Personality = Personality { name: "velora", recognizes, load: super::load_elf, syscall, interrupt };

/// What a Velora program's ELF file has as its system: a 'V', which no
/// other system uses.
pub const ELF_MARK: u8 = b'V';

fn recognizes(header: &[u8]) -> bool {
    super::is_elf(header) && header.get(super::ELF_SYSTEM) == Some(&ELF_MARK)
}

/// The `syscall` instruction isn't how Velora's calls are made, so far.
fn syscall(frame: &mut SyscallFrame) -> u64 {
    crate::serial_println!("[velora] call {} made with `syscall` rather than `int 0x80`", frame.rax);
    u64::MAX
}

fn interrupt(number: u64, [arg1, arg2, arg3, arg4]: [u64; 4]) -> u64 {
    match number {
        SYS_WRITE => sys_write(arg1, arg2, arg3),
        SYS_READ => sys_read(arg1, arg2, arg3),
        SYS_OPEN => sys_open(arg1, arg2),
        SYS_CLOSE => sys_close(arg1),
        SYS_SPAWN => sys_spawn(arg1, arg2, arg3, arg4),
        SYS_WAIT => sys_wait(arg1),
        SYS_SET_ECHO => sys_set_echo(arg1),
        // `scheduler::exit_current_thread()` returns `!`, not `u64` — it
        // never comes back here to produce a value, the same way it never
        // comes back to `entry`'s own `call {dispatch}` either (see that
        // naked_asm's doc comment). Diverging is fine as a match arm: `!`
        // coerces to whatever type the other arms settle on.
        SYS_EXIT => scheduler::exit_with_status(0),
        _ => u64::MAX, // unknown syscall
    }
}

/// write(fd, ptr, len) -> bytes written, or u64::MAX on error. Only
/// fd == 1 (stdout, the VGA console) is supported. A `ptr`/`len` that
/// isn't actually mapped in the caller's own address space doesn't
/// produce an error return at all — it kills the calling thread, via
/// `copy_from_user`.
///
/// `int 0x80` doesn't change CR3, so at this point it's still whatever the
/// calling thread's own page table is — exactly what `copy_from_user`
/// needs to check and then read `ptr`'s buffer correctly, isolated or not.
/// No further CR3 juggling needed here at all: `println!` only ever
/// touches the VGA buffer, a fixed physical address identity-mapped into
/// every address space this kernel builds, never the heap.
fn sys_write(fd: u64, ptr: u64, len: u64) -> u64 {
    if fd != 1 {
        return u64::MAX;
    }
    let len = len.min(1024) as usize;

    let mut staged = [0u8; 1024];
    copy_from_user(ptr, &mut staged[..len]);

    match core::str::from_utf8(&staged[..len]) {
        Ok(s) => crate::print!("{}", s),
        Err(_) => crate::print!("<sys_write: invalid utf-8>"),
    }
    len as u64
}

/// set_echo(enabled) -> 0. Off puts the terminal in raw mode with no echo
/// (the shell draws its own line); on restores the standard line-at-a-time
/// mode with echo, for the programs it runs (see `tty::set_velora_echo`).
/// No pointer arguments, so nothing to validate, and no CR3 switch needed:
/// the terminal's state is a static in the kernel image, which every
/// address space maps.
fn sys_set_echo(enabled: u64) -> u64 {
    crate::tty::set_velora_echo(enabled != 0);
    0
}

/// read(fd, ptr, len) -> bytes read (possibly 0 if none are available right
/// now, for stdin, or if an open file is exhausted — this never blocks), or
/// u64::MAX on error. fd == 0 is stdin (decoded keyboard input); fd >=
/// `scheduler::FIRST_FILE_FD` is a file this thread opened via `sys_open`.
/// Every other fd (including 1, stdout — write-only) is an error. A `ptr`
/// that isn't actually mapped in the caller's own address space doesn't
/// produce an error return at all — it kills the calling thread, via
/// `sys_read_stdin`/`sys_read_file`'s own `user_range_ok` check.
fn sys_read(fd: u64, ptr: u64, len: u64) -> u64 {
    let len = len.min(256) as usize;
    if len == 0 {
        return 0;
    }

    if fd == 0 {
        return sys_read_stdin(ptr, len);
    }
    if fd >= scheduler::FIRST_FILE_FD {
        return sys_read_file(fd, ptr, len);
    }
    u64::MAX
}

/// The stdin case of `sys_read`, unchanged from before `sys_open`/file
/// reads existed: kernel-owned state (the queue of decoded keystrokes,
/// `task::keyboard`, fed by the keyboard interrupt handler via the same
/// async-task machinery `print_keypresses` uses) lives on the kernel heap,
/// which an isolated caller's own CR3 doesn't map — so, same reasoning as
/// `keyboard_interrupt_handler` (src/interrupts.rs), the kernel's own
/// address space has to be forced for that part. A stack-local buffer
/// stages the result so the switch back to the caller's own CR3 happens
/// *before* touching its buffer.
///
/// Validates `ptr` (`user_range_ok`) *before* popping anything off the
/// keyboard queue: those bytes are gone once popped, so checking only
/// after would mean a bad `ptr` loses real input to a kill that happens
/// to come after it's already been consumed, rather than before anything
/// is touched at all.
pub(crate) fn sys_read_stdin(ptr: u64, len: usize) -> u64 {
    if !user_range_ok(ptr, len, true) {
        scheduler::kill_current_thread("sys_read: destination pointer not mapped for write");
    }

    // Never waits: nothing typed yet reads as 0 bytes. The terminal's
    // state is a static, reachable under any page table.
    let mut staged = [0u8; 256];
    let read_count = match crate::tty::CONSOLE.read(&mut staged[..len], crate::time::uptime_nanos(), true) {
        crate::tty::Read::Done(count) => count,
        crate::tty::Read::Wait(_) => 0,
    };

    if read_count > 0 {
        copy_to_user(ptr, &staged[..read_count]);
    }
    read_count as u64
}

/// The open-file case of `sys_read`: copy up to `len` bytes from the
/// calling thread's own `fd` (`scheduler::read_open_file`, which handles
/// the same CR3 juggling `sys_read_stdin` does above, since an open file's
/// buffered bytes are heap-backed too) into its buffer at `ptr`.
///
/// Same reasoning as `sys_read_stdin`'s own up-front check: `ptr` is
/// validated before `read_open_file` ever advances the file's read
/// position, so a bad `ptr` is caught before it can skip past real file
/// contents that were never actually delivered anywhere.
pub(crate) fn sys_read_file(fd: u64, ptr: u64, len: usize) -> u64 {
    if !user_range_ok(ptr, len, true) {
        scheduler::kill_current_thread("sys_read: destination pointer not mapped for write");
    }

    let mut staged = [0u8; 256];
    match scheduler::read_open_file(fd, &mut staged[..len]) {
        Some(count) => {
            if count > 0 {
                copy_to_user(ptr, &staged[..count]);
            }
            count as u64
        }
        None => u64::MAX,
    }
}

/// open(path_ptr, path_len) -> fd, or u64::MAX if the path isn't valid
/// UTF-8, doesn't exist on the
/// disk (`fs::read_file`), or the calling process has no descriptor free
/// below its RLIMIT_NOFILE. Reads the *entire* file
/// into a kernel-owned buffer immediately — `fs::read_file` has no
/// partial/streaming read of its own — so later `read(fd, ...)` calls just
/// copy out of that buffer.
///
/// `path_ptr`/`path_len` describe a buffer in the caller's own address
/// space, checked via `copy_from_user` (which kills the calling thread
/// rather than returning an error if `path_ptr` isn't actually mapped) —
/// capped at a small length rather than an arbitrary one.
fn sys_open(path_ptr: u64, path_len: u64) -> u64 {
    if path_len == 0 || path_len > 255 {
        return u64::MAX;
    }
    let path_len = path_len as usize;

    // Copied onto the stack — mapped under every address space this kernel
    // ever builds, unlike `path_ptr` itself, which points into the
    // *caller's* own — before the CR3 switch below leaves that behind.
    // `fs::read_file` needs both this path *and* the kernel heap (for the
    // `Vec<u8>` it hands back), and those two requirements can't be
    // satisfied under the same CR3 for an isolated caller, so the path has
    // to be captured first, independent of whichever address space is
    // active once `fs::read_file` actually runs.
    let mut staged_path = [0u8; 255];
    copy_from_user(path_ptr, &mut staged_path[..path_len]);
    let path = match core::str::from_utf8(&staged_path[..path_len]) {
        Ok(s) => s,
        Err(_) => return u64::MAX,
    };

    // Same reasoning (and the same pattern) as `sys_read_stdin`'s own CR3
    // handling: `fs::read_file` touches the kernel heap, which an isolated
    // caller's own CR3 doesn't map.
    let (caller_page_table, flags) = Cr3::read();
    let kernel_page_table = scheduler::kernel_page_table();
    let needs_switch = caller_page_table != kernel_page_table;
    if needs_switch {
        unsafe { Cr3::write(kernel_page_table, flags) };
    }
    let data = crate::fs::read_file(path);
    if needs_switch {
        unsafe { Cr3::write(caller_page_table, flags) };
    }

    match data {
        Some(data) => scheduler::open_file(data).unwrap_or(u64::MAX),
        None => u64::MAX,
    }
}

/// close(fd) -> 0 on success, u64::MAX if `fd` wasn't a file the calling
/// thread currently had open. Frees the file's buffered contents
/// immediately (`scheduler::close_file`) rather than waiting for the
/// thread to exit — purely a courtesy to a caller that wants to free up a
/// slot in its descriptor table without exiting;
/// nothing about correctness depends on a program ever calling this, since
/// `reap_zombie` frees every still-open file at exit regardless.
pub(crate) fn sys_close(fd: u64) -> u64 {
    if scheduler::close_file(fd) { 0 } else { u64::MAX }
}

/// spawn(path_ptr, path_len, args_ptr, args_len) -> pid, or u64::MAX if the
/// path isn't valid UTF-8, doesn't name a file `fs::read_file` can find,
/// that file doesn't parse as a well-formed ELF64 executable (`elf::load`),
/// or `args_len` is too long to fit the fixed staging buffer below. Looks
/// `path` up on the disk, loads it into a brand-new isolated address
/// space, and spawns a new ring-3 thread running it (`scheduler::
/// spawn_user`) — this is what actually lets a running program launch
/// another one, the piece a shell needs that no other syscall here
/// provides; every process before this one only ever came from kernel
/// boot code calling `elf::load`/`scheduler::spawn_isolated` directly.
///
/// `args_ptr`/`args_len` describe a second buffer, entirely separate from
/// `path` — raw bytes handed to the new program as-is (RDI/RSI at its
/// first instruction, see `userspace::enter_ring3`), not parsed or
/// validated as UTF-8 here at all: what they mean, if anything, is up to
/// the program that receives them. `args_len == 0` is a normal "no
/// arguments" call, not an error — `args_ptr` goes unchecked in that case,
/// the same way an unused `path_ptr` would if `path_len` were somehow 0
/// (which is itself already rejected above, unlike `args_len`).
///
/// Not real `fork()`: this never duplicates the calling process's own
/// memory the way a true fork would (needed for e.g. a process that wants
/// to keep running its own code in a child copy of itself) — it only ever
/// loads and runs a *different* program from a path, closer to
/// `posix_spawn`. That's deliberate: a shell needs to launch other
/// programs, not clone itself, and real `fork` would additionally need
/// copy-on-write address-space duplication this kernel has no machinery
/// for at all yet.
fn sys_spawn(path_ptr: u64, path_len: u64, args_ptr: u64, args_len: u64) -> u64 {
    if path_len == 0 || path_len > 255 || args_len > 255 {
        return u64::MAX;
    }
    let path_len = path_len as usize;
    let args_len = args_len as usize;

    let mut staged_path = [0u8; 255];
    copy_from_user(path_ptr, &mut staged_path[..path_len]);
    let path = match core::str::from_utf8(&staged_path[..path_len]) {
        Ok(s) => s,
        Err(_) => return u64::MAX,
    };

    // Staged the same way `path` is, and for the same reason: both need
    // copying out of the caller's own address space before the CR3 switch
    // below leaves it behind.
    let mut staged_args = [0u8; 255];
    if args_len > 0 {
        copy_from_user(args_ptr, &mut staged_args[..args_len]);
    }
    let args = &staged_args[..args_len];

    // Same reasoning as sys_open's own CR3 handling: fs::read_file,
    // elf::load, and scheduler::spawn_user all touch the kernel heap
    // and/or the global frame allocator, none of which an isolated
    // caller's own CR3 maps.
    let (caller_page_table, flags) = Cr3::read();
    let kernel_page_table = scheduler::kernel_page_table();
    let needs_switch = caller_page_table != kernel_page_table;
    if needs_switch {
        unsafe { Cr3::write(kernel_page_table, flags) };
    }
    let pid = spawn_from_path(path, path, args);
    if needs_switch {
        unsafe { Cr3::write(caller_page_table, flags) };
    }

    // The new program, a session leader, has the terminal: it's what
    // Ctrl+C reaches while it runs.
    if let Some(pid) = pid {
        crate::tty::give_to_session(pid);
    }
    pid.unwrap_or(u64::MAX)
}

/// wait(pid) -> 0 once the thread `pid` refers to (from `sys_spawn`'s
/// return value) has finished — however it finished, a clean `exit()` or
/// an involuntary `scheduler::kill_current_thread` — or u64::MAX
/// immediately if `pid` doesn't refer to a thread that's alive right now.
/// No exit status: this kernel's own `exit_current_thread` doesn't record
/// one anywhere, so there's nothing here to hand back beyond "it's gone
/// now" — a real Unix `wait`'s exit-code/signal reporting is deliberately
/// out of scope for this first pass.
///
/// The caller sleeps until the thread exits (`scheduler::wait_for_exit`).
fn sys_wait(pid: u64) -> u64 {
    if !scheduler::thread_alive(pid) {
        return u64::MAX;
    }
    scheduler::wait_for_exit(pid);
    0
}
