// ============================================================
// fls.rs
// Fiber-local storage: slots for values, each with a function that's called
// with the value when the slot is freed or the program ends. C libraries keep
// what they have for each thread in one. (A fiber is a thread that takes turns
// with others by itself. Velora has none, so it's as good as one per thread.)
// ============================================================

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::null_mut;
use nt::Status;

type Callback = Option<unsafe extern "system" fn(*mut c_void)>;

/// One more than the highest slot there can be, as on Windows.
const MOST: usize = 4080;

struct Global(UnsafeCell<Vec<Option<Callback>>>);
// SAFETY: a process has one thread. (When it can have more, this needs a lock.)
unsafe impl Sync for Global {}
/// The slots that are taken, and their functions. The first never is: 0 is no
/// slot.
static SLOTS: Global = Global(UnsafeCell::new(Vec::new()));

/// Look at or change them. `f` mustn't call a slot's function, which may come
/// back here.
fn slots<R>(f: impl FnOnce(&mut Vec<Option<Callback>>) -> R) -> R {
    // SAFETY: one thread, and `f` doesn't get here again.
    f(unsafe { &mut *SLOTS.0.get() })
}

/// The same for this thread's values.
fn values<R>(f: impl FnOnce(&mut Vec<*mut c_void>) -> R) -> R {
    // SAFETY: as above. Only this puts anything in that field.
    unsafe {
        let place = &raw mut (*nt::teb()).fls_values;
        if (*place).is_null() {
            *place = Box::into_raw(Box::new(Vec::<*mut c_void>::new())).cast();
        }
        f(&mut *(*place).cast())
    }
}

fn value(index: usize) -> *mut c_void {
    values(|values| values.get(index).copied().unwrap_or(null_mut()))
}

fn set_value(index: usize, value: *mut c_void) {
    values(|values| {
        if values.len() <= index {
            values.resize(index + 1, null_mut());
        }
        values[index] = value;
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlFlsAlloc(callback: Callback, index: *mut u32) -> Status {
    let found = slots(|slots| {
        let free = (1..slots.len()).find(|&i| slots[i].is_none()).unwrap_or(slots.len().max(1));
        if free >= MOST {
            return None;
        }
        if free >= slots.len() {
            slots.resize(free + 1, None);
        }
        slots[free] = Some(callback);
        Some(free as u32)
    });
    let Some(found) = found else { return Status::NO_MEMORY };
    // SAFETY: the caller's.
    unsafe { *index = found };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlFlsFree(index: u32) -> Status {
    let index = index as usize;
    let Some(callback) = slots(|slots| slots.get(index).copied().flatten()) else { return Status::INVALID_PARAMETER };
    let value = value(index);
    if let Some(callback) = callback
        && !value.is_null()
    {
        // SAFETY: that's what the program gave it for.
        unsafe { callback(value) };
    }
    set_value(index, null_mut());
    slots(|slots| slots[index] = None);
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlFlsGetValue(index: u32, found: *mut *mut c_void) -> Status {
    if index == 0 || index as usize >= MOST {
        return Status::INVALID_PARAMETER;
    }
    // SAFETY: the caller's.
    unsafe { *found = value(index as usize) };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlFlsSetValue(index: u32, value: *mut c_void) -> Status {
    if index == 0 || index as usize >= MOST {
        return Status::INVALID_PARAMETER;
    }
    set_value(index as usize, value);
    Status::SUCCESS
}

/// The program ends: call the functions of the slots that have values.
pub fn end() {
    // One may set another's value, or free it, so this looks each time.
    let mut index = 1;
    while let Some(callback) = slots(|slots| slots.get(index).copied()) {
        let value = value(index);
        if let Some(Some(callback)) = callback
            && !value.is_null()
        {
            set_value(index, null_mut());
            // SAFETY: as in RtlFlsFree.
            unsafe { callback(value) };
        }
        index += 1;
    }
}
