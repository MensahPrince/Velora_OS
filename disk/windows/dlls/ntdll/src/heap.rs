// ============================================================
// heap.rs
// The heaps: what HeapAlloc, and so malloc, is made of. This DLL uses the
// process's own heap as well, for its Vecs.
//
// A heap is made of segments: addresses reserved at once, given memory from
// the bottom up as it's needed. A segment is filled with chunks, one right
// after the other, each beginning with a header. Those not in use are in
// lists by size, and two are never next to each other: they become one. Each
// segment ends in a header that's always in use, so nothing looks past it.
//
// A block of half a megabyte or more is no part of that. It gets memory of
// its own, which goes back to the system when it's freed.
//
// A chunk in use says which heap's it is, so a pointer that isn't a block's,
// is another heap's or was freed already is refused, not believed. That
// catches mistakes. It's no defence against a program that means harm, which
// only has itself to harm.
//
// Nearly all of this is `unsafe`: it's what makes memory safe to use for
// others. What it counts on is only that the heap's own headers are as it
// left them.
// ============================================================

use crate::calls::{NtAllocateVirtualMemory, NtFreeVirtualMemory};
use crate::errors::{RtlNtStatusToDosError, RtlSetLastWin32Error};
use crate::locks::RawLock;
use crate::message::give_up;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use nt::heap::{CREATE_ENABLE_EXECUTE, NO_SERIALIZE, REALLOC_IN_PLACE_ONLY, ZERO_MEMORY};
use nt::{Handle, Status, THIS_PROCESS, mem, page};

const ALIGNMENT: u64 = 16;
const PAGE: u64 = 0x1000;
/// Segments start at multiples of this, as all reserved memory does.
const GRANULARITY: u64 = 0x1_0000;
/// Blocks from here on get memory of their own.
const LARGE: u64 = 0x8_0000;
/// Memory is added to a segment this much at a time.
const STEP: u64 = 0x4_0000;
/// The size of the first segment. Each is twice the last, up to the most.
const SEGMENT: u64 = 0x40_0000;
const SEGMENT_MOST: u64 = 0x400_0000;
/// More than there are addresses for.
const TOO_MUCH: u64 = 0x7FFF_FFFF_0000;

#[repr(C)]
struct Chunk {
    /// Of all of it, with this header. The lowest bits are the flags below.
    size: u64,
    /// How much of its end the program didn't ask for.
    unused: u32,
    /// Whose it is, if it's in use.
    mark: u32,
    // Only in one that's free, and then its size is in its last 8 bytes too.
    next: *mut Chunk,
    previous: *mut Chunk,
}

const USED: u64 = 1;
const BEFORE_USED: u64 = 2;
const IS_LARGE: u64 = 4;
const FLAGS: u64 = 15;
/// How much of a chunk isn't the program's.
const HEADER: u64 = 16;
/// A free chunk has to have room for all of the above.
const SMALLEST: u64 = 48;

/// At the start of a segment, except the first, where the heap is before it.
#[repr(C, align(16))]
struct Segment {
    next: *mut Segment,
    /// How far it has memory, and how far it could.
    committed: *mut u8,
    end: *mut u8,
}

/// Before the chunk of a large block.
#[repr(C, align(16))]
struct Large {
    next: *mut Large,
    previous: *mut Large,
}

/// Lists for each size up to 1008 bytes, and then four for each doubling.
const EXACT: usize = 64;
const LISTS: usize = EXACT + 4 * 11;

/// What a program's handle is the address of: the start of the memory its
/// first segment is in, which is zeros to begin with.
#[repr(C, align(16))]
struct Heap {
    magic: u32,
    flags: u32,
    /// Zeros are one that's free.
    lock: RawLock,
    /// Only for whoever has that.
    inside: Inside,
}

