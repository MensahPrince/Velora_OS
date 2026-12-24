// ============================================================
// locks.rs
// The library's locks, for programs with several threads. All are critical
// sections, so a thread that has one can take it again.
// ============================================================

use crate::kernel32::{EnterCriticalSection, LeaveCriticalSection, TryEnterCriticalSection};
use core::cell::UnsafeCell;
use nt::CriticalSection;

pub struct Lock(UnsafeCell<CriticalSection>);

// SAFETY: it's a lock.
unsafe impl Sync for Lock {}

/// Whoever has this has the lock, until it's dropped.
pub struct Held<'a>(&'a Lock);

impl Lock {
    pub const fn new() -> Lock {
        Lock(UnsafeCell::new(CriticalSection::FREE))
    }

    // SAFETY, for these: a critical section stays where it is while it's used,
    // and only `_unlock` gives back what it hasn't taken.

    pub fn enter(&self) {
        unsafe { EnterCriticalSection(self.0.get()) }
    }

    pub fn leave(&self) {
        unsafe { LeaveCriticalSection(self.0.get()) }
    }

    pub fn hold(&self) -> Held<'_> {
        self.enter();
        Held(self)
    }

    /// Without waiting: None if another thread has it.
    pub fn try_hold(&self) -> Option<Held<'_>> {
        (unsafe { TryEnterCriticalSection(self.0.get()) } != 0).then_some(Held(self))
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// Something that only one thread at a time may use.
pub struct Locked<T> {
    lock: Lock,
    inside: UnsafeCell<T>,
}

// SAFETY: that's what the lock is for.
unsafe impl<T> Sync for Locked<T> {}

impl<T> Locked<T> {
    pub const fn new(inside: T) -> Locked<T> {
        Locked { lock: Lock::new(), inside: UnsafeCell::new(inside) }
    }

    /// `f` mustn't come back here, nor call the program.
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let _held = self.lock.hold();
        // SAFETY: only this thread has the lock.
        f(unsafe { &mut *self.inside.get() })
    }
}

/// Those that have numbers, which programs know a few of.
static NUMBERED: [Lock; 48] = [const { Lock::new() }; 48];
/// For ending the program.
pub const EXIT: usize = 8;
/// The first of those for the streams in `_iob`.
pub const STREAMS: usize = 16;

pub fn numbered(which: usize) -> &'static Lock {
    &NUMBERED[which]
}

#[unsafe(no_mangle)]
pub extern "C" fn _lock(which: i32) {
    if let Some(lock) = NUMBERED.get(which as usize) {
        lock.enter();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _unlock(which: i32) {
    if let Some(lock) = NUMBERED.get(which as usize) {
        lock.leave();
    }
}
