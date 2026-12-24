// ============================================================
// personality/windows/threads.rs
// Threads of Windows programs, and what they wait for: events, mutexes,
// semaphores, and each other (src/waitable.rs).
//
// A thread starts in ntdll, which gets its thread-local variables ready and
// then calls the program's function. Before that, the kernel has made its
// stack and its block (TEB). Both go with it, but only when somebody next
// starts a thread or closes a thread's handle: a thread can't free the stack
// it stands on.
//
// Locks that programs have in their own memory (critical sections and the
// like) are ntdll's. They only come here to wait, by address.
// ============================================================

use super::virtual_memory::{self, find_space, lock};
use super::{Failure, PAGE_SIZE, PEB, TEB_SIZE, descriptor_of, files, handle_of, is_self, read, read_u64, stack_argument, status, system_time, write};
use crate::entry::SyscallFrame;
use crate::error::Error;
use crate::memory::{self, MMAP_BASE, MMAP_LIMIT, Protection};
use crate::regions::Region;
use crate::scheduler::{self, NewThread, Pid, with_kernel_page_table};
use crate::user_copy::user_range_ok;
use crate::waitable::{self, Kind, Waitable, Waited};
use crate::{file, futex, process, this_core};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use x86_64::instructions::interrupts::without_interrupts;

/// What GetCurrentThread gives.
const THIS_THREAD: u64 = -2i64 as u64;
/// The most that one call waits for.
const MOST_OBJECTS: usize = 64;
/// OBJ_INHERIT and OBJ_OPENIF, of OBJECT_ATTRIBUTES' flags.
const INHERIT: u32 = 0x02;
const OPEN_IF: u32 = 0x80;

/// The exit code that a Unix parent sees: the lowest 8 bits, but one that
/// isn't 0 and would look like it becomes 1.
pub fn unix_code(status: u32) -> u64 {
    match status {
        0 => 0,
        status => (status as u64 & 0xFF).max(1),
    }
}

// ------------------------------------------------------------
// Handles
// ------------------------------------------------------------

/// What `handle` is. Under the kernel's page table.
fn object_of(handle: u64) -> Result<Arc<Waitable>, Failure> {
    if handle == THIS_THREAD {
        return Ok(waitable::own());
    }
    let open = descriptor_of(handle).and_then(scheduler::fd_get).ok_or(Error::NotOpen)?;
    file::waitable_of(&open).ok_or(Failure::Status(status::OBJECT_TYPE_MISMATCH))
}

/// The same, if it's of the kind that `right` says.
fn object_like(handle: u64, right: impl Fn(Kind) -> bool) -> Result<Arc<Waitable>, Failure> {
    object_of(handle).and_then(|object| match right(object.kind) {
        true => Ok(object),
        false => Err(Failure::Status(status::OBJECT_TYPE_MISMATCH)),
    })
}

fn thread_of(handle: u64) -> Result<Arc<Waitable>, Failure> {
    object_like(handle, |kind| kind == Kind::Thread)
}

/// A new handle for `object`. Under the kernel's page table.
fn install(object: Arc<Waitable>, inherit: bool) -> Result<u64, Failure> {
    Ok(handle_of(scheduler::fd_install(file::waitable(object), !inherit, 0).ok_or(Error::TooManyOpen)?))
}

/// The running thread, for DuplicateHandle, which makes a real handle of what
/// GetCurrentThread gives.
pub fn this_thread(handle: u64) -> Option<file::Handle> {
    (handle == THIS_THREAD).then(|| file::waitable(waitable::own()))
}

/// The name and flags in the OBJECT_ATTRIBUTES at `address`, which may be
/// NULL.
fn attributes(address: u64) -> Result<(Option<String>, u32), Failure> {
    if address == 0 {
        return Ok((None, 0));
    }
    let object: [u8; 32] = read(address)?;
    let name = u64::from_le_bytes(object[16..24].try_into().unwrap());
    let flags = u32::from_le_bytes(object[24..28].try_into().unwrap());
    let name = match name {
        0 => None,
        name => with_kernel_text(files::name_at(name)?)?,
    };
    Ok((name, flags))
}