struct Inside {
    flags: u32,
    /// It can't get more than its first segment.
    fixed: bool,
    next_segment: u64,
    /// The first is the last in this list.
    segments: *mut Segment,
    large: *mut Large,
    /// A bit for each list with something in it.
    filled: [u64; 2],
    lists: [*mut Chunk; LISTS],
}

const MAGIC: u32 = u32::from_le_bytes(*b"Heap");

fn failed(status: Status) {
    RtlSetLastWin32Error(RtlNtStatusToDosError(status));
}

unsafe fn get_memory(mut address: *mut u8, mut size: u64, kind: u32, heap_flags: u32) -> *mut u8 {
    let protection = if heap_flags & CREATE_ENABLE_EXECUTE != 0 { page::EXECUTE_READWRITE } else { page::READWRITE };
    let status = unsafe { NtAllocateVirtualMemory(THIS_PROCESS, &mut address, 0, &mut size, kind, protection) };
    if status.worked() { address } else { null_mut() }
}

unsafe fn give_back(mut address: *mut u8) {
    let mut size = 0;
    unsafe { NtFreeVirtualMemory(THIS_PROCESS, &mut address, &mut size, mem::RELEASE) };
}

/// Whose a chunk at `chunk` is, as one number. (The heap and its inside are
/// in the same 64 KiB, so either will do.)
fn mark_of<T>(heap: *const T, chunk: *const Chunk) -> u32 {
    ((heap as u64 >> 16) as u32).wrapping_mul(31) ^ (chunk as u64 >> 4) as u32 ^ 0x5A17_C0DE
}

/// Which list a chunk of `size` goes in.
fn list_of(size: u64) -> usize {
    if size < EXACT as u64 * ALIGNMENT {
        return (size / ALIGNMENT) as usize;
    }
    let top = size.ilog2() as usize; // 10 or more
    let list = EXACT + (top - 10) * 4 + (size >> (top - 2) & 3) as usize;
    list.min(LISTS - 1)
}

/// The chunk that a block of `asked` needs.
fn chunk_size(asked: u64) -> u64 {
    (asked + HEADER).next_multiple_of(ALIGNMENT).max(SMALLEST)
}

impl Chunk {
    unsafe fn size(this: *const Chunk) -> u64 {
        unsafe { (*this).size & !FLAGS }
    }

    /// What's `size` further on.
    unsafe fn after(this: *const Chunk, size: u64) -> *mut Chunk {
        unsafe { this.byte_add(size as usize).cast_mut() }
    }

    unsafe fn block(this: *mut Chunk) -> *mut u8 {
        unsafe { this.byte_add(HEADER as usize).cast() }
    }

    /// How much of it the program asked for.
    unsafe fn asked(this: *const Chunk) -> u64 {
        unsafe { Chunk::size(this) - HEADER - (*this).unused as u64 }
    }

    /// The size in the last 8 bytes of the free chunk that ends at `this`.
    unsafe fn size_before(this: *const Chunk) -> u64 {
        unsafe { *this.cast::<u64>().sub(1) }
    }
}

impl Inside {
    // ----- The lists of free chunks -----

    unsafe fn put_in_list(&mut self, chunk: *mut Chunk) {
        unsafe {
            let list = list_of(Chunk::size(chunk));
            let next = self.lists[list];
            (*chunk).previous = null_mut();
            (*chunk).next = next;
            if !next.is_null() {
                (*next).previous = chunk;
            }
            self.lists[list] = chunk;
            self.filled[list / 64] |= 1 << (list % 64);
        }
    }

    unsafe fn take_from_list(&mut self, chunk: *mut Chunk) {
        unsafe {
            let list = list_of(Chunk::size(chunk));
            let (next, previous) = ((*chunk).next, (*chunk).previous);
            if !next.is_null() {
                (*next).previous = previous;
            }
            if !previous.is_null() {
                (*previous).next = next;
                return;
            }
            self.lists[list] = next;
            if next.is_null() {
                self.filled[list / 64] &= !(1 << (list % 64));
            }
        }
    }

