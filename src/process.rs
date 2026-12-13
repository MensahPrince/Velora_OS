// ============================================================
// process.rs
// The Linux syscalls that create, replace, wait for and signal processes
// (fork/vfork/clone, execve, wait4, kill, sigaction, sigprocmask,
// sigreturn, process groups), plus the descriptor plumbing a shell needs
// to connect them (pipe, dup, poll). src/linux.rs dispatches to these.
//
// The model, briefly: a process is one or more scheduler threads sharing
// an address space (memory.rs), descriptor table (file.rs) and signal
// handlers (signal.rs); each thread has its own registers, stack, signal
// mask and pending signals. `fork` copies the process, with one thread;
// `clone` with CLONE_THREAD adds a thread to it; `execve` replaces the
// address space in place, ending the other threads, and keeps the
// descriptors; `exit` ends a thread and `exit_group` the process, whose
// last thread leaves a small record behind for the parent's `wait4`
// (scheduler::ExitRecord).
// ============================================================

use crate::file::{self, EAGAIN, EBADF, EINVAL};
use crate::interrupts::TrapFrame;
use crate::linux::{copy_c_string, kernel, SyscallFrame, MMAP_BASE};
use crate::memory;
use crate::scheduler::{self, with_kernel_page_table, UserMemory, WaitResult, FORK_FRAME_WORDS};
use crate::signal::{self, SigAction, SA_NODEFER, SA_RESETHAND, SA_RESTORER, SIG_DFL, SIG_IGN};
use crate::syscall::{copy_from_user, copy_to_user, user_range_ok};
use alloc::vec::Vec;
use x86_64::registers::rflags::RFlags;

const ENOENT: i64 = 2;
const ESRCH: i64 = 3;
const EINTR: i64 = 4;
const E2BIG: i64 = 7;
const ENOEXEC: i64 = 8;
const ECHILD: i64 = 10;
const ENOMEM: i64 = 12;
const EFAULT: i64 = 14;

const CLONE_VM: u64 = 0x100;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x1000000;
const WNOHANG: u64 = 1;
const WUNTRACED: u64 = 2;
const WCONTINUED: u64 = 8;

// ------------------------------------------------------------------
// fork, execve, exit, wait4
// ------------------------------------------------------------------

/// fork(), vfork() and clone(): a new process that's a copy of this one,
/// returning the child's pid here and 0 in the child.
///
/// `vfork` and `clone(CLONE_VM | CLONE_VFORK)` (what `posix_spawn` uses)
/// are meant to share memory with the parent until the child calls
/// `execve`. Here they get a copy instead, which behaves the same for
/// everything that follows the rules (the child only calls `execve` or
/// `_exit`). `clone` with CLONE_THREAD makes a thread instead
/// (`new_thread`).
pub fn fork(frame: &SyscallFrame, flags: u64, child_stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
    if flags & CLONE_THREAD != 0 {
        return new_thread(frame, flags, child_stack, parent_tid, child_tid, tls);
    }
    let mut registers = frame.to_words();
    registers[SyscallFrame::RAX] = 0; // what the child sees fork() return
    registers[SyscallFrame::R11] |= RFlags::INTERRUPT_FLAG.bits();
    // A new stack, if given, whether or not memory is shared, as on
    // Linux: musl's clone(fn, stack, SIGCHLD, arg) puts `fn` and `arg` on
    // that stack before the syscall, and the child pops them from there.
    // The copied address space has the same bytes at the same address.
    if child_stack != 0 {
        registers[SyscallFrame::USER_RSP] = child_stack;
    }
    let parent_table = scheduler::current_page_table();

    let child = kernel(|| {
        let (child_table, mut child_mapper) = memory::fork_address_space(parent_table).ok_or(ENOMEM)?;
        let physical_memory_offset = memory::physical_memory_offset();
        let mut kernel_mapper = unsafe { memory::mapper_for(scheduler::kernel_page_table(), physical_memory_offset) };
        let tls = (flags & CLONE_SETTLS != 0).then_some(tls);
        match scheduler::fork_current(
            registers,
            child_table,
            tls,
            &mut kernel_mapper,
            &mut child_mapper,
            &mut memory::GlobalFrameAllocator,
        ) {
            Some(pid) => Ok(pid as i64),
            None => {
                unsafe {
                    memory::free_address_space(child_table, physical_memory_offset, 0..0, &mut memory::GlobalFrameAllocator)
                };
                Err(EAGAIN)
            }
        }
    });
    child
}

/// `clone` with CLONE_THREAD (`pthread_create`): a new thread of this
/// process, starting on `child_stack` with this thread's registers and 0
/// in RAX. Linux requires CLONE_VM and CLONE_SIGHAND with it. The new
/// thread's id is written to `parent_tid` (CLONE_PARENT_SETTID) and
/// `child_tid` (CLONE_CHILD_SETTID) before it can run, and `child_tid` is
/// cleared and woken when it exits (CLONE_CHILD_CLEARTID).
fn new_thread(frame: &SyscallFrame, flags: u64, child_stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
    if flags & (CLONE_VM | CLONE_SIGHAND) != CLONE_VM | CLONE_SIGHAND || child_stack == 0 {
        return -EINVAL;
    }
    let mut registers = frame.to_words();
    registers[SyscallFrame::RAX] = 0;
    registers[SyscallFrame::R11] |= RFlags::INTERRUPT_FLAG.bits();
    registers[SyscallFrame::USER_RSP] = child_stack;
    let tls = (flags & CLONE_SETTLS != 0).then_some(tls);
    let clear = if flags & CLONE_CHILD_CLEARTID != 0 { child_tid } else { 0 };
    let table = scheduler::current_page_table();
    // Interrupts off until the ids are written, so the thread can't run
    // and read them first.
    x86_64::instructions::interrupts::without_interrupts(|| {
        let tid = kernel(|| {
            let offset = memory::physical_memory_offset();
            let mut kernel_mapper = unsafe { memory::mapper_for(scheduler::kernel_page_table(), offset) };
            let mut mapper = unsafe { memory::mapper_for(table, offset) };
            scheduler::spawn_thread(registers, tls, clear, &mut kernel_mapper, &mut mapper, &mut memory::GlobalFrameAllocator)
                .map(|tid| tid as i64)
                .ok_or(EAGAIN)
        });
        if tid > 0 {
            for (flag, address) in [(CLONE_PARENT_SETTID, parent_tid), (CLONE_CHILD_SETTID, child_tid)] {
                if flags & flag != 0 && user_range_ok(address, 4, true) {
                    copy_to_user(address, &(tid as u32).to_le_bytes());
                }
            }
        }
        tid
    })
}

