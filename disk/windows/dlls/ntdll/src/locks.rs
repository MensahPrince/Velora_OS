// ============================================================
// locks.rs
// Locks in the program's own memory. Taking one that's free, and giving it
// back, costs no system call. Only who has to wait asks the kernel, by the
// lock's address (NtVeloraWaitOnAddress).
//
//   Lock               ntdll's own, one thread's at a time
//   critical sections  the same for programs, and who has one can take it again
//   SRW locks          one thread's to write, or any number's to read
//   condition variables, and things to be done once
//
// When the process ends, its other threads are ended wherever they are, and
// what they had locked stays so. The one that's left may meet such a lock. It
// can't have what's behind it, which may be half done, so the process ends
// right there, as on Windows.
// ============================================================

use crate::calls::{NtVeloraWaitOnAddress, NtVeloraWake};
use crate::message::end;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ops::{Deref, DerefMut};
use core::ptr::{null, null_mut};
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use nt::{CriticalSection, Status};

/// The other threads have been ended, and this is what the process ends with.
static ENDING: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicU32 = AtomicU32::new(0);

pub fn only_this_thread(status: Status) {
    STATUS.store(status.0, Relaxed);
    ENDING.store(true, Relaxed);
}

/// Sleep as long as `word` is `value`, until it's woken or `time` is up. It may
/// come back for no reason.
fn sleep(word: &AtomicU32, value: u32, time: *const i64) -> Status {
    // SAFETY: both are where they say. The time is the caller's.
    unsafe { NtVeloraWaitOnAddress((word as *const AtomicU32).cast(), (&raw const value).cast(), 4, time) }
}

/// Sleep until somebody gives a lock back. If nobody is left who could, that's
/// the end.
fn wait_for(word: &AtomicU32, value: u32) {
    if ENDING.load(Relaxed) {
        end(Status(STATUS.load(Relaxed)));
    }
    sleep(word, value, null());
}

fn wake(word: *const AtomicU32, count: u32) {
    // SAFETY: it's only a number to the kernel. The lock may be gone by now:
    // whoever got it next may have done away with it.
    unsafe { NtVeloraWake(word.cast(), count) };
}

/// Look a while whether `word` gets to be `free`: most locks aren't held for
/// long, and sleeping takes longer. With one processor that's no use.
fn spin(word: &AtomicU32, free: u32, times: u32) {
    // SAFETY: the kernel made that block.
    if unsafe { (*nt::peb()).number_of_processors } < 2 {
        return;
    }
    for _ in 0..times {
        if word.load(Relaxed) == free {
            return;
        }
        core::hint::spin_loop();
    }
}

const SPINS: u32 = 100;

// ------------------------------------------------------------
// ntdll's own
// ------------------------------------------------------------

/// 0 if it's free, 1 if somebody has it, 2 if others may be waiting too.
pub struct RawLock(AtomicU32);

impl RawLock {
    pub const fn new() -> RawLock {
        RawLock(AtomicU32::new(0))
    }

    pub fn lock(&self) {
        if self.0.compare_exchange(0, 1, Acquire, Relaxed).is_ok() {
            return;
        }
        spin(&self.0, 0, SPINS);
        while self.0.swap(2, Acquire) != 0 {
            wait_for(&self.0, 2);
        }
    }

    pub fn unlock(&self) {
        let word = &raw const self.0;
        if self.0.swap(0, Release) == 2 {
            wake(word, 1);
        }
    }
}

/// Something that only one thread at a time may use.
pub struct Lock<T> {
    raw: RawLock,
    inside: UnsafeCell<T>,
}

// SAFETY: that's what the lock is for. What's in these are pointers to memory
// that any thread can use.
unsafe impl<T> Sync for Lock<T> {}

pub struct Guard<'a, T>(&'a Lock<T>);

impl<T> Lock<T> {
    pub const fn new(inside: T) -> Lock<T> {
        Lock { raw: RawLock::new(), inside: UnsafeCell::new(inside) }
    }

    pub fn lock(&self) -> Guard<'_, T> {
        self.raw.lock();
        Guard(self)
    }
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this thread has the lock.
        unsafe { &*self.0.inside.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above.
        unsafe { &mut *self.0.inside.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        self.0.raw.unlock();
    }
}