    /// A free chunk of at least `size`, still in its list.
    unsafe fn find(&self, size: u64) -> Option<*mut Chunk> {
        let list = list_of(size);
        // In this list some may be too small, in the later ones none is.
        let mut chunk = self.lists[list];
        while !chunk.is_null() {
            unsafe {
                if Chunk::size(chunk) >= size {
                    return Some(chunk);
                }
                chunk = (*chunk).next;
            }
        }
        let mut from = list + 1;
        while from < LISTS {
            let filled = self.filled[from / 64] >> (from % 64);
            if filled != 0 {
                return Some(self.lists[from + filled.trailing_zeros() as usize]);
            }
            from = (from / 64 + 1) * 64;
        }
        None
    }

    /// Make `size` bytes at `chunk` a free chunk, together with any free one
    /// on either side. `before_used` says whether the one before it isn't.
    unsafe fn make_free(&mut self, mut chunk: *mut Chunk, mut size: u64, before_used: bool) -> *mut Chunk {
        unsafe {
            let next = Chunk::after(chunk, size);
            if (*next).size & USED == 0 {
                self.take_from_list(next);
                size += Chunk::size(next);
            }
            if !before_used {
                let before = Chunk::size_before(chunk);
                (*chunk).mark = 0; // this header is now in the middle of one
                chunk = chunk.byte_sub(before as usize);
                self.take_from_list(chunk);
                size += before;
            }
            (*chunk).size = size | BEFORE_USED; // or it would have been joined to that
            (*chunk).mark = 0;
            let next = Chunk::after(chunk, size);
            *next.cast::<u64>().sub(1) = size;
            (*next).size &= !BEFORE_USED;
            self.put_in_list(chunk);
            chunk
        }
    }

    /// Put into use `size` of the `have` bytes at `chunk`, which is in no
    /// list, and give back the rest if that's enough for a chunk.
    unsafe fn put_to_use(&mut self, chunk: *mut Chunk, have: u64, mut size: u64, asked: u64) {
        unsafe {
            if have - size < SMALLEST {
                size = have;
                (*Chunk::after(chunk, size)).size |= BEFORE_USED;
            }
            (*chunk).size = size | USED | ((*chunk).size & BEFORE_USED);
            (*chunk).unused = (size - HEADER - asked) as u32;
            (*chunk).mark = mark_of(self, chunk);
            if have > size {
                self.make_free(Chunk::after(chunk, size), have - size, true);
            }
        }
    }

    // ----- Segments -----

    unsafe fn add_segment(&mut self, segment: *mut Segment) {
        unsafe {
            (*segment).next = self.segments;
            self.segments = segment;
            let (chunk, end) = (Segment::first(segment), Segment::last(segment));
            (*end).size = USED;
            self.make_free(chunk, end as u64 - chunk as u64, true);
        }
    }

    /// Add memory to a segment, enough for a free chunk of `size`.
    unsafe fn extend(&mut self, segment: *mut Segment, mut size: u64) -> bool {
        unsafe {
            let end = Segment::last(segment);
            let before_used = (*end).size & BEFORE_USED != 0;
            if !before_used {
                // That much is there. It isn't enough, or it'd have been found.
                size -= Chunk::size_before(end);
            }
            let committed = (*segment).committed;
            let left = (*segment).end as u64 - committed as u64;
            let needed = size.next_multiple_of(PAGE);
            if needed > left {
                return false;
            }
            let more = needed.max(STEP.min(left));
            if get_memory(committed, more, mem::COMMIT, self.flags).is_null() {
                return false;
            }
            (*segment).committed = committed.add(more as usize);
            (*Segment::last(segment)).size = USED;
            self.make_free(end, more, before_used);
            true
        }
    }