/// The most argument and environment bytes `execve` accepts in total.
const MAX_EXEC_STRINGS: usize = 64 * 1024;
/// And the most separate strings.
const MAX_EXEC_COUNT: usize = 1024;

/// Copy a NULL-terminated array of string pointers (argv or envp) in from
/// the program, onto the kernel heap.
fn copy_string_array(array: u64, out: &mut Vec<Vec<u8>>, total: &mut usize) -> Result<(), i64> {
    if array == 0 {
        return Ok(()); // Linux accepts NULL as an empty list
    }
    for i in 0..MAX_EXEC_COUNT as u64 {
        let slot = array.checked_add(i * 8).ok_or(EFAULT)?;
        if !user_range_ok(slot, 8, false) {
            return Err(EFAULT);
        }
        let mut pointer = [0u8; 8];
        copy_from_user(slot, &mut pointer);
        let pointer = u64::from_le_bytes(pointer);
        if pointer == 0 {
            return Ok(());
        }
        let mut buf = [0u8; 256];
        let len = copy_c_string(pointer, &mut buf).map_err(|e| -e)?;
        *total += len + 1;
        if *total > MAX_EXEC_STRINGS {
            return Err(E2BIG);
        }
        with_kernel_page_table(|| out.push(buf[..len].to_vec()));
    }
    Err(E2BIG)
}

/// execve(path, argv, envp): replace this process's program with the one
/// at `path`. Descriptors stay open (except close-on-exec ones), as do the
/// pid, parent, directory and ignored signals. Doesn't return on success:
/// the syscall "returns" into the new program's entry point.
pub fn execve(frame: &mut SyscallFrame, path_ptr: u64, argv_ptr: u64, envp_ptr: u64) -> i64 {
    let mut path_buf = [0u8; 256];
    let path_len = match copy_c_string(path_ptr, &mut path_buf) {
        Ok(len) => len,
        Err(errno) => return errno,
    };
    let Ok(path) = core::str::from_utf8(&path_buf[..path_len]) else { return -ENOENT };

    let mut argv: Vec<Vec<u8>> = Vec::new();
    let mut envp: Vec<Vec<u8>> = Vec::new();
    let mut total = 0;
    let copied = copy_string_array(argv_ptr, &mut argv, &mut total)
        .and_then(|_| copy_string_array(envp_ptr, &mut envp, &mut total));

    let loaded = with_kernel_page_table(|| -> Result<_, i64> {
        copied?;
        let loaded = load_program(path, &mut argv, &envp)?;
        let args: Vec<&[u8]> = argv.iter().map(|a| a.as_slice()).collect();
        Ok((loaded, scheduler::Identity::new(path.as_bytes(), &args)))
    });
    // The lists are on the kernel heap: free them under its page table.
    with_kernel_page_table(move || drop((argv, envp)));
    let ((new_table, entry, stack_top, brk_start), identity) = match loaded {
        Ok(loaded) => loaded,
        Err(errno) => return -errno,
    };

    // The other threads go first (as Linux's execve does): they run in the
    // address space about to be freed. Wait until they're gone entirely,
    // freed too, not just told.
    if scheduler::sibling_threads_remain() {
        scheduler::zap_siblings(None);
        while scheduler::sibling_threads_remain() {
            if scheduler::current_zapped() {
                // Another thread ended the process meanwhile.
                let stack = scheduler::current_kernel_stack();
                with_kernel_page_table(|| unsafe {
                    memory::free_address_space(new_table, memory::physical_memory_offset(), stack, &mut memory::GlobalFrameAllocator)
                });
                scheduler::exit_thread(None);
            }
            let wait = scheduler::Wait::new(&[], Some(crate::time::uptime_nanos() + 1_000_000));
            wait.sleep();
        }
    }

    // Past the point of no return: the old program is gone from here on.
    with_kernel_page_table(|| drop(scheduler::fd_take_cloexec()));
    let memory = UserMemory { brk_start, brk: brk_start, mmap_next: MMAP_BASE };
    let old_table = scheduler::replace_current_image(new_table, memory);
    scheduler::set_current_identity(identity);
    if let Some(old_table) = old_table {
        let stack = scheduler::current_kernel_stack();
        with_kernel_page_table(|| {
            unsafe {
                memory::free_address_space(old_table, memory::physical_memory_offset(), stack, &mut memory::GlobalFrameAllocator)
            };
            crate::cache::sync_shared(); // what the old program's shared mappings wrote
        });
    }

    // Start the new program with clean registers, as Linux does.
    *frame = SyscallFrame::from_words([0; FORK_FRAME_WORDS]);
    frame.rcx = entry;
    frame.user_rsp = stack_top;
    frame.r11 = RFlags::INTERRUPT_FLAG.bits() | 0x2;
    0
}

/// Read and load the program at `path` into a new address space, for
/// `execve`. A script starting with `#!` runs its interpreter instead,
/// with the script's path added to the arguments. Returns the new page
/// table, entry point, initial stack pointer and heap start.
fn load_program(path: &str, argv: &mut Vec<Vec<u8>>, envp: &[Vec<u8>]) -> Result<(x86_64::structures::paging::PhysFrame, u64, u64, u64), i64> {
    let resolved = file::resolve(path);
    let meta = crate::fs::metadata(&resolved).ok_or(ENOENT)?;
    if meta.is_dir {
        return Err(13); // EACCES
    }
    let mut data = crate::cache::read_whole(&resolved).ok_or(ENOENT)?;

    if data.starts_with(b"#!") {
        let line_end = data.iter().position(|&b| b == b'\n').unwrap_or(data.len()).min(256);
        let line = core::str::from_utf8(&data[2..line_end]).map_err(|_| ENOEXEC)?.trim();
        let (interpreter, argument) = match line.split_once(char::is_whitespace) {
            Some((interpreter, argument)) => (interpreter, Some(argument.trim())),
            None => (line, None),
        };
        // argv becomes: interpreter [argument] script-path original-argv[1..]
        let mut new_argv = Vec::new();
        new_argv.push(interpreter.as_bytes().to_vec());
        if let Some(argument) = argument.filter(|a| !a.is_empty()) {
            new_argv.push(argument.as_bytes().to_vec());
        }
        new_argv.push(path.as_bytes().to_vec());
        new_argv.extend(argv.drain(..).skip(1));
        *argv = new_argv;
        let interpreter = file::resolve(interpreter);
        data = crate::cache::read_whole(&interpreter).ok_or(ENOENT)?;
    }

    // A dynamically linked program names its interpreter (musl's dynamic
    // linker), which is loaded alongside it and runs first.
    let interpreter = match crate::elf::interpreter_path(&data) {
        Some(name) => Some(crate::cache::read_whole(&file::resolve(name)).ok_or(ENOENT)?),
        None => None,
    };

    let argv_refs: Vec<&[u8]> = argv.iter().map(|a| a.as_slice()).collect();
    let envp_refs: Vec<&[u8]> = envp.iter().map(|e| e.as_slice()).collect();
    let start = crate::elf::StartInfo { argv: &argv_refs, envp: &envp_refs };
    let (mut mapper, loaded) = crate::elf::load(
        &data,
        interpreter.as_deref(),
        memory::physical_memory_offset(),
        &mut memory::GlobalFrameAllocator,
        &[],
        &start,
    )
    .ok_or(ENOEXEC)?;
    if !scheduler::map_current_kernel_stack(&mut mapper, &mut memory::GlobalFrameAllocator) {
        let stack = scheduler::current_kernel_stack();
        unsafe {
            memory::free_address_space(loaded.page_table, memory::physical_memory_offset(), stack, &mut memory::GlobalFrameAllocator)
        };
        return Err(ENOMEM);
    }
    Ok((loaded.page_table, loaded.entry.as_u64(), loaded.stack_top.as_u64(), loaded.brk_start))
}

