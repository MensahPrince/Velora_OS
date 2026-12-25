// ============================================================
// process.rs
// The Linux syscalls that create, replace, wait for and signal processes
// (fork/vfork/clone, execve, wait4, kill, sigaction, sigprocmask,
// sigreturn, process groups), plus the descriptor plumbing a shell needs
// to connect them (pipe, dup, poll). src/personality/linux/mod.rs dispatches to these.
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

use crate::error::Error;
use crate::personality::linux::errno::{E2BIG, EAGAIN, EBADF, ECHILD, EFAULT, EINTR, EINVAL, EIO, ELOOP, EMFILE, ENAMETOOLONG, ENOENT, ENOEXEC, ENOMEM, EPERM, ERESTARTSYS, ESRCH};
use crate::cred;
use crate::file;
use crate::interrupts::TrapFrame;
use crate::entry::SyscallFrame;
use crate::memory::MMAP_BASE;
use crate::personality::{self, Personality};
use crate::personality::linux::kernel;
use crate::memory;
use crate::scheduler::{self, with_kernel_page_table, UserMemory, WaitResult, FORK_FRAME_WORDS};
use crate::signal::{self, SigAction, SA_NODEFER, SA_RESETHAND, SA_RESTORER, SIG_DFL, SIG_IGN};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::string::String;
use alloc::vec::Vec;
use x86_64::registers::rflags::RFlags;

/// The low byte of `clone`'s flags: the child's exit signal.
const CSIGNAL: u64 = 0xff;
const CLONE_VM: u64 = 0x100;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_VFORK: u64 = 0x4000;
/// What `vfork` is as a `clone`.
pub const VFORK: u64 = CLONE_VM | CLONE_VFORK | signal::SIGCHLD as u64;
const CLONE_PARENT: u64 = 0x8000;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x1000000;
const WNOHANG: u64 = 1;
const WUNTRACED: u64 = 2;
const WCONTINUED: u64 = 8;
/// Ask for clone children only (exit signal other than SIGCHLD).
const WCLONE: u64 = 0x8000_0000;
/// Ask for every child, clone children or not.
const WALL: u64 = 0x4000_0000;
/// Not a thread's siblings' children too: here no thread has its own
/// children apart from its process's, so it changes nothing.
const WNOTHREAD: u64 = 0x2000_0000;

// ------------------------------------------------------------------
// fork, execve, exit, wait4
// ------------------------------------------------------------------

/// fork(), vfork() and clone(): a new process that's a copy of this one,
/// returning the child's pid here and 0 in the child.
///
/// With CLONE_VM the child runs in the parent's memory itself rather than
/// a copy, until it calls `execve` or ends; with CLONE_VFORK the parent
/// waits for that. `vfork`, and what `posix_spawn` uses, is both: the child
/// may be on the parent's own stack, and tells it things by writing to its
/// variables. `clone` with CLONE_THREAD makes a thread instead
/// (`new_thread`).
///
/// clone's flags, as Linux's `copy_process` checks them: CLONE_THREAD
/// needs CLONE_SIGHAND, and CLONE_SIGHAND needs CLONE_VM. The low byte is
/// the signal the parent gets when the child ends (`fork` and `vfork`
/// pass SIGCHLD), at most 64. Without CLONE_VM, CLONE_PARENT_SETTID writes
/// the child's pid in the caller's memory, CLONE_CHILD_SETTID in the
/// child's, and CLONE_CHILD_CLEARTID has the child clear its word when it
/// exits, as for a thread. CLONE_PARENT makes the child the caller's
/// sibling. Flags for what Velora doesn't have (namespaces, ptrace,
/// pidfds) are accepted and do nothing.
pub fn fork(frame: &SyscallFrame, flags: u64, child_stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
    // clone's flags are an unsigned long, but Linux reads only the low 32
    // bits of them.
    let flags = flags & 0xffff_ffff;
    if flags & CLONE_THREAD != 0 && flags & CLONE_SIGHAND == 0 {
        return -EINVAL;
    }
    if flags & CLONE_SIGHAND != 0 && flags & CLONE_VM == 0 {
        return -EINVAL;
    }
    if flags & CSIGNAL > signal::NSIG as u64 {
        return -EINVAL;
    }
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
    let options = scheduler::ForkChild {
        exit_signal: (flags & CSIGNAL) as u8,
        same_parent: flags & CLONE_PARENT != 0,
        clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 { child_tid } else { 0 },
        set_child_tid: if flags & CLONE_CHILD_SETTID != 0 { child_tid } else { 0 },
    };

    let shares = flags & CLONE_VM != 0;
    let make = || kernel(|| {
        let physical_memory_offset = memory::physical_memory_offset();
        let (child_table, mut child_mapper) = if shares {
            (parent_table, unsafe { memory::mapper_for(parent_table, physical_memory_offset) })
        } else {
            // Its other threads mustn't change what's being copied meanwhile.
            // (With none, interrupts can come: it takes a while.)
            let copy = || memory::fork_address_space(parent_table);
            let copied = if scheduler::has_sibling_threads() {
                x86_64::instructions::interrupts::without_interrupts(copy)
            } else {
                copy()
            };
            copied.ok_or(ENOMEM)?
        };
        let mut kernel_mapper = unsafe { memory::mapper_for(scheduler::kernel_page_table(), physical_memory_offset) };
        let tls = (flags & CLONE_SETTLS != 0).then_some(tls);
        match scheduler::fork_current(
            registers,
            child_table,
            tls,
            options,
            flags & CLONE_VFORK != 0,
            &mut kernel_mapper,
            &mut child_mapper,
            &mut memory::GlobalFrameAllocator,
        ) {
            Some(pid) => Ok(pid as i64),
            None if shares => Err(EAGAIN),
            None => {
                unsafe {
                    memory::free_address_space(child_table, physical_memory_offset, 0..0, &mut memory::GlobalFrameAllocator)
                };
                Err(EAGAIN)
            }
        }
    });
    let tell = |child: i64| {
        if child > 0 && flags & CLONE_PARENT_SETTID != 0 && user_range_ok(parent_tid, 4, true) {
            copy_to_user(parent_tid, &(child as u32).to_le_bytes());
        }
        child
    };
    let child = if shares {
        // Written before the child can run and read it.
        x86_64::instructions::interrupts::without_interrupts(|| tell(make()))
    } else {
        // In the caller's memory only: the child's copy was made before.
        tell(make())
    };
    if child > 0 && flags & CLONE_VFORK != 0 {
        wait_for_vfork(child as u64);
    }
    child
}