    /// Get memory for a chunk of `size`.
    unsafe fn grow(&mut self, size: u64) -> bool {
        unsafe {
            let mut segment = self.segments;
            while !segment.is_null() {
                if self.extend(segment, size) {
                    return true;
                }
                segment = (*segment).next;
            }
            if self.fixed {
                return false;
            }
            // Room for the largest chunk there is, whatever the headers take.
            let commit = (size + PAGE).next_multiple_of(STEP);
            let Some(segment) = Segment::new(self.next_segment, commit, self.flags, 0) else { return false };
            self.next_segment = (self.next_segment * 2).min(SEGMENT_MOST);
            self.add_segment(segment);
            true
        }
    }

    /// If `chunk`, which is free, is all there is in a segment that isn't the
    /// first, the segment goes.
    unsafe fn drop_if_empty(&mut self, chunk: *mut Chunk) {
        unsafe {
            let mut at: *mut *mut Segment = &mut self.segments;
            while !(*at).is_null() {
                let segment = *at;
                if chunk == Segment::first(segment) {
                    let first = (*segment).next.is_null();
                    if !first && Chunk::after(chunk, Chunk::size(chunk)) == Segment::last(segment) {
                        self.take_from_list(chunk);
                        *at = (*segment).next;
                        give_back(segment.cast());
                    }
                    return;
                }
                at = &raw mut (*segment).next;
            }
        }
    }

    // ----- Blocks -----

    unsafe fn allocate(&mut self, asked: u64) -> *mut u8 {
        let size = chunk_size(asked);
        unsafe {
            let mut chunk = self.find(size);
            if chunk.is_none() && self.grow(size) {
                chunk = self.find(size);
            }
            let Some(chunk) = chunk else { return null_mut() };
            self.take_from_list(chunk);
            self.put_to_use(chunk, Chunk::size(chunk), size, asked);
            Chunk::block(chunk)
        }
    }

    unsafe fn free(&mut self, chunk: *mut Chunk) {
        unsafe {
            if (*chunk).size & IS_LARGE != 0 {
                let large = chunk.byte_sub(size_of::<Large>()).cast::<Large>();
                let (next, previous) = ((*large).next, (*large).previous);
                if !next.is_null() {
                    (*next).previous = previous;
                }
                if previous.is_null() {
                    self.large = next;
                } else {
                    (*previous).next = next;
                }
                give_back(large.cast());
                return;
            }
            let free = self.make_free(chunk, Chunk::size(chunk), (*chunk).size & BEFORE_USED != 0);
            self.drop_if_empty(free);
        }
    }

    /// A large block, which is new memory and so all zeros.
    unsafe fn allocate_large(&mut self, asked: u64) -> *mut u8 {
        const BEFORE: u64 = size_of::<Large>() as u64;
        const _: () = assert!(BEFORE % ALIGNMENT == 0);
        unsafe {
            let size = (BEFORE + HEADER + asked).next_multiple_of(PAGE);
            let large = get_memory(null_mut(), size, mem::RESERVE | mem::COMMIT, self.flags).cast::<Large>();
            if large.is_null() {
                return null_mut();
            }
            let chunk = large.byte_add(BEFORE as usize).cast::<Chunk>();
            (*chunk).size = (size - BEFORE) | USED | IS_LARGE;
            (*chunk).unused = (size - BEFORE - HEADER - asked) as u32;
            (*chunk).mark = mark_of(self, chunk);
            (*large).next = self.large;
            if !self.large.is_null() {
                (*self.large).previous = large;
            }
            self.large = large;
            Chunk::block(chunk)
        }
    }

    /// Give `chunk` room for `asked` where it is, if there is any.
    unsafe fn resize(&mut self, chunk: *mut Chunk, asked: u64) -> bool {
        unsafe {
            let mut have = Chunk::size(chunk);
            if (*chunk).size & IS_LARGE != 0 {
                // Within its pages, but not keeping most of them for nothing.
                let unused = (have - HEADER).checked_sub(asked).and_then(|unused| u32::try_from(unused).ok());
                let Some(unused) = unused.filter(|_| asked >= have / 2) else { return false };
                (*chunk).unused = unused;
                return true;
            }
            if asked >= LARGE {
                return false;
            }
            let size = chunk_size(asked);
            let next = Chunk::after(chunk, have);
            if size > have {
                if (*next).size & USED != 0 || have + Chunk::size(next) < size {
                    return false;
                }
                self.take_from_list(next);
                have += Chunk::size(next);
            }
            self.put_to_use(chunk, have, size, asked);
            true
        }
    }

