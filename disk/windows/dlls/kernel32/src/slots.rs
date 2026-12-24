// ============================================================
// slots.rs
// Slots with a value for each thread: the Tls functions, and the Fls ones,
// which also call a function when a slot's done with (see ntdll's fls.rs).
//
// The variables a compiler makes thread-local are something else: ntdll's
// loader.rs sees to those.
// ============================================================

use crate::ntdll::*;
use crate::{Bool, SetLastError, worked};
use core::ffi::c_void;
use core::ptr::null_mut;
use nt::heap::ZERO_MEMORY;
use nt::{TLS_MORE_SLOTS, TLS_SLOTS, error};

/// What FlsAlloc and TlsAlloc give when there's no slot left.
const NONE_LEFT: u32 = u32::MAX;

/// Where this thread's value for slot `index` is, or the error if there's no
/// such slot. The slots beyond the thread's block get their memory only if
/// `make`; without it they're all NULL, which is None here.
fn place(index: u32, make: bool) -> Result<Option<*mut *mut c_void>, u32> {
    let index = index as usize;
    // SAFETY: the kernel makes the thread's block, and `more` has room for all
    // of them.
    unsafe {
        let teb = nt::teb();
        if index < TLS_SLOTS {
            return Ok(Some((&raw mut (*teb).tls_slots).cast::<*mut c_void>().add(index)));
        }
        if index >= TLS_SLOTS + TLS_MORE_SLOTS {
            return Err(error::INVALID_PARAMETER);
        }
        if (*teb).tls_more_slots.is_null() {
            if !make {
                return Ok(None);
            }
            let size = (TLS_MORE_SLOTS * size_of::<*mut c_void>()) as u64;
            let more = RtlAllocateHeap((*nt::peb()).process_heap, ZERO_MEMORY, size);
            if more.is_null() {
                return Err(error::NOT_ENOUGH_MEMORY);
            }
            (*teb).tls_more_slots = more.cast();
        }
        Ok(Some((*teb).tls_more_slots.add(index - TLS_SLOTS)))
    }
}

/// The bits that say which slots are taken: the word slot `index`'s is in, and
/// the bit. (With more than one thread, changing them needs a lock.)
fn taken(index: u32) -> Option<(*mut u32, u32)> {
    let slot = index as usize;
    // SAFETY: the kernel makes the process's block, and both are within it.
    let word = unsafe {
        let peb = nt::peb();
        match slot.checked_sub(TLS_SLOTS) {
            None => (&raw mut (*peb).tls_taken).cast::<u32>().add(slot / 32),
            Some(more) if more < TLS_MORE_SLOTS => (&raw mut (*peb).tls_more_taken).cast::<u32>().add(more / 32),
            Some(_) => return None,
        }
    };
    Some((word, 1 << (slot % 32)))
}

#[unsafe(no_mangle)]
pub extern "system" fn TlsAlloc() -> u32 {
    // Not slot 0, which programs may take for none.
    for index in 1.. {
        let Some((word, bit)) = taken(index) else { break };
        // SAFETY: `taken` gives a word of the process's block, and `place` one
        // of this thread's slots.
        unsafe {
            if *word & bit != 0 {
                continue;
            }
            match place(index, true) {
                Ok(Some(value)) => *value = null_mut(),
                Ok(None) => {}
                Err(error) => {
                    SetLastError(error);
                    return NONE_LEFT;
                }
            }
            *word |= bit;
        }
        return index;
    }
    SetLastError(error::NO_MORE_ITEMS);
    NONE_LEFT
}

#[unsafe(no_mangle)]
pub extern "system" fn TlsFree(index: u32) -> Bool {
    // SAFETY: as in TlsAlloc.
    unsafe {
        match taken(index) {
            Some((word, bit)) if *word & bit != 0 => *word &= !bit,
            _ => {
                SetLastError(error::INVALID_PARAMETER);
                return 0;
            }
        }
    }
    1
}

/// NULL may be the value: then the last error is 0.
#[unsafe(no_mangle)]
pub extern "system" fn TlsGetValue(index: u32) -> *mut c_void {
    match place(index, false) {
        Ok(value) => {
            SetLastError(0);
            // SAFETY: one of this thread's slots.
            value.map_or(null_mut(), |value| unsafe { *value })
        }
        Err(error) => {
            SetLastError(error);
            null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn TlsSetValue(index: u32, value: *mut c_void) -> Bool {
    match place(index, true) {
        Ok(place) => {
            if let Some(place) = place {
                // SAFETY: one of this thread's slots.
                unsafe { *place = value };
            }
            1
        }
        Err(error) => {
            SetLastError(error);
            0
        }
    }
}

/// `callback`, which may be NULL, gets the value when the slot is freed or the
/// program ends, unless that's NULL.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn FlsAlloc(callback: *const c_void) -> u32 {
    let mut index = 0;
    // SAFETY: `index` is where it says, and the function the caller's.
    if worked(unsafe { RtlFlsAlloc(callback, &mut index) }) { index } else { NONE_LEFT }
}

#[unsafe(no_mangle)]
pub extern "system" fn FlsFree(index: u32) -> Bool {
    worked(RtlFlsFree(index)) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn FlsGetValue(index: u32) -> *mut c_void {
    let mut value = null_mut();
    // SAFETY: `value` is where it says.
    if worked(unsafe { RtlFlsGetValue(index, &mut value) }) {
        SetLastError(0);
    }
    value
}

#[unsafe(no_mangle)]
pub extern "system" fn FlsSetValue(index: u32, value: *mut c_void) -> Bool {
    worked(RtlFlsSetValue(index, value)) as Bool
}