/// A name as text, or None if it's empty.
fn with_kernel_text(name: files::Name) -> Result<Option<String>, Failure> {
    let text = with_kernel_page_table(|| name.text()).ok_or(Failure::Status(status::OBJECT_NAME_INVALID))?;
    Ok((!text.is_empty()).then_some(text))
}

/// Make `new`, or open the one that has its name already, and put a handle for
/// it at `out`. `made` is for one that's really new.
fn create(out: u64, address: u64, new: impl FnOnce() -> Arc<Waitable>, made: impl FnOnce(&Arc<Waitable>)) -> Result<(), Failure> {
    if !user_range_ok(out, 8, true) {
        return Err(Error::BadAddress.into());
    }
    let (name, flags) = attributes(address)?;
    let (handle, existed) = with_kernel_page_table(move || {
        let object = new();
        let (object, existed) = match &name {
            Some(name) => waitable::name(object, name).map_err(|_| Failure::Status(status::OBJECT_TYPE_MISMATCH))?,
            None => (object, false),
        };
        drop(name);
        if existed && flags & OPEN_IF == 0 {
            return Err(Failure::Status(status::OBJECT_NAME_COLLISION));
        }
        let handle = install(object.clone(), flags & INHERIT != 0)?;
        if !existed {
            made(&object);
        }
        Ok((handle, existed))
    })?;
    write(out, &handle.to_le_bytes())?;
    if existed { Err(Failure::Status(status::OBJECT_NAME_EXISTS)) } else { Ok(()) }
}

/// NtOpenEvent, NtOpenMutant and NtOpenSemaphore(&handle, access, object).
pub fn open(frame: &SyscallFrame, kind: Kind) -> Result<(), Failure> {
    if !user_range_ok(frame.r10, 8, true) {
        return Err(Error::BadAddress.into());
    }
    let (name, flags) = attributes(frame.r8)?;
    let handle = with_kernel_page_table(move || {
        let name = name.ok_or(Failure::Status(status::OBJECT_NAME_INVALID))?;
        let found = waitable::find(&name, kind).map_err(|_| Failure::Status(status::OBJECT_TYPE_MISMATCH))?;
        install(found.ok_or(Error::NotFound)?, flags & INHERIT != 0)
    })?;
    Ok(write(frame.r10, &handle.to_le_bytes())?)
}

/// Put `value` at `out`, unless that's NULL.
fn answer(out: u64, value: u32) -> Result<(), Failure> {
    Ok(if out != 0 { write(out, &value.to_le_bytes())? })
}

/// Whether `answer` can. To be asked before anything's changed.
fn can_answer(out: u64) -> Result<(), Failure> {
    if out == 0 || user_range_ok(out, 4, true) { Ok(()) } else { Err(Error::BadAddress.into()) }
}

// ------------------------------------------------------------
// Events, mutexes and semaphores
// ------------------------------------------------------------

/// NtCreateEvent(&handle, access, object, type, set). Type 0 stays set, 1 lets
/// one thread go on.
pub fn create_event(frame: &SyscallFrame) -> Result<(), Failure> {
    let set = stack_argument(frame, 0)? as u8 != 0;
    let stays = match frame.r9 as u32 {
        0 => true,
        1 => false,
        _ => return Err(Error::InvalidArgument.into()),
    };
    create(frame.r10, frame.r8, || Waitable::event(stays, set), |_| {})
}

pub enum Change {
    Set,
    Reset,
    Pulse,
}

/// NtSetEvent, NtResetEvent and NtPulseEvent(event, &before).
pub fn change_event(event: u64, before: u64, change: Change) -> Result<(), Failure> {
    can_answer(before)?;
    let was = with_kernel_page_table(|| {
        let event = object_like(event, |kind| matches!(kind, Kind::Event { .. }))?;
        Ok::<_, Failure>(match change {
            Change::Set => event.set(true),
            Change::Reset => event.set(false),
            Change::Pulse => event.pulse(),
        })
    })?;
    answer(before, was as u32)
}