    // ----- Checking -----

    /// Whether every chunk is as it should be, and the lists have the free
    /// ones.
    unsafe fn all_right(&self) -> bool {
        unsafe {
            let (mut free, mut listed) = (0, 0);
            let mut segment = self.segments;
            while !segment.is_null() {
                let (mut chunk, end) = (Segment::first(segment), Segment::last(segment));
                let mut before = BEFORE_USED;
                while chunk != end {
                    let size = Chunk::size(chunk);
                    if size < SMALLEST || size > end as u64 - chunk as u64 || (*chunk).size & BEFORE_USED != before {
                        return false;
                    }
                    let next = Chunk::after(chunk, size);
                    if (*chunk).size & USED != 0 {
                        if (*chunk).mark != mark_of(self, chunk) || (*chunk).unused as u64 > size - HEADER {
                            return false;
                        }
                        before = BEFORE_USED;
                    } else {
                        if before == 0 || Chunk::size_before(next) != size {
                            return false; // two in a row, or its two sizes differ
                        }
                        free += 1;
                        before = 0;
                    }
                    chunk = next;
                }
                if (*end).size != USED | before {
                    return false;
                }
                segment = (*segment).next;
            }
            for (list, &first) in self.lists.iter().enumerate() {
                let (mut chunk, mut previous) = (first, null_mut());
                while !chunk.is_null() {
                    listed += 1;
                    let wrong = (*chunk).size & USED != 0 || (*chunk).previous != previous;
                    if wrong || list_of(Chunk::size(chunk)) != list || listed > free {
                        return false;
                    }
                    (previous, chunk) = (chunk, (*chunk).next);
                }
                if first.is_null() != (self.filled[list / 64] >> (list % 64) & 1 == 0) {
                    return false;
                }
            }
            free == listed
        }
    }
}

impl Segment {
    /// Memory for one of `size`, with the first `commit` of it to use, and
    /// `before` bytes of that left free before its header.
    unsafe fn new(size: u64, commit: u64, heap_flags: u32, before: usize) -> Option<*mut Segment> {
        unsafe {
            let start = get_memory(null_mut(), size, mem::RESERVE, heap_flags);
            if start.is_null() {
                return None;
            }
            if get_memory(start, commit, mem::COMMIT, heap_flags).is_null() {
                give_back(start);
                return None;
            }
            let segment = start.add(before).cast::<Segment>();
            (*segment).committed = start.add(commit as usize);
            (*segment).end = start.add(size as usize);
            Some(segment)
        }
    }

    /// Its first chunk.
    unsafe fn first(this: *mut Segment) -> *mut Chunk {
        unsafe { this.add(1).cast() }
    }

    /// The header that ends the memory it has.
    unsafe fn last(this: *const Segment) -> *mut Chunk {
        unsafe { (*this).committed.sub(HEADER as usize).cast() }
    }
}

// ------------------------------------------------------------
// What programs call
// ------------------------------------------------------------

fn heap_of(handle: Handle) -> Option<*mut Heap> {
    let heap = handle.cast::<Heap>();
    // SAFETY: a program gives handles it was given. Anything else that's no
    // address at all ends the program, as on Windows.
    (!heap.is_null() && heap as u64 % GRANULARITY == 0 && unsafe { (*heap).magic } == MAGIC).then_some(heap)
}

