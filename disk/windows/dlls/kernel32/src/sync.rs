// ============================================================
// sync.rs
// What threads wait for: events, mutexes and semaphores, which are the
// kernel's and have handles, and may have names, by which other programs open
// them. And the locks in a program's own memory, which are ntdll's: most just
// are its functions, by the names in build.rs.
//
// SAFETY, for all of these: pointers are the caller's. The kernel checks those
// it's given.
// ============================================================

use crate::ntdll::*;
use crate::open::Security;
use crate::path::{narrow, units, wide};
use crate::{Bool, SetLastError, worked};
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr::{null, null_mut};
use nt::{CriticalSection, Handle, ObjectAttributes, Status, UnicodeString, error};

const INFINITE: u32 = u32::MAX;
const WAIT_FAILED: u32 = u32::MAX;
/// EVENT_ALL_ACCESS and the others: Velora gives every right that there is.
const EVERYTHING: u32 = 0x1F_0003;

/// A lock of kernel32's own.
pub struct Lock(core::cell::UnsafeCell<*mut c_void>);

// SAFETY: it's a lock.
unsafe impl Sync for Lock {}

impl Lock {
    pub const fn new() -> Lock {
        Lock(core::cell::UnsafeCell::new(null_mut()))
    }

    /// Nobody else is in here while `f` runs, which mustn't come back.
    pub fn with<R>(&self, f: impl FnOnce() -> R) -> R {
        // SAFETY: it's there for good.
        unsafe {
            RtlAcquireSRWLockExclusive(self.0.get());
            let result = f();
            RtlReleaseSRWLockExclusive(self.0.get());
            result
        }
    }
}

/// A time to wait, as the kernel has it: in units of 100 ns, and negative
/// because it's from now on. None if it's for ever.
pub fn length(milliseconds: u32) -> Option<i64> {
    (milliseconds != INFINITE).then_some(-(milliseconds as i64) * 10_000)
}

/// Where it is, or NULL for ever.
pub fn at(time: &Option<i64>) -> *const i64 {
    time.as_ref().map_or(null(), |time| time)
}

// ------------------------------------------------------------
// Those with handles
// ------------------------------------------------------------

/// Do something with the OBJECT_ATTRIBUTES for `name` (empty: none). NULL, with
/// the last error, if there can't be one of that name, or it's what `f` says.
fn object(name: &[u16], inherit: bool, f: impl FnOnce(*const ObjectAttributes, *mut Handle) -> Status) -> Handle {
    const LONGEST: usize = 260;
    // Everyone's on a computer, or one user's. Here it's always the user's.
    let start = ["Global\\", "Local\\"].map(units).into_iter().find(|start| name.starts_with(start));
    let mut name: Vec<u16> = name[start.map_or(0, |start| start.len())..].to_vec();
    if name.contains(&(b'\\' as u16)) {
        SetLastError(error::PATH_NOT_FOUND);
        return null_mut();
    }
    if name.len() > LONGEST {
        worked(Status::NAME_TOO_LONG);
        return null_mut();
    }
    let length = name.len() as u16 * 2;
    let string = UnicodeString { length, maximum_length: length, buffer: name.as_mut_ptr() };
    const INHERIT: u32 = 0x02;
    const OPEN_IF: u32 = 0x80;
    let attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root: null_mut(),
        name: if name.is_empty() { null() } else { &string },
        attributes: OPEN_IF | if inherit { INHERIT } else { 0 },
        security: null(),
        quality: null(),
    };
    let mut handle = null_mut();
    let status = f(&attributes, &mut handle);
    // That it was there already is told, though it worked.
    SetLastError(RtlNtStatusToDosError(status));
    if status.worked() || status == Status::OBJECT_NAME_EXISTS { handle } else { null_mut() }
}

fn create_event(security: *const Security, stays: bool, set: bool, name: &[u16]) -> Handle {
    let kind = !stays as u32;
    object(name, unsafe { Security::inherits(security) }, |object, handle| unsafe {
        NtCreateEvent(handle, EVERYTHING, object, kind, set as u8)
    })
}

fn create_mutex(security: *const Security, taken: bool, name: &[u16]) -> Handle {
    object(name, unsafe { Security::inherits(security) }, |object, handle| unsafe {
        NtCreateMutant(handle, EVERYTHING, object, taken as u8)
    })
}

fn create_semaphore(security: *const Security, count: i32, most: i32, name: &[u16]) -> Handle {
    object(name, unsafe { Security::inherits(security) }, |object, handle| unsafe {
        NtCreateSemaphore(handle, EVERYTHING, object, count, most)
    })
}

type Open = unsafe extern "system" fn(*mut Handle, u32, *const ObjectAttributes) -> Status;

fn open(real: Open, inherit: Bool, name: &[u16]) -> Handle {
    if name.is_empty() {
        SetLastError(error::INVALID_PARAMETER);
        return null_mut();
    }
    object(name, inherit != 0, |object, handle| unsafe { real(handle, EVERYTHING, object) })
}

/// Make a function twice, as `both` does for paths. The name isn't always the
/// last argument, so there are those before it and those after it.
macro_rules! named {
    ($($wide:ident, $narrow:ident ($($before:ident: $kind:ty),*; $name:ident $(; $($after:ident: $other:ty),*)?) $body:block)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $wide($($before: $kind,)* $name: *const u16 $($(, $after: $other)*)?) -> Handle {
            let $name = &unsafe { wide($name) }[..];
            $body
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $narrow($($before: $kind,)* $name: *const u8 $($(, $after: $other)*)?) -> Handle {
            let $name = &unsafe { narrow($name) }[..];
            $body
        }
    )*};
}