// ------------------------------------------------------------
// Critical sections
// ------------------------------------------------------------

// What `lock_count` says. The lowest bit is 0 if somebody has it, and how many
// wait is above the second, counted down from -1, as Windows has it. That's not
// counted here: it's one if there may be any.
const FREE: i32 = -1;
const HELD: i32 = -2;
const WAITED_FOR: i32 = -6;

/// This thread's number, as `owner` has it.
fn me() -> u64 {
    // SAFETY: the kernel made the thread's block.
    unsafe { (*nt::teb()).thread_id }
}

/// Its words, to be changed by several at once.
///
/// SAFETY, here and below: the caller's section, which stays while it's used.
unsafe fn words<'a>(section: *mut CriticalSection) -> (&'a AtomicU32, &'a AtomicU64) {
    unsafe { (AtomicU32::from_ptr((&raw mut (*section).lock_count).cast()), AtomicU64::from_ptr((&raw mut (*section).owner).cast())) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeCriticalSectionAndSpinCount(section: *mut CriticalSection, spins: u32) -> Status {
    let free = CriticalSection { spin_count: spins as u64 & 0xFF_FFFF, ..CriticalSection::FREE };
    unsafe { section.write(free) };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe { RtlInitializeCriticalSectionAndSpinCount(section, 0) }
}

/// The flags are about debugging, and the like.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeCriticalSectionEx(section: *mut CriticalSection, spins: u32, _flags: u32) -> Status {
    unsafe { RtlInitializeCriticalSectionAndSpinCount(section, spins) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlSetCriticalSectionSpinCount(section: *mut CriticalSection, spins: u32) -> u32 {
    unsafe { core::mem::replace(&mut (*section).spin_count, spins as u64 & 0xFF_FFFF) as u32 }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlEnterCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe {
        if RtlTryEnterCriticalSection(section) != 0 {
            return Status::SUCCESS;
        }
        let (count, owner) = words(section);
        spin(count, FREE as u32, SPINS.max((*section).spin_count as u32));
        while count.swap(WAITED_FOR as u32, Acquire) != FREE as u32 {
            wait_for(count, WAITED_FOR as u32);
        }
        owner.store(me(), Relaxed);
        (*section).recursion_count = 1;
    }
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlTryEnterCriticalSection(section: *mut CriticalSection) -> i32 {
    unsafe {
        let (count, owner) = words(section);
        // Only this thread can have made it its own.
        if owner.load(Relaxed) == me() {
            (*section).recursion_count += 1;
            return 1;
        }
        if count.compare_exchange(FREE as u32, HELD as u32, Acquire, Relaxed).is_err() {
            return 0;
        }
        owner.store(me(), Relaxed);
        (*section).recursion_count = 1;
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlLeaveCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe {
        (*section).recursion_count -= 1;
        if (*section).recursion_count == 0 {
            let (count, owner) = words(section);
            owner.store(0, Relaxed);
            let address = &raw const *count;
            if count.swap(FREE as u32, Release) == WAITED_FOR as u32 {
                wake(address, 1);
            }
        }
    }
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlDeleteCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe { RtlInitializeCriticalSection(section) }
}

// ------------------------------------------------------------
// SRW locks
// ------------------------------------------------------------

/// Somebody writes.
const WRITER: u32 = 1;
/// Somebody waits. New readers then wait as well, or a writer might never get
/// its turn.
const WAITING: u32 = 2;
/// One reader. The rest of the word counts them.
const READER: u32 = 4;

/// Of the lock's 8 bytes, which are zeros when it's free, the first four are
/// used.
///
/// SAFETY, here and below: the caller's lock.
unsafe fn srw<'a>(lock: *mut *mut c_void) -> &'a AtomicU32 {
    unsafe { AtomicU32::from_ptr(lock.cast()) }
}

/// Wait until it changes from `now`, having said that somebody does.
fn srw_wait(word: &AtomicU32, now: u32) {
    if now & WAITING != 0 || word.compare_exchange(now, now | WAITING, Relaxed, Relaxed).is_ok() {
        wait_for(word, now | WAITING);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlTryAcquireSRWLockExclusive(lock: *mut *mut c_void) -> u8 {
    let word = unsafe { srw(lock) };
    let now = word.load(Relaxed);
    (now & !WAITING == 0 && word.compare_exchange(now, now | WRITER, Acquire, Relaxed).is_ok()) as u8
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlAcquireSRWLockExclusive(lock: *mut *mut c_void) {
    let word = unsafe { srw(lock) };
    spin(word, 0, SPINS);
    loop {
        let now = word.load(Relaxed);
        if now & !WAITING != 0 {
            srw_wait(word, now);
        } else if word.compare_exchange_weak(now, now | WRITER, Acquire, Relaxed).is_ok() {
            return;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlReleaseSRWLockExclusive(lock: *mut *mut c_void) {
    let word = unsafe { srw(lock) };
    let address = &raw const *word;
    if word.swap(0, Release) & WAITING != 0 {
        wake(address, u32::MAX);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlTryAcquireSRWLockShared(lock: *mut *mut c_void) -> u8 {
    let word = unsafe { srw(lock) };
    let mut now = word.load(Relaxed);
    while now & (WRITER | WAITING) == 0 {
        match word.compare_exchange_weak(now, now + READER, Acquire, Relaxed) {
            Ok(_) => return 1,
            Err(other) => now = other,
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlAcquireSRWLockShared(lock: *mut *mut c_void) {
    let word = unsafe { srw(lock) };
    while unsafe { RtlTryAcquireSRWLockShared(lock) } == 0 {
        let now = word.load(Relaxed);
        // Nobody has it, but some are being woken: it's anyone's.
        if now == WAITING {
            if word.compare_exchange(now, now | READER, Acquire, Relaxed).is_ok() {
                return;
            }
        } else if now & (WRITER | WAITING) != 0 {
            srw_wait(word, now);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlReleaseSRWLockShared(lock: *mut *mut c_void) {
    let word = unsafe { srw(lock) };
    let address = &raw const *word;
    // The last to leave lets the others in. If somebody got in just before, it
    // does that as it leaves.
    if word.fetch_sub(READER, Release) == READER | WAITING && word.compare_exchange(WAITING, 0, Relaxed, Relaxed).is_ok() {
        wake(address, u32::MAX);
    }
}

// ------------------------------------------------------------
// Condition variables
// ------------------------------------------------------------

// The word counts how often it was woken. Who sleeps looks at it while still
// having the lock, so a wake after that isn't missed.

/// SAFETY, here and below: the caller's variable and lock.
unsafe fn sleep_on(variable: *mut *mut c_void, time: *const i64, unlock: impl FnOnce(), lock: impl FnOnce()) -> Status {
    let word = unsafe { srw(variable) };
    let now = word.load(Relaxed);
    unlock();
    let status = sleep(word, now, time);
    lock();
    status
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlSleepConditionVariableCS(
    variable: *mut *mut c_void,
    section: *mut CriticalSection,
    time: *const i64,
) -> Status {
    unsafe {
        sleep_on(
            variable,
            time,
            || _ = RtlLeaveCriticalSection(section),
            || _ = RtlEnterCriticalSection(section),
        )
    }
}

/// Flag 1 says that it has the lock to read.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlSleepConditionVariableSRW(
    variable: *mut *mut c_void,
    lock: *mut *mut c_void,
    time: *const i64,
    flags: u32,
) -> Status {
    unsafe {
        match flags {
            0 => sleep_on(variable, time, || RtlReleaseSRWLockExclusive(lock), || RtlAcquireSRWLockExclusive(lock)),
            1 => sleep_on(variable, time, || RtlReleaseSRWLockShared(lock), || RtlAcquireSRWLockShared(lock)),
            _ => Status::INVALID_PARAMETER,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlWakeConditionVariable(variable: *mut *mut c_void) {
    let word = unsafe { srw(variable) };
    word.fetch_add(1, Relaxed);
    wake(word, 1);
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlWakeAllConditionVariable(variable: *mut *mut c_void) {
    let word = unsafe { srw(variable) };
    word.fetch_add(1, Relaxed);
    wake(word, u32::MAX);
}

/// All three start as zeros: SRW locks, condition variables, and what's done
/// once.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeSRWLock(lock: *mut *mut c_void) {
    unsafe { *lock = null_mut() };
}

// ------------------------------------------------------------
// Waiting on any address
// ------------------------------------------------------------

/// SAFETY, here and below: the kernel checks the addresses.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlWaitOnAddress(address: *const c_void, value: *const c_void, size: u64, time: *const i64) -> Status {
    unsafe { NtVeloraWaitOnAddress(address, value, size, time) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlWakeAddressSingle(address: *const c_void) {
    unsafe { NtVeloraWake(address, 1) };
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlWakeAddressAll(address: *const c_void) {
    unsafe { NtVeloraWake(address, u32::MAX) };
}

// ------------------------------------------------------------
// Things to be done once
// ------------------------------------------------------------

// The lowest two bits say how far it is. Once it's done, the rest is what the
// program wants to keep with it.
const UNTOUCHED: u64 = 0;
const BEING_DONE: u64 = 1;
const DONE: u64 = 2;
/// It's being done, and others wait for that.
const AWAITED: u64 = 3;

const CHECK_ONLY: u32 = 1;
const FAILED: u32 = 4;

type Once = unsafe extern "system" fn(*mut u64, *mut c_void, *mut *mut c_void) -> i32;

/// PENDING if this thread is the one to do it, and then has to say when it's
/// done. (Doing it in several threads at once, for the first to win, isn't
/// there: flag 2.)
///
/// SAFETY, here and below: the caller's word, and room for the answer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlRunOnceBeginInitialize(once: *mut u64, flags: u32, context: *mut *mut c_void) -> Status {
    if flags & !CHECK_ONLY != 0 {
        return Status::INVALID_PARAMETER;
    }
    let word = unsafe { AtomicU64::from_ptr(once) };
    // Its lower half, which is what others sleep on.
    let half = unsafe { AtomicU32::from_ptr(once.cast()) };
    loop {
        let now = word.load(Acquire);
        if now & 3 == DONE {
            if !context.is_null() {
                unsafe { *context = (now & !3) as *mut c_void };
            }
            return Status::SUCCESS;
        }
        if flags & CHECK_ONLY != 0 {
            return Status::UNSUCCESSFUL;
        }
        match now & 3 {
            UNTOUCHED => {
                if word.compare_exchange(now, BEING_DONE, Acquire, Relaxed).is_ok() {
                    return Status::PENDING;
                }
            }
            BEING_DONE => _ = word.compare_exchange(BEING_DONE, AWAITED, Relaxed, Relaxed),
            _ => wait_for(half, AWAITED as u32),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlRunOnceComplete(once: *mut u64, flags: u32, context: *mut c_void) -> Status {
    let context = context as u64;
    if flags & !FAILED != 0 || context & 3 != 0 || flags & FAILED != 0 && context != 0 {
        return Status::INVALID_PARAMETER;
    }
    let word = unsafe { AtomicU64::from_ptr(once) };
    if !matches!(word.load(Relaxed), BEING_DONE | AWAITED) {
        return Status::UNSUCCESSFUL;
    }
    let new = if flags & FAILED != 0 { UNTOUCHED } else { context | DONE };
    if word.swap(new, Release) == AWAITED {
        wake(once.cast(), u32::MAX);
    }
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlRunOnceExecuteOnce(
    once: *mut u64,
    function: Once,
    argument: *mut c_void,
    context: *mut *mut c_void,
) -> Status {
    unsafe {
        let status = RtlRunOnceBeginInitialize(once, 0, context);
        if status != Status::PENDING {
            return status;
        }
        let mut kept = null_mut();
        if function(once, argument, &mut kept) == 0 {
            RtlRunOnceComplete(once, FAILED, null_mut());
            return Status::UNSUCCESSFUL;
        }
        let status = RtlRunOnceComplete(once, 0, kept);
        if !context.is_null() {
            *context = kept;
        }
        status
    }
}