/// `block`'s chunk, if it's one of the heap's that's in use.
unsafe fn chunk_of(heap: *mut Heap, block: *const u8) -> Option<*mut Chunk> {
    if block.is_null() || block as u64 % ALIGNMENT != 0 {
        return None;
    }
    let chunk = block.wrapping_sub(HEADER as usize).cast_mut().cast::<Chunk>();
    unsafe { ((*chunk).size & USED != 0 && (*chunk).mark == mark_of(heap, chunk)).then_some(chunk) }
}

/// Use a heap, locked unless `flags` or its own say it needn't be.
unsafe fn with_heap<R>(heap: *mut Heap, flags: u32, f: impl FnOnce(&mut Inside) -> R) -> R {
    unsafe {
        let serialize = (flags | (*heap).flags) & NO_SERIALIZE == 0;
        if serialize {
            (*heap).lock.lock();
        }
        let result = f(&mut (*heap).inside);
        if serialize {
            (*heap).lock.unlock();
        }
        result
    }
}

/// `most` is the size it can't get past, or 0. The memory's address and the
/// lock can't be chosen.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlCreateHeap(
    flags: u32,
    address: *mut u8,
    most: u64,
    at_first: u64,
    lock: *mut u8,
    _parameters: *mut u8,
) -> Handle {
    if !address.is_null() || !lock.is_null() {
        failed(Status::NOT_SUPPORTED);
        return null_mut();
    }
    let commit = at_first.max(1);
    let segment = if most > TOO_MUCH || at_first > TOO_MUCH {
        None
    } else {
        // Its own header comes on top of what was asked for.
        let size = if most != 0 { most.max(at_first) + PAGE } else { at_first + SEGMENT };
        let (size, commit) = (size.next_multiple_of(GRANULARITY), commit.next_multiple_of(GRANULARITY));
        unsafe { Segment::new(size, commit, flags, size_of::<Heap>()) }
    };
    let Some(segment) = segment else {
        failed(Status::NO_MEMORY);
        return null_mut();
    };
    // SAFETY: before the segment's header are as many zeros as a heap takes,
    // which make one with nothing in it.
    unsafe {
        let heap = segment.cast::<Heap>().sub(1);
        let flags = flags & (NO_SERIALIZE | CREATE_ENABLE_EXECUTE);
        (*heap).magic = MAGIC;
        (*heap).flags = flags;
        let inside = &mut (*heap).inside;
        inside.flags = flags;
        inside.fixed = most != 0;
        inside.next_segment = SEGMENT;
        inside.add_segment(segment);
        heap.cast()
    }
}