/// exit(code) / exit_group(code).
pub fn exit(code: u64) -> ! {
    scheduler::exit_with_status(((code & 0xFF) as u32) << 8)
}

/// exit(code): end just this thread. If it's the process's last, that's
/// `exit_group(code)`. Otherwise its `clear_child_tid` word is cleared and
/// woken, which is how `pthread_join` hears of it.
pub fn exit_thread(code: u64) -> ! {
    let status = ((code & 0xFF) as u32) << 8;
    if !scheduler::has_sibling_threads() {
        scheduler::exit_with_status(status);
    }
    let address = scheduler::take_clear_child_tid();
    if address != 0 && user_range_ok(address, 4, true) {
        copy_to_user(address, &0u32.to_le_bytes());
        crate::futex::wake(address, 1);
    }
    scheduler::exit_thread(Some(status))
}

/// tkill(tid, signal) and tgkill(tgid, tid, signal): a signal for one
/// thread (`pthread_kill`, and `raise` in a C library). `tgid` 0 for
/// tkill, which doesn't check the process.
pub fn tkill(tgid: u64, tid: u64, signal: u64) -> i64 {
    if signal > signal::NSIG as u64 {
        return -EINVAL;
    }
    let found = if signal == 0 {
        scheduler::thread_alive(tid)
    } else {
        scheduler::signal_thread(tgid, tid, signal as u8)
    };
    if found { 0 } else { -ESRCH }
}