/// NtCreateMutant(&handle, access, object, taken).
pub fn create_mutex(frame: &SyscallFrame) -> Result<(), Failure> {
    let taken = frame.r9 as u8 != 0;
    create(frame.r10, frame.r8, Waitable::mutex, |mutex| {
        if taken {
            mutex.take_new();
        }
    })
}

/// NtReleaseMutant(mutex, &before). What it was is a count that's 1 when it's
/// free and goes down as it's taken.
pub fn release_mutex(mutex: u64, before: u64) -> Result<(), Failure> {
    can_answer(before)?;
    let taken = with_kernel_page_table(|| {
        let mutex = object_like(mutex, |kind| kind == Kind::Mutex)?;
        mutex.give_back().ok_or(Failure::Status(status::MUTANT_NOT_OWNED))
    })?;
    answer(before, 1u32.wrapping_sub(taken))
}

/// NtCreateSemaphore(&handle, access, object, count, most).
pub fn create_semaphore(frame: &SyscallFrame) -> Result<(), Failure> {
    let (count, most) = (frame.r9 as u32 as i32, stack_argument(frame, 0)? as u32 as i32);
    if count < 0 || most <= 0 || count > most {
        return Err(Error::InvalidArgument.into());
    }
    create(frame.r10, frame.r8, || Waitable::semaphore(count as u32, most as u32), |_| {})
}

/// NtReleaseSemaphore(semaphore, count, &before).
pub fn release_semaphore(semaphore: u64, count: u32, before: u64) -> Result<(), Failure> {
    can_answer(before)?;
    if count as i32 <= 0 {
        return Err(Error::InvalidArgument.into());
    }
    let was = with_kernel_page_table(|| {
        let semaphore = object_like(semaphore, |kind| matches!(kind, Kind::Semaphore { .. }))?;
        semaphore.add(count).ok_or(Failure::Status(status::SEMAPHORE_LIMIT_EXCEEDED))
    })?;
    answer(before, was)
}

// ------------------------------------------------------------
// Waiting
// ------------------------------------------------------------

/// When the time at `time` is, in nanoseconds since boot, or None if there's no
/// limit. It's in units of 100 ns: how long if it's negative, or until when,
/// since the start of 1601.
pub fn deadline(time: u64) -> Result<Option<u64>, Failure> {
    if time == 0 {
        return Ok(None);
    }
    let time = i64::from_le_bytes(read(time)?);
    let length = if time <= 0 {
        time.unsigned_abs()
    } else {
        let (seconds, nanos) = crate::time::now();
        (time as u64).saturating_sub(system_time(seconds, nanos))
    };
    Ok(Some(crate::time::uptime_nanos().saturating_add(length.saturating_mul(100))))
}

/// Wait, and say how it went as Windows does: which one it was, is part of the
/// status.
fn wait(handles: &[u64], all: bool, deadline: Option<u64>) -> Result<(), Failure> {
    let waited = with_kernel_page_table(|| {
        let objects = handles.iter().map(|&handle| object_of(handle)).collect::<Result<Vec<_>, _>>()?;
        if all && (1..objects.len()).any(|i| objects[..i].iter().any(|other| Arc::ptr_eq(other, &objects[i]))) {
            return Err(Failure::Status(status::INVALID_PARAMETER_MIX));
        }
        Ok(waitable::wait(objects, all, deadline))
    })?;
    match waited {
        Waited::Got { index: 0, abandoned: false } => Ok(()),
        Waited::Got { index, abandoned } => {
            Err(Failure::Status(index as u32 + if abandoned { status::ABANDONED_WAIT_0 } else { status::WAIT_0 }))
        }
        Waited::TimedOut => Err(Failure::Status(status::TIMEOUT)),
        Waited::Interrupted => Err(Error::InterruptedEarly.into()),
    }
}

/// NtWaitForSingleObject(object, alertable, &time).
pub fn wait_for_one(object: u64, time: u64) -> Result<(), Failure> {
    wait(&[object], false, deadline(time)?)
}

