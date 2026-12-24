// ============================================================
// locks.rs
// Critical sections: locks that the thread that has one can take again.
//
// A process has one thread so far, so there's never anyone to wait for, and
// these only count. With more, taking one has to wait.
// ============================================================

use core::ffi::c_void;
use core::ptr::null_mut;
use nt::Status;

/// RTL_CRITICAL_SECTION. Programs have these in their own memory.
#[repr(C)]
pub struct CriticalSection {
    debug: *mut c_void,
    /// -1 if nobody has it.
    lock_count: i32,
    recursion_count: i32,
    owner: *mut c_void,
    semaphore: *mut c_void,
    spin_count: u64,
}

const _: () = assert!(size_of::<CriticalSection>() == 40);

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeCriticalSectionAndSpinCount(section: *mut CriticalSection, spins: u32) -> Status {
    let free = CriticalSection {
        debug: null_mut(),
        lock_count: -1,
        recursion_count: 0,
        owner: null_mut(),
        semaphore: null_mut(),
        spin_count: spins as u64,
    };
    // SAFETY: the caller's, as in all of these.
    unsafe { section.write(free) };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlInitializeCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe { RtlInitializeCriticalSectionAndSpinCount(section, 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlEnterCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe { RtlTryEnterCriticalSection(section) };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlTryEnterCriticalSection(section: *mut CriticalSection) -> i32 {
    unsafe {
        (*section).lock_count = -2; // as Windows has it when nobody waits
        (*section).recursion_count += 1;
        (*section).owner = nt::teb().cast(); // threads have no numbers yet
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlLeaveCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe {
        (*section).recursion_count -= 1;
        if (*section).recursion_count == 0 {
            (*section).lock_count = -1;
            (*section).owner = null_mut();
        }
    }
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlDeleteCriticalSection(section: *mut CriticalSection) -> Status {
    unsafe { RtlInitializeCriticalSection(section) }
}
