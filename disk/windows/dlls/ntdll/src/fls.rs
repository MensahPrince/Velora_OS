// ============================================================
// fls.rs
// Fiber-local storage: slots for values, each with a function that's called
// with the value when the slot is freed, or the thread or the program ends. C
// libraries keep what they have for each thread in one. (A fiber is a thread
// that takes turns with others by itself. Velora has none, so it's as good as
// one per thread.)
//
// Only its own thread sets a thread's values, but freeing a slot looks at
// everyone's. So a value, once it has a place, never moves.
// ============================================================

use crate::locks::Lock;
use crate::threads;
use alloc::alloc::{alloc_zeroed, dealloc};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::AtomicPtr;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use nt::{Status, Teb};

type Callback = Option<unsafe extern "system" fn(*mut c_void)>;

/// One more than the highest slot there can be, as on Windows.
const MOST: usize = 4080;

/// The slots that are taken, and their functions. The first never is: 0 is no
/// slot.
static SLOTS: Lock<Vec<Option<Callback>>> = Lock::new(Vec::new());

/// The other threads are being ended, by `f`: nobody may be left with the
/// slots in their hands.
pub fn with_slots_free<R>(f: impl FnOnce() -> R) -> R {
    let _slots = SLOTS.lock();
    f()
}

/// So many values are together, made when the first of them is set.
const CHUNK: usize = 64;
type Chunk = [AtomicPtr<c_void>; CHUNK];
/// What a thread's block points at, once it has any.
type Chunks = [AtomicPtr<Chunk>; MOST.div_ceil(CHUNK)];

/// What `place` points at, made of zeros if it's nothing yet and `make`.
fn inside<T>(place: &AtomicPtr<T>, make: bool) -> Option<&T> {
    let mut found = place.load(Acquire);
    if found.is_null() && make {
        // SAFETY: neither of the two that this is for is of no size.
        found = unsafe { alloc_zeroed(Layout::new::<T>()) }.cast();
        place.store(found, Release);
    }
    // SAFETY: only this puts anything there, and zeros are NULLs.
    unsafe { found.as_ref() }
}

/// Where the thread with that block has its value for slot `index`. `make` is
/// only for the thread itself.
///
/// SAFETY: the block has to stay until it's done with.
unsafe fn place<'a>(teb: *mut Teb, index: usize, make: bool) -> Option<&'a AtomicPtr<c_void>> {
    let chunks = unsafe { AtomicPtr::<Chunks>::from_ptr((&raw mut (*teb).fls_values).cast()) };
    let chunk = inside(&inside(chunks, make)?[index / CHUNK], make)?;
    Some(&chunk[index % CHUNK])
}

/// This thread's.
fn own(index: usize, make: bool) -> Option<&'static AtomicPtr<c_void>> {
    // SAFETY: a thread's block is there as long as it runs.
    unsafe { place(nt::teb(), index, make) }
}

/// Take this thread's value out.
fn take(index: usize) -> *mut c_void {
    own(index, false).map_or(null_mut(), |place| place.swap(null_mut(), Relaxed))
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlFlsAlloc(callback: Callback, index: *mut u32) -> Status {
    let found = {
        let mut slots = SLOTS.lock();
        let free = (1..slots.len()).find(|&i| slots[i].is_none()).unwrap_or(slots.len().max(1));
        if free >= MOST {
            return Status::NO_MEMORY;
        }
        if free >= slots.len() {
            slots.resize(free + 1, None);
        }
        slots[free] = Some(callback);
        free as u32
    };
    // SAFETY: the caller's.
    unsafe { *index = found };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlFlsFree(index: u32) -> Status {
    let index = index as usize;
    let callback = {
        let mut slots = SLOTS.lock();
        // It stays taken until everyone's value is gone, but nobody else calls
        // its function any more.
        match slots.get_mut(index) {
            Some(Some(callback)) => callback.take(),
            _ => return Status::INVALID_PARAMETER,
        }
    };
    let me = nt::teb();
    let mut values = Vec::new();
    threads::each(|teb| {
        // SAFETY: threads that run have their blocks.
        if teb != me
            && let Some(place) = unsafe { place(teb, index, false) }
        {
            values.push(place.swap(null_mut(), Relaxed));
        }
    });
    values.push(own(index, false).map_or(null_mut(), |place| place.load(Relaxed)));
    if let Some(callback) = callback {
        for value in values.into_iter().filter(|value| !value.is_null()) {
            // SAFETY: that's what the program gave it for.
            unsafe { callback(value) };
        }
    }
    take(index);
    SLOTS.lock()[index] = None;
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlFlsGetValue(index: u32, found: *mut *mut c_void) -> Status {
    if index == 0 || index as usize >= MOST {
        return Status::INVALID_PARAMETER;
    }
    // SAFETY: the caller's.
    unsafe { *found = own(index as usize, false).map_or(null_mut(), |place| place.load(Relaxed)) };
    Status::SUCCESS
}

#[unsafe(no_mangle)]
pub extern "system" fn RtlFlsSetValue(index: u32, value: *mut c_void) -> Status {
    if index == 0 || index as usize >= MOST {
        return Status::INVALID_PARAMETER;
    }
    match own(index as usize, !value.is_null()) {
        Some(place) => place.store(value, Relaxed),
        None if value.is_null() => {}
        None => return Status::NO_MEMORY,
    }
    Status::SUCCESS
}

/// The thread ends, or the program: call the functions of the slots that this
/// thread has values in.
pub fn end() {
    // One may set another's value, or free it, so this looks each time.
    let mut index = 1;
    loop {
        let Some(callback) = SLOTS.lock().get(index).copied() else { return };
        if let Some(Some(callback)) = callback {
            let value = take(index);
            if !value.is_null() {
                // SAFETY: as in RtlFlsFree.
                unsafe { callback(value) };
            }
        }
        index += 1;
    }
}

/// The thread has ended, and is off the list of those there are: free where
/// its values were.
pub fn free_values() {
    // SAFETY: `inside` made them, and nobody else looks at them now.
    unsafe {
        let chunks = core::mem::replace(&mut (*nt::teb()).fls_values, null_mut()).cast::<Chunks>();
        let Some(all) = chunks.as_ref() else { return };
        for chunk in all.iter().map(|chunk| chunk.load(Relaxed)).filter(|chunk| !chunk.is_null()) {
            dealloc(chunk.cast(), Layout::new::<Chunk>());
        }
        dealloc(chunks.cast(), Layout::new::<Chunks>());
    }
}