/// wait4(pid, status, options, rusage): wait for a child to exit (see
/// `scheduler::wait_child` for what `pid` selects), store its status, and
/// return its pid. With WNOHANG, returns 0 instead of waiting. With
/// WUNTRACED it also reports a child that stopped, and with WCONTINUED
/// one that was continued, as job control needs.
pub fn wait4(pid: u64, status_ptr: u64, options: u64, rusage: u64) -> i64 {
    let mut wait: Option<scheduler::Wait> = None;
    loop {
        let found = match scheduler::wait_child(pid as i64, options & WUNTRACED != 0, options & WCONTINUED != 0) {
            // wait(2)'s encodings: stopped is the signal << 8 | 0x7f,
            // continued is 0xffff.
            WaitResult::Stopped(child, signal) => WaitResult::Exited(child, (signal as u32) << 8 | 0x7f),
            WaitResult::Continued(child) => WaitResult::Exited(child, 0xffff),
            other => other,
        };
        match found {
            WaitResult::Exited(child, status) => {
                if status_ptr != 0 {
                    if !user_range_ok(status_ptr, 4, true) {
                        return -EFAULT;
                    }
                    copy_to_user(status_ptr, &status.to_le_bytes());
                }
                if rusage != 0 && user_range_ok(rusage, 144, true) {
                    copy_to_user(rusage, &[0u8; 144]);
                }
                return child as i64;
            }
            WaitResult::NoChildren => return -ECHILD,
            WaitResult::Stopped(..) | WaitResult::Continued(..) => unreachable!("converted above"),
            WaitResult::NotYet if options & WNOHANG != 0 => return 0,
            WaitResult::NotYet => {
                if interrupted() {
                    return -EINTR;
                }
                // Armed, then one more look, then sleep until a child exits.
                match &wait {
                    Some(wait) => wait.sleep(),
                    None => {
                        let me = scheduler::current_tgid();
                        wait = Some(scheduler::Wait::new(&[scheduler::child_change_channel(me)], None));
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------
// Signals
// ------------------------------------------------------------------

/// kill(pid, signal): pid > 0 is one process, 0 the caller's process
/// group, < -1 group -pid. Signal 0 only checks the target exists.
pub fn kill(pid: u64, signal: u64) -> i64 {
    if signal > signal::NSIG as u64 {
        return -EINVAL;
    }
    let pid = pid as i64;
    let signal = signal as u8;
    let found = match pid {
        p if p > 0 => {
            if signal == 0 {
                scheduler::pgid_of(p as u64).is_some()
            } else {
                scheduler::signal_pid(p as u64, signal)
            }
        }
        0 => {
            let group = scheduler::pgid_of(0).unwrap_or(0);
            signal == 0 || scheduler::signal_group(group, signal) > 0
        }
        -1 => true, // "everyone": not supported, quietly succeeds
        p => signal == 0 || scheduler::signal_group((-p) as u64, signal) > 0,
    };
    if found { 0 } else { -ESRCH }
}

/// rt_sigaction(signal, act, oldact, sigsetsize).
pub fn sigaction(signal: u64, act: u64, old: u64) -> i64 {
    let signal = signal as usize;
    if signal == 0 || signal > signal::NSIG {
        return -EINVAL;
    }
    let mut new = None;
    if act != 0 {
        if signal == signal::SIGKILL as usize || signal == signal::SIGSTOP as usize {
            return -EINVAL;
        }
        if !user_range_ok(act, 32, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 32];
        copy_from_user(act, &mut raw);
        let word = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        new = Some(SigAction { handler: word(0), flags: word(1), restorer: word(2), mask: word(3) });
    }
    let previous = scheduler::with_signals(|signals| {
        let previous = signals.actions[signal - 1];
        if let Some(new) = new {
            signals.actions[signal - 1] = new;
            if new.handler == SIG_IGN {
                signals.pending &= !signal::bit(signal as u8);
            }
        }
        previous
    });
    if old != 0 {
        if !user_range_ok(old, 32, true) {
            return -EFAULT;
        }
        let mut raw = [0u8; 32];
        for (i, word) in [previous.handler, previous.flags, previous.restorer, previous.mask].iter().enumerate() {
            raw[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        copy_to_user(old, &raw);
    }
    0
}

/// rt_sigprocmask(how, set, oldset, sigsetsize).
pub fn sigprocmask(how: u64, set: u64, old: u64) -> i64 {
    const SIG_BLOCK: u64 = 0;
    const SIG_UNBLOCK: u64 = 1;
    const SIG_SETMASK: u64 = 2;
    let mut new = None;
    if set != 0 {
        if !user_range_ok(set, 8, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 8];
        copy_from_user(set, &mut raw);
        new = Some(u64::from_le_bytes(raw));
        if how > SIG_SETMASK {
            return -EINVAL;
        }
    }
    let unblockable = signal::bit(signal::SIGKILL) | signal::bit(signal::SIGSTOP);
    let previous = scheduler::with_signals(|signals| {
        let previous = signals.blocked;
        if let Some(new) = new {
            signals.blocked = match how {
                SIG_BLOCK => previous | new,
                SIG_UNBLOCK => previous & !new,
                _ => new,
            } & !unblockable;
        }
        previous
    });
    if old != 0 {
        if !user_range_ok(old, 8, true) {
            return -EFAULT;
        }
        copy_to_user(old, &previous.to_le_bytes());
    }
    let _ = SIG_UNBLOCK;
    0
}

/// Whether a blocking syscall should give up with EINTR: a signal is
/// pending that will actually do something (run a handler, or end the
/// process). Pending signals that would be ignored are dropped here.
/// rt_sigsuspend(mask, size): wait for a signal with `mask` as the blocked
/// set, then return EINTR; the old mask is back once the handler has run.
/// This is how a shell's `wait` sleeps until SIGCHLD.
pub fn sigsuspend(mask_ptr: u64, size: u64) -> i64 {
    if size != 8 {
        return -EINVAL;
    }
    if !user_range_ok(mask_ptr, 8, false) {
        return -crate::linux::EFAULT;
    }
    let mut raw = [0u8; 8];
    copy_from_user(mask_ptr, &mut raw);
    let unblockable = signal::bit(signal::SIGKILL) | signal::bit(signal::SIGSTOP);
    let mask = u64::from_le_bytes(raw) & !unblockable;
    // Armed before the new mask can let a signal through: sending one
    // wakes the thread whatever it's waiting on.
    let wait = scheduler::Wait::new(&[], None);
    scheduler::with_signals(|signals| {
        signals.saved_mask = Some(signals.blocked);
        signals.blocked = mask;
    });
    while !interrupted() {
        wait.sleep();
    }
    -crate::linux::EINTR
}

///
/// A stop signal (Ctrl+Z) stops the process right here, and once it's
/// continued the syscall carries on waiting, as on Linux, rather than
/// failing with EINTR.
pub fn interrupted() -> bool {
    if scheduler::current_zapped() {
        return true; // another thread ended the process: stop waiting
    }
    enum Next {
        Interrupt,
        Stop(u8),
    }
    loop {
        let next = scheduler::with_signals(|signals| {
            while let Some(sig) = signals.next_deliverable() {
                let action = signals.actions[sig as usize - 1];
                let default = signal::default_action(sig);
                if action.handler != SIG_IGN && (action.handler != SIG_DFL || default == signal::DefaultAction::Terminate) {
                    return Some(Next::Interrupt);
                }
                signals.pending &= !signal::bit(sig);
                if action.handler == SIG_DFL && default == signal::DefaultAction::Stop {
                    return Some(Next::Stop(sig));
                }
            }
            None
        });
        match next {
            None => return false,
            Some(Next::Interrupt) => return true,
            Some(Next::Stop(sig)) => stop(sig),
        }
    }
}

/// pause(): sleep until a signal arrives that runs a handler or ends the
/// process. Always EINTR, once it returns.
pub fn pause() -> i64 {
    let wait = scheduler::Wait::new(&[], None);
    while !interrupted() {
        wait.sleep();
    }
    -EINTR
}

/// Stop the running process with stop signal `sig` (its parent is told),
/// and sleep until it's continued: by SIGCONT, or by SIGKILL so it can die.
///
/// In an orphaned process group, only SIGSTOP stops: SIGTSTP, SIGTTIN and
/// SIGTTOU are dropped, as on Linux, since no shell is left to continue it.
pub fn stop(sig: u8) {
    if sig != signal::SIGSTOP && scheduler::current_group_orphaned() {
        return;
    }
    let wait = scheduler::Wait::new(&[], None);
    scheduler::stop_current(sig);
    while scheduler::current_stopped() {
        wait.sleep();
    }
}

/// Another thread stopped the process (a stop signal stops all of its
/// threads): sleep until it's continued.
pub fn wait_while_stopped() {
    if !scheduler::current_stopped() {
        return;
    }
    let wait = scheduler::Wait::new(&[], None);
    while scheduler::current_stopped() {
        wait.sleep();
    }
}

/// A program's registers where a signal handler interrupts it: all fifteen
/// general-purpose registers (in `SyscallFrame` order: r15 ... rax, r11,
/// rcx), then RIP, RSP and RFLAGS. Whether the signal arrives at a syscall
/// or at a timer interrupt, this is what the handler's frame saves and
/// `rt_sigreturn` restores, exactly.
#[derive(Clone, Copy)]
struct UserContext {
    registers: [u64; 15],
    rip: u64,
    rsp: u64,
    rflags: u64,
}

const CONTEXT_WORDS: usize = 18;
// Positions in `UserContext::registers`.
const REG_RDX: usize = 9;
const REG_RSI: usize = 10;
const REG_RDI: usize = 11;
const REG_RAX: usize = 12;

impl UserContext {
    /// At a syscall, about to return `result`. `syscall` itself put RIP in
    /// RCX and RFLAGS in R11, which is what those hold on return anyway.
    fn from_syscall(frame: &SyscallFrame, result: u64) -> UserContext {
        let words = frame.to_words();
        let mut registers = [0; 15];
        registers.copy_from_slice(&words[..15]);
        registers[REG_RAX] = result;
        UserContext { registers, rip: frame.rcx, rsp: frame.user_rsp, rflags: frame.r11 }
    }

    /// Return from the syscall into this context. `sysret` takes RIP from
    /// RCX and RFLAGS from R11, so those two don't keep their own values;
    /// that's only used to start a handler, which expects nothing in them.
    fn to_syscall(&self, frame: &mut SyscallFrame) {
        let mut words = [0; FORK_FRAME_WORDS];
        words[..15].copy_from_slice(&self.registers);
        let mut new = SyscallFrame::from_words(words);
        new.rcx = self.rip;
        new.r11 = self.rflags;
        new.user_rsp = self.rsp;
        *frame = new;
    }

    fn from_trap(frame: &TrapFrame) -> UserContext {
        let registers = [
            frame.r15, frame.r14, frame.r13, frame.r12, frame.rbx, frame.rbp, frame.r9, frame.r8, frame.r10,
            frame.rdx, frame.rsi, frame.rdi, frame.rax, frame.r11, frame.rcx,
        ];
        UserContext { registers, rip: frame.rip, rsp: frame.rsp, rflags: frame.rflags }
    }

    fn to_trap(&self, frame: &mut TrapFrame) {
        let r = &self.registers;
        (frame.r15, frame.r14, frame.r13, frame.r12, frame.rbx, frame.rbp, frame.r9, frame.r8) =
            (r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]);
        (frame.r10, frame.rdx, frame.rsi, frame.rdi, frame.rax, frame.r11, frame.rcx) =
            (r[8], r[9], r[10], r[11], r[12], r[13], r[14]);
        frame.rip = self.rip;
        frame.rsp = self.rsp;
        frame.rflags = self.rflags;
    }

    fn to_words(&self) -> [u64; CONTEXT_WORDS] {
        let mut words = [0; CONTEXT_WORDS];
        words[..15].copy_from_slice(&self.registers);
        words[15] = self.rip;
        words[16] = self.rsp;
        words[17] = self.rflags;
        words
    }

    fn from_words(words: &[u64; CONTEXT_WORDS]) -> UserContext {
        let mut registers = [0; 15];
        registers.copy_from_slice(&words[..15]);
        UserContext { registers, rip: words[15], rsp: words[16], rflags: words[17] }
    }
}

/// The RFLAGS bits a program may set for itself (through `rt_sigreturn`):
/// CF, PF, AF, ZF, SF, DF, OF, AC and ID. Not TF: single-stepping raises
/// debug exceptions, which this kernel has no handler for.
const USER_RFLAGS: u64 = 0x1 | 0x4 | 0x10 | 0x40 | 0x80 | 0x400 | 0x800 | 0x4_0000 | 0x20_0000;

/// Whether `address` is somewhere a program can run or keep its stack: in
/// the lower, user half of the address space. Returning to anything else
/// would fault in the kernel, or worse.
fn user_address(address: u64) -> bool {
    address < 0x0000_8000_0000_0000
}

/// The layout of the frame a handler runs on, from its (16-aligned) base:
/// the saved SSE state, the saved context, the mask to restore, then
/// siginfo. The handler's return address (the C library's restorer, which
/// calls `rt_sigreturn`) sits just below the base.
const FRAME_FPU: u64 = 0;
const FRAME_REGISTERS: u64 = 512;
const FRAME_MASK: u64 = FRAME_REGISTERS + 8 * CONTEXT_WORDS as u64;
const FRAME_SIGINFO: u64 = FRAME_MASK + 8;
const FRAME_SIZE: u64 = FRAME_SIGINFO + 128;

#[repr(C, align(16))]
struct FxArea([u8; 512]);

/// The MXCSR bits this CPU supports, from MXCSR_MASK in an `fxsave`
/// image (bytes 28..32), read once. A CPU that leaves it zero predates
/// DAZ and supports 0xFFBF (Intel SDM, "Guidelines for Writing to the
/// MXCSR Register").
fn mxcsr_mask() -> u32 {
    use core::sync::atomic::{AtomicU32, Ordering};
    static MASK: AtomicU32 = AtomicU32::new(0);
    let cached = MASK.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let mut area = FxArea([0; 512]);
    // Safety: a 16-byte aligned, 512-byte buffer, and SSE is on.
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) area.0.as_mut_ptr(), options(nostack)) };
    let mask = match u32::from_le_bytes(area.0[28..32].try_into().unwrap()) {
        0 => 0xFFBF,
        mask => mask,
    };
    MASK.store(mask, Ordering::Relaxed);
    mask
}

/// Act on the running thread's pending signals, about to return to ring 3
/// with `context`: the default action ends or stops the process, an
/// ignored signal goes, and for one with a handler, a frame saving
/// `context` is pushed on the user stack and `context` changed to start
/// the handler, which returns through `rt_sigreturn`. True if `context`
/// changed (a handler is to run).
fn deliver_pending(context: &mut UserContext) -> bool {
    loop {
        let next = scheduler::with_signals(|signals| {
            let sig = signals.next_deliverable()?;
            signals.pending &= !signal::bit(sig);
            Some((sig, signals.actions[sig as usize - 1]))
        });
        let Some((sig, action)) = next else {
            // Nothing to run a handler for: a `sigsuspend` mask goes now.
            scheduler::with_signals(|signals| {
                if let Some(mask) = signals.saved_mask.take() {
                    signals.blocked = mask;
                }
            });
            return false;
        };
        match action.handler {
            SIG_IGN => continue,
            SIG_DFL => match signal::default_action(sig) {
                signal::DefaultAction::Terminate => scheduler::exit_with_status(sig as u32),
                signal::DefaultAction::Stop => stop(sig),
                signal::DefaultAction::Ignore => continue,
            },
            handler => {
                if action.flags & SA_RESTORER == 0 || !user_address(handler) || !user_address(action.restorer) {
                    // No way back from the handler, or nowhere to go: fatal.
                    scheduler::exit_with_status(sig as u32);
                }
                let old_mask = scheduler::with_signals(|signals| {
                    // The mask the handler's return restores: the one from
                    // before `sigsuspend`, if this ends one.
                    let old = signals.saved_mask.take().unwrap_or(signals.blocked);
                    signals.blocked |= action.mask;
                    if action.flags & SA_NODEFER == 0 {
                        signals.blocked |= signal::bit(sig);
                    }
                    if action.flags & SA_RESETHAND != 0 {
                        signals.actions[sig as usize - 1] = SigAction::default();
                    }
                    old
                });

                // Below the red zone, the 128 bytes under RSP that code may
                // use without moving RSP: a handler interrupting it mid-way
                // mustn't land on them.
                let base = (context.rsp.wrapping_sub(128 + FRAME_SIZE)) & !15;
                let return_slot = base.wrapping_sub(8);
                if !user_address(base) || !user_range_ok(return_slot, (FRAME_SIZE + 8) as usize, true) {
                    scheduler::exit_with_status(signal::SIGSEGV as u32);
                }
                let mut fpu = FxArea([0; 512]);
                unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fpu.0.as_mut_ptr(), options(nostack)) };
                let mut saved = [0u8; 8 * CONTEXT_WORDS];
                for (i, word) in context.to_words().iter().enumerate() {
                    saved[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
                }
                let mut siginfo = [0u8; 128];
                siginfo[0..4].copy_from_slice(&(sig as i32).to_le_bytes());
                siginfo[8..12].copy_from_slice(&0x80i32.to_le_bytes()); // si_code: SI_KERNEL

                copy_to_user(base + FRAME_FPU, &fpu.0);
                copy_to_user(base + FRAME_REGISTERS, &saved);
                copy_to_user(base + FRAME_MASK, &old_mask.to_le_bytes());
                copy_to_user(base + FRAME_SIGINFO, &siginfo);
                copy_to_user(return_slot, &action.restorer.to_le_bytes());

                context.registers[REG_RDI] = sig as u64;
                context.registers[REG_RSI] = base + FRAME_SIGINFO;
                context.registers[REG_RDX] = base + FRAME_REGISTERS;
                context.registers[REG_RAX] = 0;
                context.rip = handler;
                context.rsp = return_slot;
                // The direction flag must be clear on entry to a function.
                context.rflags &= !RFlags::DIRECTION_FLAG.bits();
                return true;
            }
        }
    }
}

/// On the way back to ring 3 from a syscall: act on any pending signal
/// (`deliver_pending`). `result` is the syscall's return value, which a
/// handler's frame preserves. Returns what RAX should hold.
pub fn deliver_signals(frame: &mut SyscallFrame, result: u64) -> u64 {
    if scheduler::current_zapped() {
        scheduler::exit_thread(None);
    }
    wait_while_stopped();
    let mut context = UserContext::from_syscall(frame, result);
    if !deliver_pending(&mut context) {
        return result;
    }
    context.to_syscall(frame);
    context.registers[REG_RAX]
}

/// From the timer interrupt, when it interrupted ring 3: a program busy in
/// a loop with no syscalls still has to act on its signals. Ending or
/// stopping it happens here (stopping sleeps right here in the interrupt,
/// like being preempted, until it's continued); a handler starts when the
/// interrupt returns, with everything the program had in its registers
/// saved for `rt_sigreturn` to put back.
pub fn signals_at_interrupt(frame: &mut TrapFrame) {
    if scheduler::current_zapped() {
        scheduler::exit_thread(None);
    }
    wait_while_stopped();
    let mut context = UserContext::from_trap(frame);
    if deliver_pending(&mut context) {
        context.to_trap(frame);
    }
}

/// rt_sigreturn(): undo `deliver_pending` once the handler returns,
/// restoring the context, SSE state and signal mask it saved, then return
/// to that context. That's done with `iretq`, which restores every
/// register (`sysret` would lose RCX and R11, which the interrupted code
/// may have been using if the signal came at a timer interrupt). Any
/// signal the restored mask lets through is delivered first.
pub fn sigreturn(frame: &mut SyscallFrame) -> ! {
    // The restorer was "returned to", popping its address: the frame base
    // is right at the stack pointer now.
    let base = frame.user_rsp;
    if !user_range_ok(base, FRAME_SIZE as usize, false) {
        scheduler::exit_with_status(signal::SIGSEGV as u32);
    }
    let mut fpu = FxArea([0; 512]);
    copy_from_user(base + FRAME_FPU, &mut fpu.0);
    // MXCSR's reserved bits must be zero, or fxrstor faults in ring 0.
    // Which bits are reserved depends on the CPU (DAZ, bit 6, only exists
    // on some), so mask with what this one reports, as Linux does.
    let mxcsr = u32::from_le_bytes(fpu.0[24..28].try_into().unwrap()) & mxcsr_mask();
    fpu.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    let mut saved = [0u8; 8 * CONTEXT_WORDS];
    copy_from_user(base + FRAME_REGISTERS, &mut saved);
    let mut mask = [0u8; 8];
    copy_from_user(base + FRAME_MASK, &mut mask);

    let mut words = [0u64; CONTEXT_WORDS];
    for (i, word) in words.iter_mut().enumerate() {
        *word = u64::from_le_bytes(saved[i * 8..i * 8 + 8].try_into().unwrap());
    }
    let mut context = UserContext::from_words(&words);
    // The frame is the program's to change: only what's safe goes back.
    if !user_address(context.rip) || !user_address(context.rsp) {
        scheduler::exit_with_status(signal::SIGSEGV as u32);
    }
    context.rflags = (context.rflags & USER_RFLAGS) | RFlags::INTERRUPT_FLAG.bits() | 0x2;
    let unblockable = signal::bit(signal::SIGKILL) | signal::bit(signal::SIGSTOP);
    scheduler::with_signals(|signals| signals.blocked = u64::from_le_bytes(mask) & !unblockable);
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fpu.0.as_ptr(), options(nostack)) };

    if scheduler::current_zapped() {
        scheduler::exit_thread(None);
    }
    wait_while_stopped();
    deliver_pending(&mut context);
    crate::linux::return_to_user_context(&context.to_words())
}

// ------------------------------------------------------------------
// Process groups and sessions
// ------------------------------------------------------------------

/// How a process is using the terminal, for `terminal_access`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TerminalUse {
    Read,
    Write,
    /// Changing its settings: termios, the foreground group, a flush.
    Configure,
}