/// Wait until the child `pid` made by `vfork` has called `execve` or ended.
/// Only a signal that ends this process cuts it short, as Linux's
/// `wait_for_vfork_done`; others are for after.
fn wait_for_vfork(pid: scheduler::Pid) {
    let ending = || {
        scheduler::current_zapped()
            || scheduler::with_signals(|signals| {
                (1..=signal::NSIG as u8).any(|sig| {
                    let waiting = signals.pending & signal::bit(sig) != 0 && signals.blocked & signal::bit(sig) == 0;
                    waiting
                        && signals.actions[sig as usize - 1].handler == SIG_DFL
                        && signal::default_action(sig) == signal::DefaultAction::Terminate
                })
            })
    };
    let wait = scheduler::Wait::new(&[scheduler::exit_channel(pid)], None);
    while scheduler::vfork_child_busy(pid) && !ending() {
        wait.sleep();
    }
}

/// `clone` with CLONE_THREAD (`pthread_create`): a new thread of this
/// process, starting on `child_stack` with this thread's registers and 0
/// in RAX, or on the caller's own stack if that's 0, as Linux allows (the
/// thread had better not touch it). `fork` has checked CLONE_SIGHAND and
/// CLONE_VM come with it. The new
/// thread's id is written to `parent_tid` (CLONE_PARENT_SETTID) and
/// `child_tid` (CLONE_CHILD_SETTID) before it can run, and `child_tid` is
/// cleared and woken when it exits (CLONE_CHILD_CLEARTID).
fn new_thread(frame: &SyscallFrame, flags: u64, child_stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64 {
    let mut registers = frame.to_words();
    registers[SyscallFrame::RAX] = 0;
    registers[SyscallFrame::R11] |= RFlags::INTERRUPT_FLAG.bits();
    if child_stack != 0 {
        registers[SyscallFrame::USER_RSP] = child_stack;
    }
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
            let new = scheduler::NewThread {
                frame: registers,
                fs_base: tls,
                gs_base: None,
                clear_child_tid: clear,
                clean_fpu: false,
                suspended: false,
                waitable: None,
            };
            scheduler::spawn_thread(new, &mut kernel_mapper, &mut mapper, &mut memory::GlobalFrameAllocator)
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

/// The longest argument or environment string `execve` takes, its NUL
/// included: Linux's MAX_ARG_STRLEN (32 pages).
const MAX_ARG_STRLEN: usize = 32 * 4096;
/// Room for the arguments, the environment and their pointers together:
/// a quarter of the stack limit, as Linux's `bprm_stack_limits` gives with
/// an 8 MiB stack (2 MiB). Over it, `execve` is E2BIG, with the old
/// program still running.
const ARG_SPACE: usize = (crate::elf::STACK_LIMIT / 4) as usize;
/// The longest path `execve` takes, its NUL included (PATH_MAX).
const PATH_MAX: usize = 4096;

/// Copy a NUL-terminated string from the program onto the end of `out`
/// (a new entry, so whatever is copied is freed with the list, under the
/// kernel's page table, even on failure). EFAULT if it isn't all mapped;
/// `too_long` once it's `max` bytes or more with its NUL.
fn copy_user_string(ptr: u64, max: usize, too_long: Error, out: &mut Vec<Vec<u8>>) -> Result<usize, Error> {
    with_kernel_page_table(|| out.push(Vec::new()));
    let mut chunk = [0u8; 512];
    let mut len = 0usize;
    loop {
        let addr = ptr.checked_add(len as u64).ok_or(EFAULT)?;
        let n = ((4096 - addr % 4096) as usize).min(chunk.len());
        if !user_range_ok(addr, n, false) {
            return Err(EFAULT);
        }
        copy_from_user(addr, &mut chunk[..n]);
        let nul = chunk[..n].iter().position(|&b| b == 0);
        let take = nul.unwrap_or(n);
        if len + take + 1 > max {
            return Err(too_long);
        }
        with_kernel_page_table(|| out.last_mut().unwrap().extend_from_slice(&chunk[..take]));
        len += take;
        if nul.is_some() {
            return Ok(len);
        }
    }
}

/// Copy a NULL-terminated array of string pointers (argv or envp) in from
/// the program, onto the kernel heap, adding the bytes it takes (strings,
/// their NULs) to `total`. E2BIG once that's past ARG_SPACE, or a string
/// is longer than MAX_ARG_STRLEN; EFAULT for a bad pointer.
fn copy_string_array(array: u64, out: &mut Vec<Vec<u8>>, total: &mut usize) -> Result<(), Error> {
    if array == 0 {
        return Ok(()); // Linux accepts NULL as an empty list
    }
    for i in 0u64.. {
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
        // Each pointer takes room on the new stack too.
        *total += 8 + copy_user_string(pointer, MAX_ARG_STRLEN, E2BIG, out)? + 1;
        if *total > ARG_SPACE {
            return Err(E2BIG);
        }
    }
    unreachable!()
}

/// execve(path, argv, envp): replace this process's program with the one
/// at `path`. Descriptors stay open (except close-on-exec ones), as do the
/// pid, parent, directory and ignored signals. Doesn't return on success:
/// the syscall "returns" into the new program's entry point.
pub fn execve(frame: &mut SyscallFrame, path_ptr: u64, argv_ptr: u64, envp_ptr: u64) -> i64 {
    // The path, then the arguments and environment, all on the kernel
    // heap (freed under its page table, below).
    let mut path: Vec<Vec<u8>> = Vec::new();
    let mut argv: Vec<Vec<u8>> = Vec::new();
    let mut envp: Vec<Vec<u8>> = Vec::new();
    let mut total = 0;
    let copied = copy_user_string(path_ptr, PATH_MAX, ENAMETOOLONG, &mut path)
        .and_then(|len| {
            total = len + 1; // the path goes on the new stack too (AT_EXECFN)
            copy_string_array(argv_ptr, &mut argv, &mut total)
        })
        .and_then(|_| copy_string_array(envp_ptr, &mut envp, &mut total))
        // With no arguments the pointer for argv[0] still takes room.
        .and_then(|_| if argv.is_empty() && total + 8 > ARG_SPACE { Err(E2BIG) } else { Ok(()) });

    let loaded = with_kernel_page_table(|| -> Result<_, Error> {
        copied?;
        let path = core::str::from_utf8(&path[0]).map_err(|_| ENOENT)?;
        if path.is_empty() {
            return Err(ENOENT);
        }
        // No arguments at all: Linux gives the program "" as argv[0], so
        // argc is never 0.
        if argv.is_empty() {
            argv.push(Vec::new());
        }
        let loaded = load_program(path, &mut argv, &envp)?;
        let args: Vec<&[u8]> = argv.iter().map(|a| a.as_slice()).collect();
        Ok((loaded, scheduler::Identity::new(path.as_bytes(), &args)))
    });
    // The lists are on the kernel heap: free them under its page table.
    with_kernel_page_table(move || drop((path, argv, envp)));
    let ((program, personality, credentials, exe), identity) = match loaded {
        Ok(loaded) => loaded,
        Err(errno) => return -errno,
    };
    let new_table = program.page_table;
    let regions = program.regions;

    // The other threads go first (as Linux's execve does): they run in the
    // address space about to be freed. Wait until they're gone entirely,
    // freed too, not just told. Only one thread wins: one already told to
    // go, by another thread's execve or exit_group, goes instead, and the
    // process ends or runs the other program as that thread decided.
    let lost = |new_table, regions: Option<crate::regions::Regions>| -> ! {
        let stack = scheduler::current_kernel_stack();
        with_kernel_page_table(move || {
            drop(regions);
            unsafe { memory::free_address_space(new_table, memory::physical_memory_offset(), stack, &mut memory::GlobalFrameAllocator) }
        });
        scheduler::exit_thread(None)
    };
    if scheduler::sibling_threads_remain() {
        if !scheduler::zap_siblings(None, true) {
            lost(new_table, regions);
        }
        while scheduler::sibling_threads_remain() {
            if scheduler::current_zapped() {
                lost(new_table, regions); // a fatal signal ended the process meanwhile
            }
            let wait = scheduler::Wait::new(&[], Some(crate::time::uptime_nanos() + 1_000_000));
            wait.sleep();
        }
    }

    // Past the point of no return: the old program is gone from here on.
    with_kernel_page_table(|| file::closed(&scheduler::fd_take_cloexec()));
    let memory = UserMemory { brk_start: program.brk_start, brk: program.brk_start, mmap_base: MMAP_BASE };
    let old_table = scheduler::replace_current_image(new_table, personality, memory, program.gs_base);
    scheduler::set_current_identity(identity);
    with_kernel_page_table(move || {
        scheduler::set_exe_of(scheduler::current_pid(), exe);
        scheduler::set_regions_of(scheduler::current_pid(), regions);
    });
    scheduler::set_current_credentials(credentials);
    // A program running as someone else isn't its starter's to look into.
    scheduler::set_dumpable(!credentials.gained());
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
    frame.rcx = program.entry.as_u64();
    frame.user_rsp = program.stack_top.as_u64();
    frame.r11 = RFlags::INTERRUPT_FLAG.bits() | 0x2;
    0
}

/// How many times a `#!` script's interpreter may itself be a script
/// before `execve` gives up with ELOOP: Linux's `exec_binprm` allows 5.
const MAX_SCRIPT_DEPTH: usize = 5;
/// How much of a script's first line Linux reads (BINPRM_BUF_SIZE).
const SCRIPT_LINE: usize = 256;

/// Open the file `path` names for `execve`, through the page cache (it's
/// read a page at a time as it's loaded, never whole: see
/// `elf::ElfFile`): ENOENT if it isn't there, EACCES if it isn't a file or
/// can't be run by this user, as Linux's `do_open_execat`.
pub(crate) fn open_executable(path: &str) -> Result<(crate::elf::ElfFile<'static>, crate::ext2::Inode, String), Error> {
    let (file, inode, path) = file::open_program(path)?;
    Ok((crate::elf::ElfFile::new(crate::elf::Source::File(file)), inode, path))
}

/// A script's `#!` line, as Linux's `load_script` reads it from the
/// script's first SCRIPT_LINE bytes: the interpreter's path, and the
/// optional argument (everything after the path and the spaces or tabs
/// after it, trailing ones trimmed). ENOEXEC if there's no interpreter
/// named, or no newline and the name runs to the end of what's read (it
/// may be cut short).
fn parse_shebang(data: &[u8]) -> Result<(&[u8], Option<&[u8]>), Error> {
    // What's read, zero-padded as Linux's buffer is for a shorter file.
    let mut buf = [0u8; SCRIPT_LINE];
    let n = data.len().min(SCRIPT_LINE);
    buf[..n].copy_from_slice(&data[..n]);
    let spacetab = |b: u8| b == b' ' || b == b'\t';
    let terminator = |b: u8| spacetab(b) || b == 0;
    // The line ends at its newline; failing one, at the last byte read,
    // as long as the interpreter's name ends before then.
    let end = match buf.iter().position(|&b| b == b'\n') {
        Some(newline) => newline,
        None => {
            let name = (2..SCRIPT_LINE - 1).find(|&i| !spacetab(buf[i])).ok_or(ENOEXEC)?;
            (name..SCRIPT_LINE - 1).find(|&i| terminator(buf[i])).ok_or(ENOEXEC)?;
            SCRIPT_LINE - 1
        }
    };
    let mut end = end.max(2);
    while end > 2 && spacetab(buf[end - 1]) {
        end -= 1;
    }
    let name = (2..end).find(|&i| !spacetab(buf[i])).ok_or(ENOEXEC)?;
    let separator = (name..end).find(|&i| terminator(buf[i]));
    let argument = match separator {
        Some(at) if buf[at] != 0 => (at..end).find(|&i| !spacetab(buf[i])).map(|from| from..end),
        _ => None,
    };
    let name_end = separator.unwrap_or(end);
    // Both stop at a NUL, as C strings do.
    let c_string = |range: core::ops::Range<usize>| {
        let bytes = &data[range];
        &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())]
    };
    Ok((c_string(name..name_end), argument.map(c_string).filter(|a| !a.is_empty())))
}

