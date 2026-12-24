// ============================================================
// threads.rs
// Starting and ending threads, on this side of the kernel.
//
// The kernel starts a thread in `start_thread`, with a stack and a block (TEB)
// of its own. Before the program's function gets to run, it needs its own
// thread-local variables, and every DLL is told of it (loader.rs). At the end
// it goes the other way round.
//
// This also keeps a list of the threads there are, for what's to be done to
// something of all of them: a slot that's freed is freed for each.
// ============================================================

use crate::calls::{NtQueryInformationThread, NtVeloraCreateThread, NtVeloraEndThread, NtWaitForSingleObject};
use crate::loader::{self, RtlExitUserProcess};
use crate::locks::Lock;
use crate::{fls, heap};
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::ffi::c_void;
use core::ptr::{null, null_mut};
use nt::{Handle, ObjectAttributes, Status, TLS_MORE_SLOTS, TLS_SLOTS, THIS_PROCESS, THIS_THREAD, Teb};

/// What a program gives: its own function, and what that gets.
type Function = extern "system" fn(*mut c_void) -> u32;

/// A thread that hasn't ended, nor begun to.
struct Thread {
    id: u64,
    /// NULL until it runs.
    block: *mut Teb,
}

/// All of them. Whoever starts a thread puts it here, so that the first one
/// can end right after, and know that it isn't the last.
static THREADS: Lock<Vec<Thread>> = Lock::new(Vec::new());

fn me() -> u64 {
    // SAFETY: the kernel made the thread's block.
    unsafe { (*nt::teb()).thread_id }
}

/// Do something to each thread's block. No thread starts or ends meanwhile, so
/// `f` mustn't call the program.
pub fn each(mut f: impl FnMut(*mut Teb)) {
    for thread in THREADS.lock().iter().filter(|thread| !thread.block.is_null()) {
        f(thread.block);
    }
}

/// The process's other threads are being ended, by `f`: nobody may be left
/// with the list in their hands.
pub fn with_list_free<R>(f: impl FnOnce() -> R) -> R {
    let _threads = THREADS.lock();
    f()
}

/// Who `thread` is.
fn id_of(thread: Handle) -> Result<u64, Status> {
    let mut basic = [0u64; 6];
    // SAFETY: that's how large what it asks for is.
    match unsafe { NtQueryInformationThread(thread, 0, basic.as_mut_ptr().cast(), 48, null_mut()) } {
        Status::SUCCESS => Ok(basic[3]),
        status => Err(status),
    }
}

/// The first thread finds out who it is. The kernel tells the others.
pub fn find_out() {
    let mut basic = [0u64; 6];
    // SAFETY: as above, and the kernel made the thread's block.
    unsafe {
        NtQueryInformationThread(THIS_THREAD, 0, basic.as_mut_ptr().cast(), 48, null_mut());
        ((*nt::teb()).process_id, (*nt::teb()).thread_id) = (basic[2], basic[3]);
    }
}

/// It runs. The first thread is the only one that nobody has put there.
pub fn add_this() {
    let (id, block) = (me(), nt::teb());
    let mut threads = THREADS.lock();
    match threads.iter_mut().find(|thread| thread.id == id) {
        Some(thread) => thread.block = block,
        None => threads.push(Thread { id, block }),
    }
}

/// It's about to end. False if it's the last one: then it stays.
fn remove_this() -> bool {
    let id = me();
    let mut threads = THREADS.lock();
    let last = threads.iter().all(|thread| thread.id == id);
    if !last {
        threads.retain(|thread| thread.id != id);
    }
    !last
}

/// Where the kernel starts a thread, with the program's function in RBX and
/// what it gets in RSI.
#[unsafe(naked)]
extern "system" fn start_thread() -> ! {
    // The stack is as if it had been called.
    naked_asm!("mov rcx, rbx", "mov rdx, rsi", "jmp {}", sym run)
}