/// Job control at the terminal: may the running process `kind` it now?
///
/// The foreground group always may. A background group reading is sent
/// SIGTTIN; one changing settings, or writing while TOSTOP is set, is sent
/// SIGTTOU. The signal goes to its whole group, the process stops here
/// with it, and once continued (`fg`) asks again. If the process handles
/// the signal instead, the call fails with EINTR.
///
/// When stopping isn't possible, as on Linux: a read gets EIO if SIGTTIN
/// is ignored or blocked, while a write or change just goes ahead if
/// SIGTTOU is; and in an orphaned group, where nobody could continue it,
/// it's EIO.
pub fn terminal_access(kind: TerminalUse) -> Result<(), i64> {
    loop {
        let foreground = crate::tty::foreground_group();
        let group = scheduler::pgid_of(0).unwrap_or(0);
        if foreground == 0 || group == foreground {
            return Ok(());
        }
        let sig = match kind {
            TerminalUse::Read => signal::SIGTTIN,
            TerminalUse::Write if crate::tty::get_termios().lflag & crate::tty::TOSTOP == 0 => return Ok(()),
            TerminalUse::Write | TerminalUse::Configure => signal::SIGTTOU,
        };
        let refused = scheduler::with_signals(|signals| {
            signals.actions[sig as usize - 1].handler == SIG_IGN || signals.blocked & signal::bit(sig) != 0
        });
        if refused {
            return if kind == TerminalUse::Read { Err(crate::file::EIO) } else { Ok(()) };
        }
        if scheduler::current_group_orphaned() {
            return Err(crate::file::EIO);
        }
        scheduler::signal_group(group, sig);
        // Stops here until continued, unless the signal is handled.
        if interrupted() {
            return Err(EINTR);
        }
    }
}