/// Read and load the program at `path` into a new address space, for
/// `execve`. A script starting with `#!` runs its interpreter instead,
/// with the script's path added to the arguments, and so on if the
/// interpreter is a script too, MAX_SCRIPT_DEPTH times at most (then
/// ELOOP). Returns what was loaded, which system the program is for, who
/// it runs as, and which file it is.
fn load_program(
    path: &str,
    argv: &mut Vec<Vec<u8>>,
    envp: &[Vec<u8>],
) -> Result<(crate::elf::LoadedProgram, &'static Personality, cred::Credentials, String), Error> {
    let (mut elf, mut inode, mut exe) = open_executable(path)?;
    let mut depth = 0;
    while elf.starts_with(b"#!") {
        if depth == MAX_SCRIPT_DEPTH {
            return Err(ELOOP);
        }
        depth += 1;
        let line = elf.first_bytes(SCRIPT_LINE);
        let (interpreter, argument) = parse_shebang(&line)?;
        let interpreter = core::str::from_utf8(interpreter).map_err(|_| ENOENT)?;
        // argv becomes: interpreter [argument] script-path original-argv[1..]
        let script = if depth == 1 { path.as_bytes().to_vec() } else { argv[0].clone() };
        let mut new_argv = Vec::new();
        new_argv.push(interpreter.as_bytes().to_vec());
        if let Some(argument) = argument {
            new_argv.push(argument.to_vec());
        }
        new_argv.push(script);
        new_argv.extend(argv.drain(..).skip(1));
        *argv = new_argv;
        // A script's own set-user-ID bit means nothing: the interpreter's
        // is what counts.
        (elf, inode, exe) = open_executable(interpreter)?;
    }

    let personality = personality::of(elf.header()).ok_or(ENOEXEC)?;
    let argv_refs: Vec<&[u8]> = argv.iter().map(|a| a.as_slice()).collect();
    let envp_refs: Vec<&[u8]> = envp.iter().map(|e| e.as_slice()).collect();
    let credentials = cred::current().for_exec(&inode);
    let start = crate::elf::StartInfo { argv: &argv_refs, envp: &envp_refs, execfn: path.as_bytes(), credentials };
    let (mut mapper, loaded) = (personality.load)(&elf, &[], &start)?;
    if !scheduler::map_current_kernel_stack(&mut mapper, &mut memory::GlobalFrameAllocator) {
        let stack = scheduler::current_kernel_stack();
        unsafe {
            memory::free_address_space(loaded.page_table, memory::physical_memory_offset(), stack, &mut memory::GlobalFrameAllocator)
        };
        return Err(ENOMEM);
    }
    Ok((loaded, personality, credentials, exe))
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
    let info = signal::SigInfo::from_process(signal::SI_TKILL, scheduler::current_tgid(), cred::current().user.real);
    match scheduler::send_to_thread(tgid, tid, signal as u8, info) {
        scheduler::Sent { found: 0, .. } => -ESRCH,
        scheduler::Sent { allowed: 0, .. } => -EPERM,
        _ => 0,
    }
}