/// NtWaitForMultipleObjects(count, objects, type, alertable, &time). Type 0
/// waits for all, 1 for any.
pub fn wait_for_several(frame: &SyscallFrame) -> Result<(), Failure> {
    let count = frame.r10 as u32 as usize;
    if count == 0 || count > MOST_OBJECTS || frame.r8 as u32 > 1 {
        return Err(Error::InvalidArgument.into());
    }
    let mut handles = [0; MOST_OBJECTS];
    if !user_range_ok(frame.rdx, count * 8, false) {
        return Err(Error::BadAddress.into());
    }
    for (i, handle) in handles[..count].iter_mut().enumerate() {
        *handle = read_u64(frame.rdx + i as u64 * 8)?;
    }
    wait(&handles[..count], frame.r8 as u32 == 0, deadline(stack_argument(frame, 0)?)?)
}

/// NtVeloraWaitOnAddress(address, &value, size, &time): if what's at `address`
/// is still `value` (1, 2, 4 or 8 bytes), wait until somebody calls
/// NtVeloraWake for it. It may also return for no reason.
pub fn wait_on_address(address: u64, value: u64, size: u64, time: u64) -> Result<(), Failure> {
    if !matches!(size, 1 | 2 | 4 | 8) || address % size != 0 {
        return Err(Error::InvalidArgument.into());
    }
    let size = size as usize;
    let deadline = deadline(time)?;
    if !user_range_ok(value, size, false) || !user_range_ok(address, size, false) {
        return Err(Error::BadAddress.into());
    }
    let mut expected = [0; 8];
    crate::user_copy::copy_from_user(value, &mut expected[..size]);

    // Ready to be woken before looking, so a wake in between isn't missed.
    scheduler::set_futex_wait(u32::MAX);
    let wait = scheduler::Wait::new(&[futex::channel(address)], deadline);
    let mut now = [0; 8];
    if !user_range_ok(address, size, false) {
        return Err(Error::BadAddress.into());
    }
    crate::user_copy::copy_from_user(address, &mut now[..size]);
    if now != expected {
        return Ok(());
    }
    if !scheduler::futex_woken() && process::interrupted() {
        return Err(Error::InterruptedEarly.into());
    }
    wait.sleep();
    drop(wait);
    if !scheduler::futex_woken() && deadline.is_some_and(|deadline| crate::time::uptime_nanos() >= deadline) {
        return Err(Failure::Status(status::TIMEOUT));
    }
    Ok(())
}

/// NtVeloraWake(address, count): let up to so many of those go on.
pub fn wake(address: u64, count: u32) -> Result<(), Failure> {
    futex::wake(address, count as usize);
    Ok(())
}

// ------------------------------------------------------------
// Threads
// ------------------------------------------------------------

/// Free what's left of threads that have ended. Under the kernel's page table.
pub fn clear_up() {
    let Some(regions) = scheduler::current_regions() else { return };
    let mut regions = lock(&regions);
    let table = scheduler::current_page_table();
    for region in regions.take_ended(scheduler::thread_alive) {
        let pages = (region.end - region.start) / PAGE_SIZE;
        memory::unmap_user_pages(table, region.start, pages, memory::physical_memory_offset());
    }
}

/// A thread's memory: `size` bytes in all, of which the first `kept_out` can't
/// be used.
fn make_region(size: u64, kept_out: u64, thread: Pid) -> Result<u64, Failure> {
    const READ_WRITE: Protection = Protection { access: true, write: true, execute: false };
    let table = scheduler::current_page_table();
    let regions = scheduler::current_regions().ok_or(Error::InvalidArgument)?;
    let mut regions = lock(&regions);
    let start = find_space(table, &regions, MMAP_BASE, MMAP_LIMIT, size).ok_or(Error::OutOfMemory)?;
    virtual_memory::commit(table, start + kept_out, start + size, READ_WRITE)?;
    regions.add(Region { start, end: start + size, image: false, protection: 0x04, thread });
    Ok(start)
}