named! {
    CreateEventW, CreateEventA(security: *const Security, stays: Bool, set: Bool; name) {
        create_event(security, stays != 0, set != 0, name)
    }
    CreateEventExW, CreateEventExA(security: *const Security; name; flags: u32, _access: u32) {
        create_event(security, flags & 1 != 0, flags & 2 != 0, name)
    }
    CreateMutexW, CreateMutexA(security: *const Security, taken: Bool; name) {
        create_mutex(security, taken != 0, name)
    }
    CreateMutexExW, CreateMutexExA(security: *const Security; name; flags: u32, _access: u32) {
        create_mutex(security, flags & 1 != 0, name)
    }
    CreateSemaphoreW, CreateSemaphoreA(security: *const Security, count: i32, most: i32; name) {
        create_semaphore(security, count, most, name)
    }
    CreateSemaphoreExW, CreateSemaphoreExA(security: *const Security, count: i32, most: i32; name; _flags: u32, _access: u32) {
        create_semaphore(security, count, most, name)
    }
    OpenEventW, OpenEventA(_access: u32, inherit: Bool; name) { open(NtOpenEvent, inherit, name) }
    OpenMutexW, OpenMutexA(_access: u32, inherit: Bool; name) { open(NtOpenMutant, inherit, name) }
    OpenSemaphoreW, OpenSemaphoreA(_access: u32, inherit: Bool; name) { open(NtOpenSemaphore, inherit, name) }
}

#[unsafe(no_mangle)]
pub extern "system" fn SetEvent(event: Handle) -> Bool {
    worked(unsafe { NtSetEvent(event, null_mut()) }) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn ResetEvent(event: Handle) -> Bool {
    worked(unsafe { NtResetEvent(event, null_mut()) }) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn PulseEvent(event: Handle) -> Bool {
    worked(unsafe { NtPulseEvent(event, null_mut()) }) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn ReleaseMutex(mutex: Handle) -> Bool {
    worked(unsafe { NtReleaseMutant(mutex, null_mut()) }) as Bool
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn ReleaseSemaphore(semaphore: Handle, count: i32, before: *mut i32) -> Bool {
    worked(unsafe { NtReleaseSemaphore(semaphore, count, before) }) as Bool
}

/// What a wait gives: which object it was, that one was abandoned, or that the
/// time is up. All of those are as the kernel has them.
fn waited(status: Status) -> u32 {
    match status.0 {
        0..=0x102 => status.0,
        _ => {
            worked(status);
            WAIT_FAILED
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn WaitForSingleObject(object: Handle, milliseconds: u32) -> u32 {
    waited(unsafe { NtWaitForSingleObject(object, 0, at(&length(milliseconds))) })
}

/// Nothing calls functions in a thread that waits, so it's the same whether it
/// lets them.
#[unsafe(no_mangle)]
pub extern "system" fn WaitForSingleObjectEx(object: Handle, milliseconds: u32, _alertable: Bool) -> u32 {
    WaitForSingleObject(object, milliseconds)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn WaitForMultipleObjects(count: u32, objects: *const Handle, all: Bool, milliseconds: u32) -> u32 {
    waited(unsafe { NtWaitForMultipleObjects(count, objects, (all == 0) as u32, 0, at(&length(milliseconds))) })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn WaitForMultipleObjectsEx(
    count: u32,
    objects: *const Handle,
    all: Bool,
    milliseconds: u32,
    _alertable: Bool,
) -> u32 {
    unsafe { WaitForMultipleObjects(count, objects, all, milliseconds) }
}

// ------------------------------------------------------------
// Those in the program's memory
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "system" fn InitializeCriticalSectionAndSpinCount(section: *mut CriticalSection, spins: u32) -> Bool {
    worked(unsafe { RtlInitializeCriticalSectionAndSpinCount(section, spins) }) as Bool
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn InitializeCriticalSectionEx(section: *mut CriticalSection, spins: u32, _flags: u32) -> Bool {
    unsafe { InitializeCriticalSectionAndSpinCount(section, spins) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn SleepConditionVariableCS(
    variable: *mut *mut c_void,
    section: *mut CriticalSection,
    milliseconds: u32,
) -> Bool {
    worked(unsafe { RtlSleepConditionVariableCS(variable, section, at(&length(milliseconds))) }) as Bool
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn SleepConditionVariableSRW(
    variable: *mut *mut c_void,
    lock: *mut *mut c_void,
    milliseconds: u32,
    flags: u32,
) -> Bool {
    worked(unsafe { RtlSleepConditionVariableSRW(variable, lock, at(&length(milliseconds)), flags) }) as Bool
}

/// If it fails, the last error is the function's own.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn InitOnceExecuteOnce(
    once: *mut u64,
    function: *const c_void,
    argument: *mut c_void,
    context: *mut *mut c_void,
) -> Bool {
    unsafe { RtlRunOnceExecuteOnce(once, function, argument, context) }.worked() as Bool
}

/// `pending`: whether it's for this thread to do, and to say so with
/// InitOnceComplete.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn InitOnceBeginInitialize(
    once: *mut u64,
    flags: u32,
    pending: *mut Bool,
    context: *mut *mut c_void,
) -> Bool {
    let status = unsafe { RtlRunOnceBeginInitialize(once, flags, context) };
    if status != Status::PENDING && !worked(status) {
        return 0;
    }
    unsafe { *pending = (status == Status::PENDING) as Bool };
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn InitOnceComplete(once: *mut u64, flags: u32, context: *mut c_void) -> Bool {
    worked(unsafe { RtlRunOnceComplete(once, flags, context) }) as Bool
}