/// wait4(pid, status, options, rusage): wait for a child to exit (see
/// `scheduler::wait_child` for what `pid` selects), store its status, and
/// return its pid. With WNOHANG, returns 0 instead of waiting. With
/// WUNTRACED it also reports a child that stopped, and with WCONTINUED
/// one that was continued, as job control needs.
///
/// A child whose exit signal isn't SIGCHLD (a "clone child") is found only
/// with __WCLONE, which finds only those, or __WALL, which finds any.
/// Other option bits are EINVAL, as on Linux.
pub fn wait4(pid: u64, status_ptr: u64, options: u64, rusage: u64) -> i64 {
    // pid_t and int: only the low 32 bits count.
    let pid = pid as u32 as i32 as i64;
    let options = options & 0xffff_ffff;
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | WNOTHREAD | WCLONE | WALL) != 0 {
        return -EINVAL;
    }
    let which = if options & WALL != 0 {
        scheduler::WhichChildren::All
    } else if options & WCLONE != 0 {
        scheduler::WhichChildren::Clone
    } else {
        scheduler::WhichChildren::Ordinary
    };
    let mut wait: Option<scheduler::Wait> = None;
    loop {
        let found = match scheduler::wait_child(pid, which, options & WUNTRACED != 0, options & WCONTINUED != 0) {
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
                    return -ERESTARTSYS; // EINTR, or waits again under SA_RESTART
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
/// group, -1 every process but process 1 and the caller, < -1 group -pid.
/// Signal 0 only checks the target exists. A handler's siginfo names the
/// sender (SI_USER).
pub fn kill(pid: u64, signal: u64) -> i64 {
    if signal > signal::NSIG as u64 {
        return -EINVAL;
    }
    // pid_t is an int: only the low 32 bits count.
    let pid = pid as u32 as i32 as i64;
    let signal = signal as u8;
    let me = scheduler::current_tgid();
    let info = signal::SigInfo::from_process(signal::SI_USER, me, cred::current().user.real);
    let mut zombie = false;
    let sent = match pid {
        // Init (src/power.rs): it acts on the signals BusyBox's init does
        // and ignores the rest, as Linux's init ignores any it has no
        // handler for. It's root's.
        1 if crate::power::is_init(1) => {
            if !cred::current().may_signal(&cred::Credentials::ROOT) {
                return -EPERM;
            }
            crate::power::signal_init(signal);
            return 0;
        }
        // A zombie, exited but not waited for, still counts as there
        // (the signal does nothing to it), as on Linux.
        p if p > 0 => {
            zombie = scheduler::zombie_exists(p as u64, false);
            scheduler::send_to_pid(p as u64, signal, info)
        }
        0 => scheduler::send_to_group(scheduler::pgid_of(0).unwrap_or(0), signal, info),
        // Unlike with a group, not being allowed to signal any is no error.
        -1 => return if scheduler::send_to_all(signal, info, me).found > 0 { 0 } else { -ESRCH },
        // i32::MIN has no group to name (and no negation).
        p if p == i32::MIN as i64 => return -ESRCH,
        p => {
            let group = (-p) as u64;
            zombie = scheduler::zombie_exists(group, true);
            scheduler::send_to_group(group, signal, info)
        }
    };
    match sent {
        scheduler::Sent { found: 0, .. } if !zombie => -ESRCH,
        scheduler::Sent { found: 1.., allowed: 0 } => -EPERM,
        _ => 0,
    }
}

/// rt_sigpending(set, sigsetsize): the signals waiting because they're
/// blocked (pending ones that aren't would have been acted on already).
/// `sigsetsize` bytes are written, at most 8, as on Linux.
pub fn sigpending(set: u64, sigsetsize: u64) -> i64 {
    if sigsetsize > 8 {
        return -EINVAL;
    }
    let waiting = scheduler::with_signals(|signals| signals.pending & signals.blocked);
    if !user_range_ok(set, sigsetsize as usize, true) {
        return -EFAULT;
    }
    copy_to_user(set, &waiting.to_le_bytes()[..sigsetsize as usize]);
    0
}

/// sigaltstack(ss, oss): set the running thread's alternate signal stack,
/// where handlers installed with SA_ONSTACK run (for one that catches a
/// stack overflow, say), and report the old one. `stack_t` is ss_sp,
/// ss_flags (an int, padded) and ss_size. As on Linux: EPERM to change it
/// while running on it, EINVAL for unknown flags, ENOMEM if it's smaller
/// than MINSIGSTKSZ; SS_DISABLE removes it. SS_AUTODISARM is accepted but
/// has no effect. `user_rsp` is the caller's stack pointer, to tell
/// whether it's on the stack.
pub fn sigaltstack(ss: u64, oss: u64, user_rsp: u64) -> i64 {
    const MINSIGSTKSZ: u64 = 2048;
    const SS_AUTODISARM: u32 = 1 << 31;
    let current = scheduler::with_signals(|signals| signals.alt_stack);
    let mut new = None;
    if ss != 0 {
        if !user_range_ok(ss, 24, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; 24];
        copy_from_user(ss, &mut raw);
        let base = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let flags = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let size = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        if current.contains(user_rsp) {
            return -EPERM;
        }
        new = Some(match flags & !SS_AUTODISARM {
            signal::SS_DISABLE => signal::AltStack::default(),
            0 | signal::SS_ONSTACK if size < MINSIGSTKSZ => return -ENOMEM,
            0 | signal::SS_ONSTACK => signal::AltStack { base, size },
            _ => return -EINVAL,
        });
    }
    if oss != 0 {
        if !user_range_ok(oss, 24, true) {
            return -EFAULT;
        }
        let flags = if current.size == 0 {
            signal::SS_DISABLE
        } else if current.contains(user_rsp) {
            signal::SS_ONSTACK
        } else {
            0
        };
        let mut raw = [0u8; 24];
        raw[0..8].copy_from_slice(&current.base.to_le_bytes());
        raw[8..12].copy_from_slice(&flags.to_le_bytes());
        raw[16..24].copy_from_slice(&current.size.to_le_bytes());
        copy_to_user(oss, &raw);
    }
    if let Some(new) = new {
        scheduler::with_signals(|signals| signals.alt_stack = new);
    }
    0
}

/// rt_sigaction(signal, act, oldact, sigsetsize). `sigsetsize` must be
/// 8, the kernel's sigset_t, as on Linux.
pub fn sigaction(signal: u64, act: u64, old: u64, sigsetsize: u64) -> i64 {
    let signal = signal as usize;
    if signal == 0 || signal > signal::NSIG || sigsetsize != 8 {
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
        }
        previous
    });
    // Ignored now (SIG_IGN, or SIG_DFL for a signal whose default is to
    // be ignored): it goes from every thread it's pending in.
    if new.is_some_and(|new| new.handler == SIG_IGN || new.handler == SIG_DFL) {
        scheduler::drop_ignored_signals();
    }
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

/// rt_sigprocmask(how, set, oldset, sigsetsize). `sigsetsize` must be 8.
pub fn sigprocmask(how: u64, set: u64, old: u64, sigsetsize: u64) -> i64 {
    const SIG_BLOCK: u64 = 0;
    const SIG_UNBLOCK: u64 = 1;
    const SIG_SETMASK: u64 = 2;
    if sigsetsize != 8 {
        return -EINVAL;
    }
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
        return -EFAULT;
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
    -EINTR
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
/// threads), or suspended this one: sleep until it's continued. Doesn't come
/// back if the thread is told to end meanwhile.
pub fn wait_while_stopped() {
    if !scheduler::current_stopped() && !scheduler::current_suspended() {
        return;
    }
    let wait = scheduler::Wait::new(&[], None);
    // A suspended thread may be the one that a signal came to. One that ends
    // the process is dealt with by the caller.
    while scheduler::current_stopped() || scheduler::current_suspended() && !interrupted() {
        wait.sleep();
    }
    drop(wait);
    if scheduler::current_zapped() {
        scheduler::exit_thread(None);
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

// The frame a handler runs on: Linux's `struct rt_sigframe`, so code that
// reads or changes the interrupted registers through the third argument
// (a `ucontext_t *`) finds them where the C library says they are; musl's
// thread cancellation reads the interrupted RIP there, for one. Offsets
// from the frame's start, where the handler's stack pointer points:
//
//   0    pretcode: the restorer, the handler's return address
//   8    ucontext: uc_flags, uc_link, uc_stack (ss_sp, ss_flags, ss_size),
//   48     then struct sigcontext (`MCONTEXT`): r8 ... r15, rdi, rsi, rbp,
//          rbx, rdx, rax, rcx, rsp, rip, eflags, cs/gs/fs/ss, err,
//          trapno, oldmask, cr2, fpstate, 8 reserved words
//   304    uc_sigmask: the mask to restore
//   312  siginfo (128 bytes)
//
// The SSE state goes above it, 64-byte aligned, and sigcontext's
// `fpstate` points there, as on Linux.
const UCONTEXT: u64 = 8;
const MCONTEXT: u64 = UCONTEXT + 40;
const UC_SIGMASK: u64 = UCONTEXT + 296;
const SIGINFO: u64 = UCONTEXT + 304;
const FRAME_SIZE: u64 = SIGINFO + 128;
// Within sigcontext.
const SC_EFLAGS: u64 = 17 * 8;
const SC_CS: u64 = 18 * 8;
const SC_TRAPNO: u64 = 20 * 8;
const SC_OLDMASK: u64 = 21 * 8;
const SC_CR2: u64 = 22 * 8;
const SC_FPSTATE: u64 = 23 * 8;
const SIGCONTEXT_SIZE: usize = 256;
/// uc_flags: sigcontext's `ss` slot holds SS (UC_SIGCONTEXT_SS), and
/// sigreturn would restore it as is (UC_STRICT_RESTORE_SS), as Linux sets
/// for 64-bit code.
const UC_FLAGS: u64 = 0x2 | 0x4;
/// Where each of sigcontext's first fifteen words (r8 ... rcx) is in
/// `UserContext::registers` (r15, r14, r13, r12, rbx, rbp, r9, r8, r10,
/// rdx, rsi, rdi, rax, r11, rcx).
const SIGCONTEXT_ORDER: [usize; 15] = [7, 6, 8, 13, 3, 2, 1, 0, 11, 10, 5, 4, 9, 12, 14];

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

/// The x87/SSE state a handler starts with: what a new thread gets
/// (`fninit`'s control word, MXCSR 0x1F80 with every exception masked),
/// not whatever the interrupted code had, as Linux clears it.
fn clean_fpu() -> FxArea {
    let mut area = FxArea([0; 512]);
    area.0[0..2].copy_from_slice(&0x037Fu16.to_le_bytes());
    area.0[24..28].copy_from_slice(&0x1F80u32.to_le_bytes());
    area
}

/// Act on the running thread's pending signals, about to return to ring 3
/// with `context`: the default action ends or stops the process, an
/// ignored signal goes, and for one with a handler, a frame saving
/// `context` is pushed on the user stack and `context` changed to start
/// the handler, which returns through `rt_sigreturn`. True if `context`
/// changed (a handler is to run).
///
/// `restart` is the number of a syscall a signal interrupted that may
/// start over (it returned ERESTARTSYS): if the handler was installed
/// with SA_RESTART, the frame saves a context that makes the syscall
/// again once the handler returns; otherwise the syscall's result is
/// EINTR, already in `context`.
fn deliver_pending(context: &mut UserContext, restart: Option<u64>) -> bool {
    loop {
        let next = scheduler::with_signals(|signals| {
            let sig = signals.next_deliverable()?;
            signals.pending &= !signal::bit(sig);
            Some((sig, signals.actions[sig as usize - 1], signals.info[sig as usize - 1], signals.alt_stack))
        });
        let Some((sig, action, info, alt_stack)) = next else {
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
                if let Some(number) = restart
                    && action.flags & signal::SA_RESTART != 0
                {
                    // Back to the `syscall` instruction (two bytes), with
                    // its number in RAX again: the arguments are still in
                    // their registers.
                    context.rip -= 2;
                    context.registers[REG_RAX] = number;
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

                // On the alternate stack if the handler asks for it and
                // there is one, unless already there; otherwise below the
                // red zone, the 128 bytes under RSP that code may use
                // without moving RSP.
                let on_alt_stack = alt_stack.contains(context.rsp);
                let switching = action.flags & signal::SA_ONSTACK != 0 && alt_stack.size != 0 && !on_alt_stack;
                let top = if switching { alt_stack.base + alt_stack.size } else { context.rsp.wrapping_sub(128) };
                let fpstate = top.wrapping_sub(512) & !63;
                // Aligned so that RSP is 8 more than a multiple of 16 when
                // the handler starts, as after a `call`.
                let base = (fpstate.wrapping_sub(FRAME_SIZE) & !15).wrapping_sub(8);
                // A frame that doesn't fit on the alternate stack would run
                // off its bottom: as on Linux, that's the end of the process.
                let overflows = (switching || on_alt_stack) && base < alt_stack.base;
                if overflows || !user_address(top) || !user_range_ok(base, (fpstate + 512 - base) as usize, true) {
                    scheduler::exit_with_status(signal::SIGSEGV as u32);
                }

                let mut fpu = FxArea([0; 512]);
                unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fpu.0.as_mut_ptr(), options(nostack)) };
                let clean = clean_fpu();
                unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) clean.0.as_ptr(), options(nostack)) };

                let mut uc_head = [0u8; 40]; // uc_flags, uc_link, uc_stack
                uc_head[0..8].copy_from_slice(&UC_FLAGS.to_le_bytes());
                let stack_flags = if alt_stack.size == 0 {
                    signal::SS_DISABLE
                } else if alt_stack.contains(base) {
                    signal::SS_ONSTACK
                } else {
                    0
                };
                uc_head[16..24].copy_from_slice(&alt_stack.base.to_le_bytes());
                uc_head[24..28].copy_from_slice(&stack_flags.to_le_bytes());
                uc_head[32..40].copy_from_slice(&alt_stack.size.to_le_bytes());

                let (user_code, user_data, _, _) = crate::gdt::syscall_selectors();
                let mut sc = [0u8; SIGCONTEXT_SIZE];
                let mut put = |offset: u64, value: u64| sc[offset as usize..offset as usize + 8].copy_from_slice(&value.to_le_bytes());
                for (i, &register) in SIGCONTEXT_ORDER.iter().enumerate() {
                    put(i as u64 * 8, context.registers[register]);
                }
                put(15 * 8, context.rsp);
                put(16 * 8, context.rip);
                put(SC_EFLAGS, context.rflags);
                put(SC_TRAPNO, if sig == signal::SIGSEGV && info.addr != 0 { 14 } else { 0 });
                put(SC_OLDMASK, old_mask);
                put(SC_CR2, if sig == signal::SIGSEGV { info.addr } else { 0 });
                put(SC_FPSTATE, fpstate);
                // cs, gs, fs, ss: four 16-bit selectors in one word.
                put(SC_CS, user_code.0 as u64 | (user_data.0 as u64) << 48);

                copy_to_user(fpstate, &fpu.0);
                copy_to_user(base, &action.restorer.to_le_bytes());
                copy_to_user(base + UCONTEXT, &uc_head);
                copy_to_user(base + MCONTEXT, &sc);
                copy_to_user(base + UC_SIGMASK, &old_mask.to_le_bytes());
                copy_to_user(base + SIGINFO, &info.to_bytes(sig));

                context.registers[REG_RDI] = sig as u64;
                context.registers[REG_RSI] = base + SIGINFO;
                context.registers[REG_RDX] = base + UCONTEXT;
                context.registers[REG_RAX] = 0;
                context.rip = handler;
                context.rsp = base;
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
    // A blocking syscall a signal interrupted, which may start over
    // (Linux's ERESTARTSYS): whether it does depends on the handler
    // (SA_RESTART). Its number is still in RAX.
    let restart = (result as i64 == -ERESTARTSYS).then_some(frame.rax);
    let result = if restart.is_some() { (-EINTR) as u64 } else { result };
    let mut context = UserContext::from_syscall(frame, result);
    if !deliver_pending(&mut context, restart) {
        if let Some(number) = restart {
            // No handler ran (the signal was ignored after all, or a stop
            // came and went): just make the syscall again.
            frame.rcx -= 2;
            return number;
        }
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
    if deliver_pending(&mut context, None) {
        context.to_trap(frame);
    }
}

/// rt_sigreturn(): undo `deliver_pending` once the handler returns,
/// restoring the registers, SSE state and signal mask its frame holds
/// (which the handler may have changed: that's how a handler resumes
/// somewhere else), then return to that context. That's done with
/// `iretq`, which restores every register (`sysret` would lose RCX and
/// R11, which the interrupted code may have been using if the signal came
/// at a timer interrupt). Any signal the restored mask lets through is
/// delivered first.
pub fn sigreturn(frame: &mut SyscallFrame) -> ! {
    // The handler "returned" to the restorer, popping `pretcode`: the
    // frame starts 8 bytes below the stack pointer.
    let base = frame.user_rsp.wrapping_sub(8);
    if !user_range_ok(base, FRAME_SIZE as usize, false) {
        scheduler::exit_with_status(signal::SIGSEGV as u32);
    }
    let mut sc = [0u8; SIGCONTEXT_SIZE];
    copy_from_user(base + MCONTEXT, &mut sc);
    let word = |offset: u64| u64::from_le_bytes(sc[offset as usize..offset as usize + 8].try_into().unwrap());
    let mut mask = [0u8; 8];
    copy_from_user(base + UC_SIGMASK, &mut mask);

    // The SSE state: from where `fpstate` points, or a clean one if the
    // handler set it to NULL, as Linux does.
    let fpstate = word(SC_FPSTATE);
    let mut fpu = clean_fpu();
    if fpstate != 0 {
        if !user_range_ok(fpstate, 512, false) {
            scheduler::exit_with_status(signal::SIGSEGV as u32);
        }
        copy_from_user(fpstate, &mut fpu.0);
        // MXCSR's reserved bits must be zero, or fxrstor faults in ring 0.
        // Which bits are reserved depends on the CPU (DAZ, bit 6, only
        // exists on some), so mask with what this one reports, as Linux
        // does.
        let mxcsr = u32::from_le_bytes(fpu.0[24..28].try_into().unwrap()) & mxcsr_mask();
        fpu.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    }

    let mut registers = [0u64; 15];
    for (i, &register) in SIGCONTEXT_ORDER.iter().enumerate() {
        registers[register] = word(i as u64 * 8);
    }
    let mut context = UserContext { registers, rsp: word(15 * 8), rip: word(16 * 8), rflags: word(SC_EFLAGS) };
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
    deliver_pending(&mut context, None);
    crate::entry::return_to_user_context(&context.to_words())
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
pub fn terminal_access(fd: u64, kind: TerminalUse) -> Result<(), Error> {
    loop {
        let terminal = scheduler::with_kernel_page_table(|| crate::file::terminal_behind(fd).map(|(terminal, _)| terminal.job_control()))?;
        let foreground = terminal.foreground;
        let group = scheduler::pgid_of(0).unwrap_or(0);
        if terminal.session != scheduler::current_sid() || foreground == 0 || group == foreground {
            return Ok(());
        }
        let sig = match kind {
            TerminalUse::Read => signal::SIGTTIN,
            TerminalUse::Write if !terminal.stops_writers => return Ok(()),
            TerminalUse::Write | TerminalUse::Configure => signal::SIGTTOU,
        };
        let refused = scheduler::with_signals(|signals| {
            signals.actions[sig as usize - 1].handler == SIG_IGN || signals.blocked & signal::bit(sig) != 0
        });
        if refused {
            return if kind == TerminalUse::Read { Err(EIO) } else { Ok(()) };
        }
        if scheduler::current_group_orphaned() {
            return Err(EIO);
        }
        scheduler::signal_group(group, sig, signal::SigInfo::KERNEL);
        // Stops here until continued, unless the signal is handled: then
        // EINTR, or the call starts over under SA_RESTART, as Linux's
        // terminal job control does.
        if interrupted() {
            return Err(ERESTARTSYS);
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
        let read_fd = scheduler::fd_install(read_end, cloexec, 0).ok_or(EMFILE)?;
        match scheduler::fd_install(write_end, cloexec, 0) {
            Some(write_fd) => Ok(((write_fd as i64) << 32) | read_fd as i64),
            None => {
                drop(scheduler::fd_take(read_fd));
                Err(EMFILE)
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
/// `min`, an `int`: EINVAL if that's at or past the soft RLIMIT_NOFILE,
/// as Linux's `f_dupfd`). EMFILE if nothing's free below the limit.
pub fn dup(fd: u64, min: u64, cloexec: bool) -> i64 {
    let (fd, min) = (fd as u32 as u64, min as u32 as u64);
    kernel(|| {
        let handle = scheduler::fd_get(fd).ok_or(EBADF)?;
        if min >= scheduler::nofile_limit() {
            drop(handle);
            return Err(EINVAL);
        }
        scheduler::fd_install(handle, cloexec, min).map(|new| new as i64).ok_or(EMFILE)
    })
}

/// dup2(old, new) / dup3(old, new, flags): make `new` refer to what `old`
/// does, closing whatever `new` was first.
pub fn dup2(old: u64, new: u64, flags: u64, is_dup3: bool) -> i64 {
    // Both are `unsigned int`s.
    let (old, new) = (old as u32 as u64, new as u32 as u64);
    // dup3 takes O_CLOEXEC and nothing else, and refuses old == new
    // (EINVAL), as Linux's ksys_dup3.
    if is_dup3 && (flags as u32 as u64 & !file::O_CLOEXEC != 0 || old == new) {
        return -EINVAL;
    }
    kernel(|| {
        let handle = scheduler::fd_get(old).ok_or(EBADF)?;
        if old == new {
            return Ok(new as i64);
        }
        // EBADF at or past the soft RLIMIT_NOFILE, as Linux's `ksys_dup3`.
        let previous = scheduler::fd_set(new, handle, flags & file::O_CLOEXEC != 0).map_err(|_| EBADF)?;
        file::closed(previous.as_slice()); // and drops it, if that was its last descriptor
        Ok(new as i64)
    })
}

const POLLIN: u16 = 0x1;
const POLLPRI: u16 = 0x2;
const POLLOUT: u16 = 0x4;
const POLLERR: u16 = 0x8;
const POLLHUP: u16 = 0x10;
const POLLNVAL: u16 = 0x20;

const POLLRDNORM: u16 = 0x40;
const POLLRDHUP: u16 = 0x2000;
const POLLWRNORM: u16 = 0x100;

/// How many `struct pollfd`s are looked at at a time, on the stack.
const POLL_CHUNK: usize = 64;

/// The `struct pollfd`s (fd, events, revents: 8 bytes each) a poll looks
/// at: the program's own array, read a chunk at a time each pass, so a
/// list of any length works without a copy of it, or select's, built on
/// the stack.
enum PollEntries<'a> {
    User { ptr: u64, count: usize },
    Kernel(&'a mut [u8]),
}

impl PollEntries<'_> {
    /// Call `f` on every entry, a chunk at a time, under the kernel's
    /// page table. With `write_back`, each entry's revents (as `f` left
    /// it) goes back to the program's array, and only that field, as on
    /// Linux.
    fn for_each(&mut self, write_back: bool, mut f: impl FnMut(&mut [u8])) {
        match self {
            PollEntries::Kernel(entries) => with_kernel_page_table(|| {
                for entry in entries.chunks_exact_mut(8) {
                    f(entry);
                }
            }),
            PollEntries::User { ptr, count } => {
                let mut chunk = [0u8; POLL_CHUNK * 8];
                for first in (0..*count).step_by(POLL_CHUNK) {
                    let n = (*count - first).min(POLL_CHUNK);
                    let base = *ptr + first as u64 * 8;
                    copy_from_user(base, &mut chunk[..n * 8]);
                    with_kernel_page_table(|| {
                        for entry in chunk[..n * 8].chunks_exact_mut(8) {
                            f(entry);
                        }
                    });
                    if write_back {
                        for i in 0..n {
                            copy_to_user(base + i as u64 * 8 + 6, &chunk[i * 8 + 6..i * 8 + 8]);
                        }
                    }
                }
            }
        }
    }
}

/// What poll reports in revents for one descriptor, given the events
/// asked for: as Linux, POLLERR, POLLHUP and POLLNVAL whether asked for or
/// not, and POLLRDNORM and POLLWRNORM alongside POLLIN and POLLOUT.
/// `again` becomes when to look again, if that's sooner.
fn revents_of(fd: i32, events: u16, again: &mut Option<u64>) -> u16 {
    if fd < 0 {
        return 0;
    }
    let Some(status) = file::poll_status(fd as u64) else { return POLLNVAL };
    *again = file::sooner(*again, status.due);
    let mut mask = 0;
    if status.readable {
        mask |= POLLIN | POLLRDNORM;
    }
    if status.writable {
        mask |= POLLOUT | POLLWRNORM;
    }
    if status.hung_up {
        mask |= POLLHUP;
    }
    if status.error {
        mask |= POLLERR;
    }
    if status.read_hung_up {
        mask |= POLLRDHUP;
    }
    mask & (events | POLLERR | POLLHUP)
}

/// The wait under poll, ppoll, select and pselect6. Fills in each entry's
/// revents until `ready` counts something, the deadline (nanoseconds
/// since boot) passes, or a signal interrupts (EINTR).
/// `ready(events, revents)` says what one entry counts for.
fn poll_wait(mut entries: PollEntries, deadline: Option<u64>, ready: impl Fn(u16, u16) -> i64) -> i64 {
    // Watch every pipe, eventfd and epoll instance and the terminal
    // named, each once. Kept on the stack: the heap isn't mapped under the program's page table. One
    // more than a wait can watch means "too many" (see `Wait`).
    let mut channels = [0 as scheduler::Channel; scheduler::MAX_WAIT_CHANNELS + 1];
    let mut watched = 0;
    entries.for_each(false, |entry| {
        let fd = i32::from_le_bytes(entry[0..4].try_into().unwrap());
        if fd < 0 {
            return;
        }
        // An epoll instance has a channel for everything it watches.
        file::wait_channels(fd as u64, &mut |channel| {
            if !channels[..watched].contains(&channel) && watched < channels.len() {
                channels[watched] = channel;
                watched += 1;
            }
        });
    });
    let wait = scheduler::Wait::new(&channels[..watched], deadline);

    loop {
        let mut count = 0;
        let mut again = deadline;
        entries.for_each(true, |entry| {
            let fd = i32::from_le_bytes(entry[0..4].try_into().unwrap());
            let events = u16::from_le_bytes(entry[4..6].try_into().unwrap());
            let revents = revents_of(fd, events, &mut again);
            entry[6..8].copy_from_slice(&revents.to_le_bytes());
            count += ready(events, revents);
        });
        if count > 0 || deadline.is_some_and(|d| crate::time::uptime_nanos() >= d) {
            return count;
        }
        if interrupted() {
            return -EINTR;
        }
        wait.until(again);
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
    // `nfds` is an unsigned int.
    // At most the soft RLIMIT_NOFILE of entries, as Linux's `do_sys_poll`.
    // Repeats and negative descriptors are how a list gets longer than
    // what's open.
    let count = count as u32 as u64;
    if count > scheduler::nofile_limit() {
        return -EINVAL;
    }
    let count = count as usize;
    if count > 0 && !user_range_ok(fds_ptr, count * 8, true) {
        return -EFAULT;
    }
    poll_wait(PollEntries::User { ptr: fds_ptr, count }, deadline, |_, revents| (revents != 0) as i64)
}

/// The most descriptors `select` looks at: FD_SETSIZE, the size of an
/// `fd_set`. Linux reads as far as its descriptor table goes, which can
/// be further; Velora reads no further than this.
const FD_SETSIZE: usize = 1024;

/// The most descriptors one select call watches: all of an `fd_set`.
const SELECT_MAX: usize = FD_SETSIZE;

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
    // No further than the descriptor table goes, as Linux's
    // `core_sys_select` (bits past it are ignored, not EBADF).
    let n = (n as usize).min(FD_SETSIZE).min(with_kernel_page_table(scheduler::fd_table_size));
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
    let mut entries = [0u8; SELECT_MAX * 8];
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
        if count == SELECT_MAX {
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
    let ready = poll_wait(PollEntries::Kernel(&mut *entries), deadline, |events, revents| {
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
pub fn begin_wait_mask(mask_ptr: u64, size: u64) -> Result<bool, Error> {
    if mask_ptr == 0 {
        return Ok(false);
    }
    if size != 8 {
        return Err(EINVAL);
    }
    if !user_range_ok(mask_ptr, 8, false) {
        return Err(EFAULT);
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