fn free_region(start: u64, size: u64) {
    let Some(regions) = scheduler::current_regions() else { return };
    let mut regions = lock(&regions);
    memory::unmap_user_pages(scheduler::current_page_table(), start, size / PAGE_SIZE, memory::physical_memory_offset());
    regions.remove(start);
}

/// NtVeloraCreateThread(&handle, entry, function, argument, flags, stack, &id):
/// a new thread, which starts at `entry`, in ntdll, with `function` in RBX and
/// `argument` in RSI. Flag 1 (CREATE_SUSPENDED) has it wait to be resumed, 2
/// makes it a handle that's inherited.
pub fn create_thread(frame: &SyscallFrame) -> Result<(), Failure> {
    const SMALLEST: u64 = 0x1_0000;
    const BIGGEST: u64 = 1 << 30;
    let (out, entry, function, argument) = (frame.r10, frame.rdx, frame.r8, frame.r9);
    let flags = stack_argument(frame, 0)? as u32;
    let stack = stack_argument(frame, 1)?;
    let id_out = stack_argument(frame, 2)?;
    if !user_range_ok(out, 8, true) {
        return Err(Error::BadAddress.into());
    }
    can_answer(id_out)?;
    if flags & !3 != 0 || stack > BIGGEST || entry >= crate::elf::USER_LIMIT {
        return Err(Error::InvalidArgument.into());
    }
    let stack = stack.next_multiple_of(virtual_memory::GRANULARITY).max(SMALLEST);

    // Its memory belongs to this thread until there's one that has it. The
    // lowest page of the stack stays out of reach: what runs over it ends the
    // program, and doesn't write into something else.
    let me = scheduler::current_pid();
    let (low, teb) = with_kernel_page_table(|| {
        clear_up();
        let low = make_region(stack, PAGE_SIZE, me)?;
        match make_region(TEB_SIZE, 0, me) {
            Ok(teb) => Ok((low, teb)),
            Err(failure) => {
                free_region(low, stack);
                Err(failure)
            }
        }
    })?;
    let give_up = |failure: Failure| {
        with_kernel_page_table(|| {
            free_region(low, stack);
            free_region(teb, TEB_SIZE);
        });
        Err(failure)
    };

    let mut registers = SyscallFrame::from_words([0; scheduler::FORK_FRAME_WORDS]);
    registers.rcx = entry;
    registers.r11 = 0x202; // interrupts on
    registers.rbx = function;
    registers.rsi = argument;
    registers.user_rsp = low + stack - 0x78; // as the first thread's: see `load`
    let made = with_kernel_page_table(|| {
        let thread = Waitable::thread(0);
        let handle = install(thread.clone(), flags & 2 != 0)?;
        let table = scheduler::current_page_table();
        // It doesn't run before it's known who it is.
        let id = without_interrupts(|| {
            let offset = memory::physical_memory_offset();
            let mut kernel_mapper = unsafe { memory::mapper_for(scheduler::kernel_page_table(), offset) };
            let mut mapper = unsafe { memory::mapper_for(table, offset) };
            let new = NewThread {
                frame: registers.to_words(),
                fs_base: Some(0),
                gs_base: Some(teb),
                clear_child_tid: 0,
                clean_fpu: true,
                // Its block has to be written first.
                suspended: true,
                waitable: Some(thread.clone()),
            };
            let id = scheduler::spawn_thread(new, &mut kernel_mapper, &mut mapper, &mut memory::GlobalFrameAllocator)?;
            thread.set_pid(id);
            Some(id)
        });
        let Some(id) = id else {
            let _ = file::close(descriptor_of(handle).unwrap_or(u64::MAX));
            return Err(Failure::Status(status::NO_MEMORY));
        };
        let regions = scheduler::current_regions().ok_or(Error::InvalidArgument)?;
        let mut regions = lock(&regions);
        regions.give_to(low, id);
        regions.give_to(teb, id);
        Ok((handle, id))
    });
    let (handle, id) = match made {
        Ok(made) => made,
        Err(failure) => return give_up(failure),
    };
    // The program may have taken that memory away, which is its own doing.
    for (at, value) in block_fields(teb, low + PAGE_SIZE, low, low + stack, id) {
        write(teb + at, &value.to_le_bytes())?;
    }
    write(out, &handle.to_le_bytes())?;
    answer(id_out, id as u32)?;
    if flags & 1 == 0 {
        scheduler::suspend(id, false);
    }
    Ok(())
}