extern "system" fn run(function: Function, argument: *mut c_void) -> ! {
    add_this();
    loader::thread_starts();
    RtlExitUserThread(Status(function(argument)))
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlExitUserThread(status: Status) -> ! {
    if !remove_this() {
        RtlExitUserProcess(status);
    }
    fls::end();
    loader::thread_ends();
    // A DLL may have used one again as it was told.
    fls::end();
    fls::free_values();
    // SAFETY: nothing uses either after this.
    unsafe {
        let more = core::mem::replace(&mut (*nt::teb()).tls_more_slots, null_mut());
        if !more.is_null() {
            heap::RtlFreeHeap((*nt::peb()).process_heap, 0, more.cast());
        }
        loop {
            NtVeloraEndThread(THIS_THREAD, status);
        }
    }
}

/// End a thread wherever it is. What it had locked stays locked, and no DLL is
/// told.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NtTerminateThread(thread: Handle, status: Status) -> Status {
    let thread = if thread.is_null() { THIS_THREAD } else { thread };
    let id = match id_of(thread) {
        Ok(id) => id,
        Err(status) => return status,
    };
    if id == me() {
        // The last one takes the process with it.
        remove_this();
        // SAFETY: it doesn't come back.
        return unsafe { NtVeloraEndThread(thread, status) };
    }
    let mut threads = THREADS.lock();
    // SAFETY: a handle, which the kernel checks.
    let result = unsafe { NtVeloraEndThread(thread, status) };
    if result.worked() && threads.iter().any(|thread| thread.id == id) {
        // Its block goes some time after it, so it has to be off the list by
        // then, but not while it may still run.
        // SAFETY: as above.
        unsafe { NtWaitForSingleObject(thread, 0, null()) };
        threads.retain(|thread| thread.id != id);
    }
    result
}

/// Make a thread that starts here, and put it on the list.
///
/// SAFETY: the caller's function. The kernel checks what's written to.
unsafe fn create(thread: *mut Handle, function: *mut c_void, argument: *mut c_void, flags: u32, stack: u64, id: *mut u32) -> Status {
    let mut threads = THREADS.lock();
    if threads.try_reserve(1).is_err() {
        return Status::NO_MEMORY;
    }
    let mut new = 0;
    let status = unsafe { NtVeloraCreateThread(thread, start_thread as *const c_void, function, argument, flags, stack, &mut new) };
    if status.worked() {
        threads.push(Thread { id: new as u64, block: null_mut() });
        if !id.is_null() {
            unsafe { *id = new };
        }
    }
    status
}

/// How much stack a thread gets if `asked` for (0: as the program's file says).
/// As on Windows, what's asked for is only how much of it is ready at once,
/// unless `is_size`. There's never less than what's asked for.
fn stack_size(asked: u64, is_size: bool) -> u64 {
    const MEGABYTE: u64 = 1 << 20;
    if is_size && asked != 0 {
        return asked;
    }
    let usual = loader::program_stack_size();
    if asked < usual { usual } else { asked.next_multiple_of(MEGABYTE) }
}

/// NtCreateThreadEx, as on Windows but for what can't be asked for: other
/// processes and lists of attributes. `object` may only say that the handle is
/// inherited. Flag 1 makes it wait to be resumed.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NtCreateThreadEx(
    thread: *mut Handle,
    _access: u32,
    object: *const ObjectAttributes,
    process: Handle,
    function: *mut c_void,
    argument: *mut c_void,
    flags: u32,
    _zero_bits: u64,
    commit: u64,
    reserve: u64,
    attributes: *mut c_void,
) -> Status {
    if process != THIS_PROCESS || flags & !1 != 0 || !attributes.is_null() {
        return Status::NOT_SUPPORTED;
    }
    let size = if reserve != 0 { stack_size(reserve.max(commit), true) } else { stack_size(commit, false) };
    // SAFETY: the caller's, and the kernel checks what's written to.
    unsafe {
        let inherit = !object.is_null() && (*object).attributes & 2 != 0;
        let flags = flags | (inherit as u32) << 1;
        create(thread, function, argument, flags, size, null_mut())
    }
}

/// CreateThread, but for how it says that it failed. `is_size`: see
/// `stack_size`. The number goes in `id`, unless that's NULL.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlVeloraCreateThread(
    thread: *mut Handle,
    function: *mut c_void,
    argument: *mut c_void,
    flags: u32,
    stack: u64,
    is_size: u8,
    id: *mut u32,
) -> Status {
    let size = stack_size(stack, is_size != 0);
    // SAFETY: as above.
    unsafe { create(thread, function, argument, flags, size, id) }
}

/// Slot `index` of TlsAlloc is NULL for every thread. (Who has no memory for
/// the slots beyond the first 64 has nothing in them.)
#[unsafe(no_mangle)]
pub extern "system" fn RtlVeloraClearTls(index: u32) {
    let index = index as usize;
    each(|block| {
        // SAFETY: the block of a thread that's running, and only slots there
        // are.
        unsafe {
            if index < TLS_SLOTS {
                (&raw mut (*block).tls_slots).cast::<*mut c_void>().add(index).write_volatile(null_mut());
            } else if index < TLS_SLOTS + TLS_MORE_SLOTS && !(*block).tls_more_slots.is_null() {
                (*block).tls_more_slots.add(index - TLS_SLOTS).write_volatile(null_mut());
            }
        }
    });
}