/// NULL if it worked, or else the heap.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlDestroyHeap(handle: Handle) -> Handle {
    let Some(heap) = heap_of(handle) else { return handle };
    unsafe {
        if handle == (*nt::peb()).process_heap {
            return handle;
        }
        (*heap).magic = 0;
        let mut large = (*heap).inside.large;
        while !large.is_null() {
            let next = (*large).next;
            give_back(large.cast());
            large = next;
        }
        // All but the first, which the heap itself is in.
        let mut segment = (*heap).inside.segments;
        while !(*segment).next.is_null() {
            let next = (*segment).next;
            give_back(segment.cast());
            segment = next;
        }
        give_back(heap.cast());
    }
    null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlAllocateHeap(handle: Handle, flags: u32, asked: u64) -> *mut u8 {
    let Some(heap) = heap_of(handle) else {
        failed(Status::INVALID_HANDLE);
        return null_mut();
    };
    unsafe {
        let block = with_heap(heap, flags, |heap| match asked {
            ..LARGE => heap.allocate(asked),
            LARGE..TOO_MUCH if !heap.fixed => heap.allocate_large(asked),
            _ => null_mut(),
        });
        if block.is_null() {
            failed(Status::NO_MEMORY);
        } else if flags & ZERO_MEMORY != 0 && asked < LARGE {
            block.write_bytes(0, asked as usize);
        }
        block
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlFreeHeap(handle: Handle, flags: u32, block: *mut u8) -> i32 {
    if block.is_null() {
        return 1;
    }
    unsafe {
        let Some((heap, chunk)) = heap_of(handle).and_then(|heap| Some((heap, chunk_of(heap, block)?))) else {
            failed(Status::INVALID_PARAMETER);
            return 0;
        };
        with_heap(heap, flags, |heap| heap.free(chunk));
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlReAllocateHeap(handle: Handle, flags: u32, block: *mut u8, asked: u64) -> *mut u8 {
    if block.is_null() {
        return null_mut();
    }
    let Some(heap) = heap_of(handle) else {
        failed(Status::INVALID_HANDLE);
        return null_mut();
    };
    unsafe {
        let Some(chunk) = chunk_of(heap, block) else {
            failed(Status::INVALID_PARAMETER);
            return null_mut();
        };
        let before = Chunk::asked(chunk);
        let mut now = block;
        if !with_heap(heap, flags, |heap| heap.resize(chunk, asked)) {
            if flags & REALLOC_IN_PLACE_ONLY != 0 {
                failed(Status::NO_MEMORY);
                return null_mut();
            }
            now = RtlAllocateHeap(handle, flags & !ZERO_MEMORY, asked);
            if now.is_null() {
                return null_mut();
            }
            now.copy_from_nonoverlapping(block, before.min(asked) as usize);
            RtlFreeHeap(handle, flags, block);
        }
        if flags & ZERO_MEMORY != 0 && asked > before {
            now.add(before as usize).write_bytes(0, (asked - before) as usize);
        }
        now
    }
}

/// How much was asked for, or the largest number there is if it's no block.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlSizeHeap(handle: Handle, _flags: u32, block: *const u8) -> u64 {
    unsafe {
        match heap_of(handle).and_then(|heap| chunk_of(heap, block)) {
            Some(chunk) => Chunk::asked(chunk),
            None => {
                failed(Status::INVALID_PARAMETER);
                u64::MAX
            }
        }
    }
}

/// Check a block, or with none, the whole heap.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn RtlValidateHeap(handle: Handle, flags: u32, block: *const u8) -> i32 {
    let Some(heap) = heap_of(handle) else { return 0 };
    unsafe {
        if !block.is_null() {
            return chunk_of(heap, block).is_some() as i32;
        }
        with_heap(heap, flags, |heap| heap.all_right()) as i32
    }
}

// ------------------------------------------------------------
// This DLL's own use of it
// ------------------------------------------------------------

/// Make the process's own heap. Nothing can be allocated before.
pub fn make_process_heap() {
    // SAFETY: nobody has it yet.
    unsafe {
        let heap = RtlCreateHeap(0, null_mut(), 0, 0, null_mut(), null_mut());
        if heap.is_null() {
            give_up(Status::NO_MEMORY, format_args!("no memory for the program's heap"));
        }
        (*nt::peb()).process_heap = heap;
    }
}

/// The process's other threads are being ended, by `f`: nobody may be left in
/// the middle of changing its heap.
pub fn with_heap_free<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: the process always has it.
    unsafe { with_heap((*nt::peb()).process_heap.cast(), 0, |_| f()) }
}

struct ProcessHeap;

#[global_allocator]
static ALLOCATOR: ProcessHeap = ProcessHeap;

// SAFETY: that's what a heap is. Blocks are only at multiples of 16.
unsafe impl GlobalAlloc for ProcessHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() as u64 > ALIGNMENT {
            return null_mut();
        }
        unsafe { RtlAllocateHeap((*nt::peb()).process_heap, 0, layout.size() as u64) }
    }

    unsafe fn dealloc(&self, block: *mut u8, _layout: Layout) {
        unsafe { RtlFreeHeap((*nt::peb()).process_heap, 0, block) };
    }

    unsafe fn realloc(&self, block: *mut u8, _layout: Layout, size: usize) -> *mut u8 {
        unsafe { RtlReAllocateHeap((*nt::peb()).process_heap, 0, block, size as u64) }
    }
}