/// What a thread's block (TEB) starts with, but for zeros: where in it, and
/// the value. The block is at `at`, and the stack from `limit` to `base`, in
/// memory that starts at `low`. The first thread's `id` is 0, and it asks for
/// it itself: see ntdll.
pub fn block_fields(at: u64, limit: u64, low: u64, base: u64, id: Pid) -> [(u64, u64); 7] {
    [
        (0x08, base), // StackBase
        // StackLimit: how far down the stack is in use. All of it, as far as the
        // program needs to know: the kernel gives it pages wherever it's touched.
        (0x10, limit),
        (0x30, at), // Self
        (0x40, if id == 0 { 0 } else { scheduler::current_tgid() }), // ClientId
        (0x48, id),
        (0x60, PEB), // ProcessEnvironmentBlock
        (0x1478, low), // DeallocationStack
    ]
}

/// NtTerminateThread(thread, status). If it's the last one, the process ends
/// with that status.
pub fn terminate(handle: u64, code: u32) -> Result<(), Failure> {
    let me = scheduler::current_pid();
    // NULL is for this one, as on Windows.
    let handle = if handle == 0 { THIS_THREAD } else { handle };
    let myself = with_kernel_page_table(|| {
        let thread = thread_of(handle)?;
        let pid = thread.pid();
        if thread.code().is_some() {
            return Ok(false); // it has ended already
        }
        thread.set_code(code);
        if pid != me {
            scheduler::zap_thread(pid, (unix_code(code) as u32) << 8);
        }
        Ok::<_, Failure>(pid == me)
    })?;
    if myself {
        process::exit_thread(unix_code(code));
    }
    Ok(())
}

/// End every other thread of the process, and wait until they're gone. What
/// NtTerminateProcess does for a process of 0.
pub fn end_others() -> Result<(), Failure> {
    if !scheduler::sibling_threads_remain() {
        return Ok(());
    }
    if !scheduler::zap_siblings(None, false) {
        return Err(Error::InterruptedEarly.into()); // another thread was first
    }
    while scheduler::sibling_threads_remain() {
        if process::interrupted() {
            return Err(Error::InterruptedEarly.into());
        }
        let wait = scheduler::Wait::new(&[], Some(crate::time::uptime_nanos() + 1_000_000));
        wait.sleep();
    }
    Ok(())
}

/// NtSuspendThread and NtResumeThread(thread, &before).
pub fn suspend(handle: u64, before: u64, more: bool) -> Result<(), Failure> {
    can_answer(before)?;
    let was = with_kernel_page_table(|| {
        let thread = thread_of(handle)?;
        if thread.code().is_some() {
            return Err(Failure::Status(status::THREAD_IS_TERMINATING));
        }
        scheduler::suspend(thread.pid(), more).ok_or(Failure::Status(status::SUSPEND_COUNT_EXCEEDED))
    })?;
    answer(before, was)
}

/// NtOpenThread(&handle, access, object, &{process, thread}): only one of this
/// process.
pub fn open_thread(frame: &SyscallFrame) -> Result<(), Failure> {
    if !user_range_ok(frame.r10, 8, true) {
        return Err(Error::BadAddress.into());
    }
    let flags = if frame.r8 == 0 { 0 } else { u32::from_le_bytes(read(frame.r8.wrapping_add(24))?) };
    let id = read_u64(frame.r9.wrapping_add(8))?;
    let handle = with_kernel_page_table(|| {
        let thread = scheduler::waitable_of(id, Waitable::thread).ok_or(Failure::Status(status::INVALID_CID))?;
        install(thread, flags & INHERIT != 0)
    })?;
    Ok(write(frame.r10, &handle.to_le_bytes())?)
}