pub fn setpgid(pid: u64, pgid: u64) -> i64 {
    match scheduler::set_pgid(pid, pgid) {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

pub fn getpgid(pid: u64) -> i64 {
    scheduler::pgid_of(pid).map_or(-ESRCH, |pgid| pgid as i64)
}

// ------------------------------------------------------------------
// Descriptors: pipe, dup, poll
// ------------------------------------------------------------------

/// pipe2(fds, flags) (and pipe(fds), with no flags).
pub fn pipe(fds_ptr: u64, flags: u64) -> i64 {
    if !user_range_ok(fds_ptr, 8, true) {
        return -EFAULT;
    }
    let fds = kernel(|| {
        let (read_end, write_end) = file::pipe(flags);
        let cloexec = flags & file::O_CLOEXEC != 0;
        let read_fd = scheduler::fd_install(read_end, cloexec, 0).ok_or(file::EMFILE)?;
        match scheduler::fd_install(write_end, cloexec, 0) {
            Some(write_fd) => Ok(((write_fd as i64) << 32) | read_fd as i64),
            None => {
                drop(scheduler::fd_take(read_fd));
                Err(file::EMFILE)
            }
        }
    });
    if fds < 0 {
        return fds;
    }
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&((fds & 0xFFFF_FFFF) as i32).to_le_bytes());
    out[4..8].copy_from_slice(&((fds >> 32) as i32).to_le_bytes());
    copy_to_user(fds_ptr, &out);
    0
}

/// dup(fd), and fcntl's F_DUPFD / F_DUPFD_CLOEXEC (lowest free at or above
/// `min`).
pub fn dup(fd: u64, min: u64, cloexec: bool) -> i64 {
    kernel(|| {
        let handle = scheduler::fd_get(fd).ok_or(EBADF)?;
        scheduler::fd_install(handle, cloexec, min).map(|new| new as i64).ok_or(file::EMFILE)
    })
}

/// dup2(old, new) / dup3(old, new, flags): make `new` refer to what `old`
/// does, closing whatever `new` was first.
pub fn dup2(old: u64, new: u64, flags: u64, is_dup3: bool) -> i64 {
    if is_dup3 && old == new {
        return -EINVAL;
    }
    kernel(|| {
        let handle = scheduler::fd_get(old).ok_or(EBADF)?;
        if old == new {
            return Ok(new as i64);
        }
        let previous = scheduler::fd_set(new, handle, flags & file::O_CLOEXEC != 0).map_err(|_| EBADF)?;
        drop(previous); // closes it, if that was its last descriptor
        Ok(new as i64)
    })
}

const POLLIN: u16 = 0x1;
const POLLPRI: u16 = 0x2;
const POLLOUT: u16 = 0x4;
const POLLERR: u16 = 0x8;
const POLLHUP: u16 = 0x10;
const POLLNVAL: u16 = 0x20;

/// The most descriptors one poll can watch: more than a process can have
/// open (`scheduler::MAX_OPEN_FILES`), so only repeats can reach it.
const MAX_POLL: usize = 64;

/// The wait under poll, ppoll, select and pselect6. `entries` holds
/// `struct pollfd`s (fd, events, revents: 8 bytes each), already copied
/// in. Fills in each one's revents until `ready` counts something, the
/// deadline (nanoseconds since boot) passes, or a signal interrupts
/// (EINTR). `ready(events, revents)` says what one entry counts for.
fn poll_wait(entries: &mut [u8], deadline: Option<u64>, ready: impl Fn(u16, u16) -> i64) -> i64 {
    // Watch every pipe and the terminal named, each once. Kept on the
    // stack: the heap isn't mapped under the program's page table. One
    // more than a wait can watch means "too many" (see `Wait`).
    let mut channels = [0 as scheduler::Channel; scheduler::MAX_WAIT_CHANNELS + 1];
    let mut watched = 0;
    with_kernel_page_table(|| {
        for entry in entries.chunks_exact(8) {
            let fd = i32::from_le_bytes(entry[0..4].try_into().unwrap());
            let Some(channel) = (fd >= 0).then(|| file::wait_channel(fd as u64)).flatten() else { continue };
            if !channels[..watched].contains(&channel) && watched < channels.len() {
                channels[watched] = channel;
                watched += 1;
            }
        }
    });
    let wait = scheduler::Wait::new(&channels[..watched], deadline);

    loop {
        let mut count = 0;
        with_kernel_page_table(|| {
            for entry in entries.chunks_exact_mut(8) {
                let fd = i32::from_le_bytes(entry[0..4].try_into().unwrap());
                let events = u16::from_le_bytes(entry[4..6].try_into().unwrap());
                let mut revents = 0u16;
                if fd >= 0 {
                    match file::poll_status(fd as u64) {
                        Some((readable, writable, hung_up)) => {
                            if readable && events & POLLIN != 0 {
                                revents |= POLLIN;
                            }
                            if writable && events & POLLOUT != 0 {
                                revents |= POLLOUT;
                            }
                            if hung_up {
                                revents |= POLLHUP;
                            }
                        }
                        None => revents = POLLNVAL,
                    }
                }
                entry[6..8].copy_from_slice(&revents.to_le_bytes());
                count += ready(events, revents);
            }
        });
        if count > 0 || deadline.is_some_and(|d| crate::time::uptime_nanos() >= d) {
            return count;
        }
        if interrupted() {
            return -EINTR;
        }
        wait.sleep();
    }
}

/// A deadline `nanos` from now; saturating, so a timeout of centuries is
/// as good as forever rather than an overflow.
fn deadline_after(nanos: u64) -> u64 {
    crate::time::uptime_nanos().saturating_add(nanos)
}

/// poll(fds, nfds, timeout_ms): wait until one of the descriptors is
/// ready (readable, writable, or hung up), or the timeout passes (negative
/// means wait forever). Returns how many have something to report.
pub fn poll(fds_ptr: u64, count: u64, timeout_ms: i64) -> i64 {
    let deadline = (timeout_ms >= 0).then(|| deadline_after((timeout_ms as u64).saturating_mul(1_000_000)));
    poll_until(fds_ptr, count, deadline)
}

/// poll's body, with the timeout already a deadline (`None`: forever).
pub fn poll_until(fds_ptr: u64, count: u64, deadline: Option<u64>) -> i64 {
    if count as usize > MAX_POLL {
        return -EINVAL;
    }
    let count = count as usize;
    if count > 0 && !user_range_ok(fds_ptr, count * 8, true) {
        return -EFAULT;
    }
    let mut entries = [0u8; MAX_POLL * 8];
    let entries = &mut entries[..count * 8];
    copy_from_user(fds_ptr, entries);
    let ready = poll_wait(entries, deadline, |_, revents| (revents != 0) as i64);
    if ready >= 0 {
        copy_to_user(fds_ptr, entries);
    }
    ready
}

/// The most descriptors `select` looks at: FD_SETSIZE, the size of an
/// `fd_set`. Higher bits are never read, as Linux ignores bits past its
/// descriptor table.
const FD_SETSIZE: usize = 1024;

/// select(n, readfds, writefds, exceptfds, timeout), with the timeout
/// already a deadline: wait until a descriptor among the first `n` in the
/// sets is readable (or at its end), writable, or has an exceptional
/// condition, then leave in each set only the descriptors that are. Built
/// on `poll_wait`. Returns how many bits are left set, counting a
/// descriptor once per set it's in. EBADF if a set names a descriptor
/// that isn't open; EINVAL for a negative `n`.
pub fn select(n: u64, sets: [u64; 3], deadline: Option<u64>) -> i64 {
    // An `int`: only the low 32 bits count.
    let n = n as u32 as i32;
    if n < 0 {
        return -EINVAL;
    }
    let n = (n as usize).min(FD_SETSIZE);
    // Read whole 64-bit words, as the C library's fd_set is made of them.
    let bytes = n.div_ceil(64) * 8;
    let mut bits = [[0u8; FD_SETSIZE / 8]; 3];
    for (set, &ptr) in bits.iter_mut().zip(&sets) {
        if ptr == 0 {
            continue;
        }
        if !user_range_ok(ptr, bytes, true) {
            return -EFAULT;
        }
        copy_from_user(ptr, &mut set[..bytes]);
    }
    let is_set = |set: &[u8], fd: usize| fd < n && set[fd / 8] & (1 << (fd % 8)) != 0;

    // One pollfd per descriptor named in any set, its events saying which
    // sets: POLLIN for readfds, POLLOUT for writefds, POLLPRI for
    // exceptfds.
    let mut entries = [0u8; MAX_POLL * 8];
    let mut count = 0;
    for fd in 0..n {
        let mut events = 0u16;
        for (set, flag) in bits.iter().zip([POLLIN, POLLOUT, POLLPRI]) {
            if is_set(set, fd) {
                events |= flag;
            }
        }
        if events == 0 {
            continue;
        }
        if count == MAX_POLL {
            return -EBADF; // more than can be open: some aren't
        }
        entries[count * 8..count * 8 + 4].copy_from_slice(&(fd as i32).to_le_bytes());
        entries[count * 8 + 4..count * 8 + 6].copy_from_slice(&events.to_le_bytes());
        count += 1;
    }
    let entries = &mut entries[..count * 8];

    // What a descriptor counts for in each set, as Linux's select sees
    // poll's results: readable includes hung up and error (a read then
    // returns at once), writable includes error, exceptional is POLLPRI.
    let in_read = |revents: u16| revents & (POLLIN | POLLHUP | POLLERR) != 0;
    let in_write = |revents: u16| revents & (POLLOUT | POLLERR) != 0;
    let in_except = |revents: u16| revents & POLLPRI != 0;
    let ready = poll_wait(entries, deadline, |events, revents| {
        if revents & POLLNVAL != 0 {
            return 1; // stop waiting: it's EBADF
        }
        (events & POLLIN != 0 && in_read(revents)) as i64
            + (events & POLLOUT != 0 && in_write(revents)) as i64
            + (events & POLLPRI != 0 && in_except(revents)) as i64
    });
    if ready < 0 {
        return ready; // EINTR: the sets are left as they were
    }

    let mut result = [[0u8; FD_SETSIZE / 8]; 3];
    for entry in entries.chunks_exact(8) {
        let fd = i32::from_le_bytes(entry[0..4].try_into().unwrap()) as usize;
        let events = u16::from_le_bytes(entry[4..6].try_into().unwrap());
        let revents = u16::from_le_bytes(entry[6..8].try_into().unwrap());
        if revents & POLLNVAL != 0 {
            return -EBADF;
        }
        let found = [
            events & POLLIN != 0 && in_read(revents),
            events & POLLOUT != 0 && in_write(revents),
            events & POLLPRI != 0 && in_except(revents),
        ];
        for (set, found) in result.iter_mut().zip(found) {
            if found {
                set[fd / 8] |= 1 << (fd % 8);
            }
        }
    }
    for (set, &ptr) in result.iter().zip(&sets) {
        if ptr != 0 {
            copy_to_user(ptr, &set[..bytes]);
        }
    }
    ready
}

/// The signal mask ppoll and pselect6 wait under: install the `size`-byte
/// mask at `mask_ptr` (nothing if it's NULL), keeping the old one in
/// `saved_mask` as `sigsuspend` does. True if a mask went in, which
/// `end_wait_mask` then takes out again.
pub fn begin_wait_mask(mask_ptr: u64, size: u64) -> Result<bool, i64> {
    if mask_ptr == 0 {
        return Ok(false);
    }
    if size != 8 {
        return Err(EINVAL);
    }
    if !user_range_ok(mask_ptr, 8, false) {
        return Err(crate::linux::EFAULT);
    }
    let mut raw = [0u8; 8];
    copy_from_user(mask_ptr, &mut raw);
    let unblockable = signal::bit(signal::SIGKILL) | signal::bit(signal::SIGSTOP);
    let mask = u64::from_le_bytes(raw) & !unblockable;
    scheduler::with_signals(|signals| {
        signals.saved_mask = Some(signals.blocked);
        signals.blocked = mask;
    });
    Ok(true)
}

/// After the wait `begin_wait_mask` set up, which returned `result`: the
/// old mask goes back now, unless a signal interrupted it (EINTR). Then
/// the signal is delivered under the wait's mask first, and the old one
/// comes back with it (`deliver_pending`), so a signal the wait's mask
/// let through runs its handler even if the old mask blocks it, as on
/// Linux.
pub fn end_wait_mask(installed: bool, result: i64) {
    if installed && result != -EINTR {
        scheduler::with_signals(|signals| {
            if let Some(mask) = signals.saved_mask.take() {
                signals.blocked = mask;
            }
        });
    }
}
