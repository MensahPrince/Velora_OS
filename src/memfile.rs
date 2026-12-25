// ============================================================
// memfile.rs
// Files that are only in memory (`memfd_create`): no name, on no disk, gone
// with the last descriptor and mapping. Programs share memory by them: one
// makes it, maps it, and passes the descriptor on through a Unix socket.
// That's how a window's picture gets to the desktop.
//
// Whoever is handed one can't know what the other does with it meanwhile, so
// the maker can forbid some of it for good ("seals"), as Linux has them.
//
// Each page is a frame of its own, there from when it's first written or
// mapped. A mapping counts as a sharer of the frame, as for the page cache's
// (`Inode::map_page` in src/cache.rs). If the file is made shorter, who has
// the rest mapped keeps it, but nobody else sees it any more.
// ============================================================

use crate::error::Error;
use crate::memory::{self, GlobalFrameAllocator};
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame};

const PAGE_SIZE: u64 = 4096;

// The seals.
/// No more seals.
pub const SEAL: u32 = 1;
const SHRINK: u32 = 2;
const GROW: u32 = 4;
const WRITE: u32 = 8;
/// No writing but by the mappings there are.
const FUTURE_WRITE: u32 = 16;
/// Whether it's a program can't be changed: nothing here can.
const PROGRAM: u32 = 32;

pub struct MemoryFile {
    /// For `stat`: which one it is.
    pub number: u64,
    state: Mutex<State>,
}

struct State {
    size: u64,
    pages: BTreeMap<u64, Page>,
    seals: u32,
}

struct Page {
    frame: PhysFrame,
    /// A program had it mapped for writing, and maybe still has.
    writable: bool,
}

impl Page {
    fn new() -> Result<Page, Error> {
        let page = Page { frame: GlobalFrameAllocator.allocate_frame().ok_or(Error::OutOfMemory)?, writable: false };
        // Safety: nobody else has it yet.
        unsafe { page.start().write_bytes(0, PAGE_SIZE as usize) };
        Ok(page)
    }

    /// Where it is. Programs that have it mapped may change it at any time.
    fn start(&self) -> *mut u8 {
        (memory::physical_memory_offset() + self.frame.start_address().as_u64()).as_mut_ptr()
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // (Its frame stays for as long as a program has it mapped.)
        unsafe { GlobalFrameAllocator.deallocate_frame(self.frame) };
    }
}

impl State {
    fn page(&mut self, index: u64) -> Result<&mut Page, Error> {
        use alloc::collections::btree_map::Entry;
        Ok(match self.pages.entry(index) {
            Entry::Occupied(page) => page.into_mut(),
            Entry::Vacant(place) => place.insert(Page::new()?),
        })
    }
}

/// The parts of pages that `length` bytes from `offset` are in: which page,
/// where in it, and how much.
fn parts(offset: u64, length: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let mut done = 0;
    core::iter::from_fn(move || {
        let at = offset + done as u64;
        let within = (at % PAGE_SIZE) as usize;
        let count = (PAGE_SIZE as usize - within).min(length - done);
        done += count;
        (count > 0).then_some((at / PAGE_SIZE, within, count))
    })
}

impl MemoryFile {
    /// An empty one. Without `may_seal`, nothing can be forbidden.
    pub fn new(may_seal: bool) -> MemoryFile {
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let state = State { size: 0, pages: BTreeMap::new(), seals: if may_seal { 0 } else { SEAL } };
        MemoryFile { number: NUMBER.fetch_add(1, Ordering::Relaxed), state: Mutex::new(state) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        loop {
            if let Some(guard) = self.state.try_lock() {
                return guard;
            }
            crate::scheduler::yield_now();
        }
    }

    pub fn size(&self) -> u64 {
        self.lock().size
    }

    /// How much memory it takes.
    pub fn taken(&self) -> u64 {
        self.lock().pages.len() as u64 * PAGE_SIZE
    }

    pub fn read(&self, offset: u64, buf: &mut [u8]) -> usize {
        let state = self.lock();
        let count = state.size.saturating_sub(offset).min(buf.len() as u64) as usize;
        let mut rest = &mut buf[..count];
        for (index, within, count) in parts(offset, count) {
            let (part, after) = rest.split_at_mut(count);
            match state.pages.get(&index) {
                Some(page) => unsafe { core::ptr::copy_nonoverlapping(page.start().add(within), part.as_mut_ptr(), count) },
                None => part.fill(0),
            }
            rest = after;
        }
        count
    }

    /// How much was written: less than all if there's no memory for more.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let mut state = self.lock();
        let end = offset.checked_add(data.len() as u64).ok_or(Error::FileTooLarge)?;
        if data.is_empty() {
            return Ok(0);
        }
        if state.seals & (WRITE | FUTURE_WRITE) != 0 || end > state.size && state.seals & GROW != 0 {
            return Err(Error::NotPermitted);
        }
        let mut done = 0;
        for (index, within, count) in parts(offset, data.len()) {
            match state.page(index) {
                Ok(page) => unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), page.start().add(within), count) },
                Err(why) if done == 0 => return Err(why),
                Err(_) => break,
            }
            done += count;
            state.size = state.size.max(offset + done as u64);
        }
        Ok(done)
    }

    pub fn set_size(&self, size: u64) -> Result<(), Error> {
        let mut state = self.lock();
        let forbidden = if size < state.size { SHRINK } else if size > state.size { GROW } else { 0 };
        if state.seals & forbidden != 0 {
            return Err(Error::NotPermitted);
        }
        if size < state.size {
            drop(state.pages.split_off(&size.div_ceil(PAGE_SIZE)));
            // What's left of the last page is zeros, should it grow again.
            let within = (size % PAGE_SIZE) as usize;
            if within != 0
                && let Some(page) = state.pages.get(&(size / PAGE_SIZE))
            {
                unsafe { page.start().add(within).write_bytes(0, PAGE_SIZE as usize - within) };
            }
        }
        state.size = size;
        Ok(())
    }

    /// The frame of page `index`, with the mapping it's for counted as its
    /// sharer. NothingThere past the end.
    pub fn map_page(&self, index: u64, writable: bool) -> Result<PhysFrame, Error> {
        let mut state = self.lock();
        if index >= state.size.div_ceil(PAGE_SIZE) {
            return Err(Error::NothingThere);
        }
        let page = state.page(index)?;
        if !memory::share_frame(page.frame) {
            return Err(Error::OutOfMemory);
        }
        page.writable |= writable;
        Ok(page.frame)
    }

    pub fn seals(&self) -> u32 {
        self.lock().seals
    }

    /// Whether it can still be mapped for writing.
    pub fn may_write(&self) -> bool {
        self.seals() & (WRITE | FUTURE_WRITE) == 0
    }

    pub fn add_seals(&self, seals: u32) -> Result<(), Error> {
        let mut state = self.lock();
        if seals & !(SEAL | SHRINK | GROW | WRITE | FUTURE_WRITE | PROGRAM) != 0 {
            return Err(Error::InvalidArgument);
        }
        if state.seals & SEAL != 0 {
            return Err(Error::NotPermitted);
        }
        if seals & WRITE != 0 && state.seals & WRITE == 0 && state.pages.values().any(|page| page.writable && memory::frame_is_shared(page.frame)) {
            return Err(Error::Busy);
        }
        state.seals |= seals;
        Ok(())
    }
}