/// Copy `information` out, if there's room for exactly that.
fn inform(information: &[u8], buffer: u64, length: u64, returned: u64) -> Result<(), Failure> {
    if length as u32 as usize != information.len() {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    write(buffer, information)?;
    answer(returned, information.len() as u32)
}

/// KERNEL_USER_TIMES for thread `pid`, or with 0 for the process: when it
/// started and ended, and how long it ran in the kernel and outside, which
/// isn't told apart here. Of a thread that has ended, nothing is known.
fn times(pid: Pid) -> [u8; 32] {
    let (started, ran) = scheduler::times_of(pid).unwrap_or((0, 0));
    let (seconds, nanos) = crate::time::now();
    let since = crate::time::uptime_nanos().saturating_sub(started) / 100;
    let mut information = [0; 32];
    if started != 0 {
        information[..8].copy_from_slice(&(system_time(seconds, nanos) - since).to_le_bytes());
    }
    information[24..].copy_from_slice(&(ran / 100).to_le_bytes());
    information
}

/// NtQueryInformationThread(thread, class, buffer, length, &returned).
pub fn query(frame: &SyscallFrame) -> Result<(), Failure> {
    const BASIC: u32 = 0;
    const TIMES: u32 = 1;
    const IS_LAST: u32 = 12;
    const STILL_ACTIVE: u32 = 0x103;
    let returned = stack_argument(frame, 0)?;
    match frame.rdx as u32 {
        BASIC => {
            let (pid, code, priority) = with_kernel_page_table(|| {
                thread_of(frame.r10).map(|thread| (thread.pid(), thread.code(), thread.priority()))
            })?;
            let mut information = [0; 48];
            let mut put = |at: usize, value: u64| information[at..at + 8].copy_from_slice(&value.to_le_bytes());
            put(0, code.unwrap_or(STILL_ACTIVE) as u64); // ExitStatus
            if pid == scheduler::current_pid() {
                put(8, x86_64::registers::model_specific::GsBase::read().as_u64()); // TebBaseAddress
            }
            put(16, scheduler::current_tgid()); // ClientId
            put(24, pid);
            put(32, scheduler::affinity_of(pid).unwrap_or(0)); // AffinityMask
            // Priority, and BasePriority: how far from the usual one.
            put(40, (8 + priority) as u32 as u64 | (priority as u32 as u64) << 32);
            inform(&information, frame.r8, frame.r9, returned)
        }
        TIMES => {
            let pid = with_kernel_page_table(|| thread_of(frame.r10).map(|thread| thread.pid()))?;
            inform(&times(pid), frame.r8, frame.r9, returned)
        }
        IS_LAST => inform(&(!scheduler::has_sibling_threads() as u32).to_le_bytes(), frame.r8, frame.r9, returned),
        _ => Err(Failure::Status(status::INVALID_INFO_CLASS)),
    }
}

/// Which cores a program asks for, if it can have them.
fn cores_at(buffer: u64, length: u64) -> Result<u64, Failure> {
    if length as u32 != 8 {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    let cores = read_u64(buffer)?;
    if cores == 0 || cores & !this_core::used() != 0 {
        return Err(Error::InvalidArgument.into());
    }
    Ok(cores)
}

/// NtSetInformationThread(thread, class, buffer, length): which cores it may
/// run on, or its priority, which changes nothing: all are equal here.
pub fn set(frame: &SyscallFrame) -> Result<(), Failure> {
    const BASE_PRIORITY: u32 = 3;
    const AFFINITY: u32 = 4;
    let pid = with_kernel_page_table(|| thread_of(frame.r10).map(|thread| thread.pid()))?;
    match frame.rdx as u32 {
        BASE_PRIORITY => {
            let priority = i32::from_le_bytes(read(frame.r8)?);
            if !matches!(priority, -15 | -2..=2 | 15) {
                return Err(Error::InvalidArgument.into());
            }
            with_kernel_page_table(|| thread_of(frame.r10).map(|thread| thread.set_priority(priority)))
        }
        AFFINITY => {
            scheduler::set_affinity(pid, cores_at(frame.r8, frame.r9)?);
            Ok(())
        }
        _ => Err(Failure::Status(status::INVALID_INFO_CLASS)),
    }
}

/// NtQueryInformationProcess(process, class, buffer, length, &returned): only
/// class 0, PROCESS_BASIC_INFORMATION, and 4, its times.
pub fn query_process(frame: &SyscallFrame) -> Result<(), Failure> {
    if !is_self(frame.r10) {
        return Err(Error::NotOpen.into());
    }
    match frame.rdx as u32 {
        0 => {}
        4 => return inform(&times(0), frame.r8, frame.r9, stack_argument(frame, 0)?),
        _ => return Err(Failure::Status(status::INVALID_INFO_CLASS)),
    }
    // What any of its threads may run on.
    let cores = with_kernel_page_table(|| {
        scheduler::current_threads().into_iter().filter_map(scheduler::affinity_of).fold(0, |all, cores| all | cores)
    });
    let mut information = [0; 48];
    let mut put = |at: usize, value: u64| information[at..at + 8].copy_from_slice(&value.to_le_bytes());
    put(0, 0x103); // ExitStatus: it runs
    put(8, PEB);
    put(16, cores); // AffinityMask
    put(24, 8); // BasePriority
    put(32, scheduler::current_tgid()); // UniqueProcessId
    put(40, scheduler::current_parent()); // InheritedFromUniqueProcessId
    inform(&information, frame.r8, frame.r9, stack_argument(frame, 0)?)
}

/// NtSetInformationProcess(process, class, buffer, length): only class 21,
/// which cores its threads may run on.
pub fn set_process(frame: &SyscallFrame) -> Result<(), Failure> {
    if !is_self(frame.r10) {
        return Err(Error::NotOpen.into());
    }
    if frame.rdx as u32 != 21 {
        return Err(Failure::Status(status::INVALID_INFO_CLASS));
    }
    let cores = cores_at(frame.r8, frame.r9)?;
    let me = scheduler::current_pid();
    with_kernel_page_table(|| {
        for pid in scheduler::current_threads().into_iter().filter(|&pid| pid != me) {
            scheduler::set_affinity(pid, cores);
        }
    });
    scheduler::set_affinity(me, cores);
    Ok(())
}

// ------------------------------------------------------------
// The rest
// ------------------------------------------------------------

/// NtQueryObject(handle, class, buffer, length, &returned), and
/// NtSetInformationObject: only class 4, whether a handle is inherited and
/// whether it's kept from being closed, which none is.
const HANDLE_FLAGS: u32 = 4;

pub fn query_object(frame: &SyscallFrame) -> Result<(), Failure> {
    if frame.rdx as u32 != HANDLE_FLAGS {
        return Err(Failure::Status(status::INVALID_INFO_CLASS));
    }
    let kept = with_kernel_page_table(|| descriptor_of(frame.r10).and_then(scheduler::fd_cloexec)).ok_or(Error::NotOpen)?;
    inform(&[!kept as u8, 0], frame.r8, frame.r9, stack_argument(frame, 0)?)
}

pub fn set_object(frame: &SyscallFrame) -> Result<(), Failure> {
    if frame.rdx as u32 != HANDLE_FLAGS {
        return Err(Failure::Status(status::INVALID_INFO_CLASS));
    }
    if frame.r9 as u32 != 2 {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    let [inherit, protect]: [u8; 2] = read(frame.r8)?;
    if protect != 0 {
        return Err(Error::NotSupported.into());
    }
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    if with_kernel_page_table(|| scheduler::fd_set_cloexec(fd, inherit == 0)) { Ok(()) } else { Err(Error::NotOpen.into()) }
}

/// NtQueryPerformanceCounter(&counter, &frequency): since boot, in units of
/// 100 ns, as on Windows 10.
pub fn query_counter(counter: u64, frequency: u64) -> Result<(), Failure> {
    write(counter, &(crate::time::uptime_nanos() / 100).to_le_bytes())?;
    if frequency != 0 {
        write(frequency, &10_000_000u64.to_le_bytes())?;
    }
    Ok(())
}
