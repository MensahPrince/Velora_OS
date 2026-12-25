// ============================================================
// cache.rs
// The page cache: file contents kept in memory in 4 KiB pages, shared by
// everyone who has the file open, and kept after the last close so the
// next open (or the next `execve` of BusyBox) doesn't go back to the disk.
//
// Each file on the disk that's been opened has an `Inode` here, found by
// its inode number, which is the same whatever name the file was opened by.
// Its pages are loaded when first read, a run of up to `READ_AHEAD` at a
// time; a write changes the pages and marks them dirty. Dirty pages go back
// to the disk when the file is fsync'ed, every couple of seconds
// (`write_dirty`, from src/fs.rs's `flusher`), or when the page has to be
// evicted. The rest of a file (its size, times, and which blocks it has) is
// the volume's (src/ext2.rs), and changes there at once: so a write to a
// full disk fails when it's made, not later.
//
// Each page is a physical frame from the frame allocator, reached through
// the bootloader's map of all physical memory, rather than heap memory:
// the cache can grow past the 16 MiB heap, and a frame is what a
// file-backed `mmap` maps into a program. The cache is held to a quarter of
// physical memory (`limit`), not counting what programs have mapped, which
// can't be dropped. When it's full, or the frame allocator runs out, the
// least recently used clean pages are dropped, after writing their file back
// if needed (`evict`).
//
// `mmap` maps cache pages straight into programs (`Inode::map_page`). A
// mapped page counts one more sharer of its frame (`memory::share_frame`,
// the counts copy-on-write `fork` uses), so unmapping it, or the program
// exiting, just drops that share, and the cache never evicts a page whose
// frame has sharers. A private mapping is copy-on-write: the program's
// first write gives it its own copy. A shared, writable one maps the page
// writable, and the cache can't see those writes, so such a page counts as
// dirty from then on (`shared_writable`), and is written back with the
// rest; once nothing maps it any more, after that write-back, it's an
// ordinary page again. `sync_shared` writes those pages back, on `munmap`,
// `msync`, `execve` and exit.
//
// A file whose last name is removed while it's still open stays on the
// disk, without a name, until the last descriptor closes. It leaves the
// table at once (`forget`), and dropping its `Inode` frees it on the disk.
//
// Locks. The table (`INODES`) is only held briefly, and never while
// waiting for another lock. A file's lock can be held across disk I/O, and
// the volume's (`fs::lock`) is taken while holding it, never the other way
// round. Eviction only ever `try_lock`s other files, skipping busy ones.
// Every lock is taken by yielding until it's free, as `fs::lock` does: the
// holder can be preempted, and with interrupts on, spinning would just waste
// its turn.
//
// Like src/file.rs, everything here runs with the kernel's page table
// active.
// ============================================================

use crate::error::Error;
use crate::fs;
use crate::memory::{self, GlobalFrameAllocator};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame};

pub const PAGE_SIZE: usize = 4096;

/// How many pages one cache miss reads from the disk: the missed page and
/// the ones after it, which a program reading the file in order will want
/// next. Reading 128 KiB with one command is much cheaper than 32 pages
/// with one each.
const READ_AHEAD: u64 = 32;

/// The fewest pages one eviction frees.
const EVICT_MIN: usize = 32;

/// How many pages one eviction frees: a sixteenth of the cache. Choosing
/// them means looking at every page there is, which took longer than the
/// disk did when it was done again for every 32 pages read.
fn evict_batch() -> usize {
    (limit() / 16).max(EVICT_MIN)
}

/// One file's cached contents.
pub struct Inode {
    number: u32,
    state: Mutex<State>,
    /// Its last name is gone: when nothing uses it any more, it's freed.
    unnamed: AtomicBool,
}

struct State {
    number: u32,
    /// The file's length: the same as on the disk.
    size: u64,
    /// Cached pages, by page number within the file.
    pages: BTreeMap<u64, Page>,
}

struct Page {
    frame: PhysFrame,
    dirty: bool,
    /// Mapped writable into a program by a shared `mmap`: it may have
    /// changed at any time, so it's written back whenever its file is.
    shared_writable: bool,
    /// `CLOCK` when it was last used, for evicting the oldest first.
    used: u64,
}

/// Every cached file that has a name, by inode number.
static INODES: Mutex<BTreeMap<u32, Arc<Inode>>> = Mutex::new(BTreeMap::new());
/// Whether any page has been made dirty since `write_dirty` last ran.
static CHANGED: AtomicBool = AtomicBool::new(false);
/// How many pages the cache holds, across every inode.
static CACHED_PAGES: AtomicUsize = AtomicUsize::new(0);
/// How many there have to be before it's worth looking for some to drop
/// again: what programs have mapped alone can be more than the limit, and
/// looking for others at each new page then took nearly all the time.
static LOOK_AT: AtomicUsize = AtomicUsize::new(0);
/// How many pages are `shared_writable`, so `sync_shared` has nothing to
/// do (and nothing to lock) when it's 0.
static SHARED_WRITABLE: AtomicUsize = AtomicUsize::new(0);
/// Counts page uses, for least-recently-used eviction.
static CLOCK: AtomicU64 = AtomicU64::new(0);

/// Take `mutex`, letting other threads run while someone else has it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    loop {
        if let Some(guard) = mutex.try_lock() {
            return guard;
        }
        crate::scheduler::yield_now();
    }
}

/// Forget everything, because another volume takes this one's place. Only
/// while nothing is open.
pub fn forget_all() {
    for inode in core::mem::take(&mut *lock(&INODES)).into_values() {
        for page in core::mem::take(&mut lock(&inode.state).pages).into_values() {
            free_page(page);
        }
    }
}

fn tick() -> u64 {
    CLOCK.fetch_add(1, Ordering::Relaxed)
}

/// The bytes of a cache frame.
///
/// # Safety
/// `frame` must be a frame the cache owns, and the caller must not make
/// two live references to the same one.
unsafe fn frame_bytes<'a>(frame: PhysFrame) -> &'a mut [u8; PAGE_SIZE] {
    let address = memory::physical_memory_offset() + frame.start_address().as_u64();
    unsafe { &mut *address.as_mut_ptr::<[u8; PAGE_SIZE]>() }
}

impl Page {
    /// Nothing to write back, and nothing maps it: it can be dropped.
    fn evictable(&self) -> bool {
        !self.dirty && !self.shared_writable && !memory::frame_is_shared(self.frame)
    }

    fn bytes(&mut self) -> &mut [u8; PAGE_SIZE] {
        // Safety: the page owns its frame, and `&mut self` makes this the
        // only reference.
        unsafe { frame_bytes(self.frame) }
    }
}

/// Give a page's frame back (or, if a program still maps it, just the
/// cache's share of it).
fn free_page(page: Page) {
    if page.shared_writable {
        SHARED_WRITABLE.fetch_sub(1, Ordering::Relaxed);
    }
    free_frame(page.frame);
}

fn free_frame(frame: PhysFrame) {
    unsafe { GlobalFrameAllocator.deallocate_frame(frame) };
    CACHED_PAGES.fetch_sub(1, Ordering::Relaxed);
}

/// The most pages the cache keeps: a quarter of physical memory.
fn limit() -> usize {
    let (total, _) = memory::memory_stats();
    (total as usize / PAGE_SIZE / 4).max(EVICT_MIN * 2)
}

/// How much memory the cache is using, in bytes, for /proc/meminfo.
pub fn cached_bytes() -> u64 {
    (CACHED_PAGES.load(Ordering::Relaxed) * PAGE_SIZE) as u64
}

impl Drop for State {
    fn drop(&mut self) {
        for (_, page) in core::mem::take(&mut self.pages) {
            free_page(page);
        }
    }
}

impl Drop for Inode {
    fn drop(&mut self) {
        if *self.unnamed.get_mut()
            && let Ok(mut volume) = fs::lock()
        {
            crate::inotify::gone(self.number);
            let _ = volume.release(self.number);
        }
    }
}

impl State {
    /// A frame for a new page of this file, zeroed. Makes room first if
    /// the cache is full; `None` if memory has run out even after that.
    fn new_frame(&mut self) -> Option<PhysFrame> {
        if CACHED_PAGES.load(Ordering::Relaxed) >= limit().max(LOOK_AT.load(Ordering::Relaxed)) {
            evict(self, evict_batch());
            LOOK_AT.store(CACHED_PAGES.load(Ordering::Relaxed) + evict_batch(), Ordering::Relaxed);
        }
        let frame = GlobalFrameAllocator.allocate_frame().or_else(|| {
            evict(self, evict_batch());
            GlobalFrameAllocator.allocate_frame()
        })?;
        CACHED_PAGES.fetch_add(1, Ordering::Relaxed);
        unsafe { frame_bytes(frame) }.fill(0);
        Some(frame)
    }

    /// Make sure page `index` is cached, reading it (and the uncached pages
    /// after it, up to `READ_AHEAD`) from the disk if it isn't. Returns it.
    fn page(&mut self, index: u64) -> Result<&mut Page, Error> {
        if !self.pages.contains_key(&index) {
            let end = self.size.div_ceil(PAGE_SIZE as u64);
            let count = if index >= end {
                1 // past the end: a page of zeros
            } else {
                (index..(index + READ_AHEAD).min(end)).take_while(|i| !self.pages.contains_key(i)).count()
            };
            let mut frames = Vec::new();
            for _ in 0..count {
                match self.new_frame() {
                    Some(frame) => frames.push(frame),
                    None if !frames.is_empty() => break, // read what fits
                    None => return Err(Error::OutOfMemory),
                }
            }
            if index < end {
                // Safety: the frames are fresh, each referenced once here.
                let mut buffers: Vec<&mut [u8]> =
                    frames.iter().map(|&f| unsafe { frame_bytes(f) }.as_mut_slice()).collect();
                if let Err(errno) = fs::lock().and_then(|mut volume| volume.read_pages(self.number, index, &mut buffers)) {
                    frames.into_iter().for_each(free_frame);
                    return Err(errno);
                }
            }
            let now = tick();
            for (i, frame) in frames.into_iter().enumerate() {
                self.pages.insert(index + i as u64, Page { frame, dirty: false, shared_writable: false, used: now });
            }
        }
        let page = self.pages.get_mut(&index).unwrap();
        page.used = tick();
        Ok(page)
    }

    /// Have page `index` cached, for a program that touched it: read together
    /// with those around it, before it too, as programs jump back and forth in
    /// their code. Only a start: `page` says whether it's there.
    fn read_around(&mut self, index: u64) {
        if self.pages.contains_key(&index) {
            return;
        }
        let window = index - index % READ_AHEAD;
        let start = (window..index).rev().take_while(|i| !self.pages.contains_key(i)).last().unwrap_or(index);
        let _ = self.page(start);
    }

    /// Write every dirty page back. With `mapped`, also those a program has
    /// mapped shared and writable: whether they changed can't be seen, so
    /// that says they did.
    fn write_back(&mut self, mapped: bool) -> Result<(), Error> {
        let mapped = mapped && self.pages.values().any(|page| page.shared_writable);
        if !mapped && !self.pages.values().any(|page| page.dirty) {
            return Ok(());
        }
        let size = self.size;
        let mut volume = fs::lock()?;
        let mut pieces: Vec<(u64, &[u8])> = Vec::new();
        for (&index, page) in self.pages.iter().filter(|(_, p)| p.dirty || (mapped && p.shared_writable)) {
            let start = index * PAGE_SIZE as u64;
            if start >= size {
                continue; // wholly past the end: nothing of it is the file's
            }
            // Safety: the pages are only looked at here, one at a time,
            // while `self` is borrowed.
            let bytes = unsafe { frame_bytes(page.frame) };
            let end = size.min(start + PAGE_SIZE as u64);
            if page.shared_writable {
                // A program can write past the end of the file in its last
                // page, but that's not part of it.
                bytes[(end - start) as usize..].fill(0);
                volume.allocate(self.number, start, end)?;
            }
            pieces.push((index, bytes));
        }
        volume.write_pages(self.number, &pieces)?;
        if mapped {
            volume.update(self.number, |inode| inode.modified = inode.changed)?;
        }
        drop(volume);
        for page in self.pages.values_mut() {
            page.dirty = false;
            if mapped && page.shared_writable && !memory::frame_is_shared(page.frame) {
                page.shared_writable = false; // unmapped: it can't change now
                SHARED_WRITABLE.fetch_sub(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Write `data` at `within` in page `index`, growing the file if that's
    /// past its end.
    fn write_page(&mut self, index: u64, within: usize, data: &[u8]) -> Result<(), Error> {
        let start = index * PAGE_SIZE as u64 + within as u64;
        let end = start + data.len() as u64;
        // In memory first: the file mustn't grow over a page there's no
        // memory for.
        if data.len() == PAGE_SIZE && !self.pages.contains_key(&index) {
            // Every byte gets replaced: no need to read it first.
            let frame = self.new_frame().ok_or(Error::OutOfMemory)?;
            if let Err(errno) = fs::lock().and_then(|mut volume| volume.prepare_write(self.number, start, end)) {
                free_frame(frame);
                return Err(errno);
            }
            self.pages.insert(index, Page { frame, dirty: false, shared_writable: false, used: tick() });
        } else {
            self.page(index)?;
            fs::lock()?.prepare_write(self.number, start, end)?;
        }
        self.size = self.size.max(end);
        let page = self.pages.get_mut(&index).unwrap();
        page.bytes()[within..within + data.len()].copy_from_slice(data);
        page.dirty = true;
        CHANGED.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn free_pages_from(&mut self, first: u64) {
        for (_, page) in self.pages.split_off(&first) {
            free_page(page);
        }
    }
}

/// Drop up to `count` of the least recently used clean pages from the
/// cache (more if there'd still be more of those than the limit), from `own` (the inode the caller has locked) and whichever other
/// inodes aren't busy. If too few pages are clean, files are written back
/// first so their pages can go.
fn evict(own: &mut State, count: usize) {
    let others: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    let mut guards: Vec<MutexGuard<'_, State>> = others.iter().filter_map(|i| i.state.try_lock()).collect();
    let mut states: Vec<&mut State> = guards.iter_mut().map(|g| &mut **g).collect();
    states.push(own);

    let clean = |states: &[&mut State]| states.iter().flat_map(|s| s.pages.values()).filter(|p| p.evictable()).count();
    if clean(&states) < count {
        for state in states.iter_mut() {
            let _ = state.write_back(true);
        }
    }

    let mut ages: Vec<u64> = states.iter().flat_map(|s| s.pages.values()).filter(|p| p.evictable()).map(|p| p.used).collect();
    if ages.is_empty() {
        return;
    }
    let too_many = (ages.len() + evict_batch()).saturating_sub(limit());
    let nth = count.max(too_many).min(ages.len()) - 1;
    let threshold = *ages.select_nth_unstable(nth).1;
    for state in states.iter_mut() {
        let old: Vec<u64> =
            state.pages.iter().filter(|(_, p)| p.evictable() && p.used <= threshold).map(|(&i, _)| i).collect();
        for index in old {
            free_page(state.pages.remove(&index).unwrap());
        }
    }
    drop(states);
    drop(guards);
    drop(others);
    prune();
}

/// Forget inodes nobody has open and that have no pages left.
fn prune() {
    lock(&INODES).retain(|_, inode| {
        Arc::strong_count(inode) > 1 || inode.state.try_lock().is_none_or(|s| !s.pages.is_empty())
    });
}

/// Inode `number`, a file `size` bytes long, from the table if it's there.
/// Called with the volume locked, so it can't be removed meanwhile.
pub fn open(number: u32, size: u64) -> Arc<Inode> {
    lock(&INODES)
        .entry(number)
        .or_insert_with(|| {
            Arc::new(Inode {
                number,
                state: Mutex::new(State { number, size, pages: BTreeMap::new() }),
                unnamed: AtomicBool::new(false),
            })
        })
        .clone()
}

/// Inode `number`'s last name was removed: take it out of the table, if it's
/// there. Called with the volume locked; once it isn't, drop the result, and
/// when nobody else has the file open either, that frees it on the disk. If
/// it's not in the table, the caller frees it (`ext2::Volume::release`).
pub fn forget(number: u32) -> Option<Arc<Inode>> {
    let inode = lock(&INODES).remove(&number)?;
    inode.unnamed.store(true, Ordering::Relaxed);
    Some(inode)
}

impl Inode {
    /// Its inode number.
    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn size(&self) -> u64 {
        lock(&self.state).size
    }

    /// Read from `offset` into `buf`, as far as the end of the file.
    /// Returns how many bytes were read.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        let mut state = lock(&self.state);
        if offset >= state.size {
            return Ok(0);
        }
        let end = state.size.min(offset + buf.len() as u64);
        let mut position = offset;
        while position < end {
            let within = (position % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within).min((end - position) as usize);
            let page = state.page(position / PAGE_SIZE as u64)?;
            let done = (position - offset) as usize;
            buf[done..done + count].copy_from_slice(&page.bytes()[within..within + count]);
            position += count as u64;
        }
        Ok((end - offset) as usize)
    }

    /// Write `data` at `offset`, growing the file if it goes past the end.
    /// A gap left between the old end and `offset` reads as zeros. Returns
    /// how much was written: less than all of it if the disk filled up on the
    /// way, and DiskFull if it was full already.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<usize, Error> {
        let mut state = lock(&self.state);
        let end = offset.checked_add(data.len() as u64).ok_or(Error::FileTooLarge)?;
        let mut position = offset;
        while position < end {
            let index = position / PAGE_SIZE as u64;
            let within = (position % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within).min((end - position) as usize);
            let done = (position - offset) as usize;
            let written = state.write_page(index, within, &data[done..done + count]);
            match written {
                Err(errno) if done == 0 => return Err(errno),
                Err(_) => return Ok(done),
                Ok(()) => position += count as u64,
            }
        }
        Ok(data.len())
    }

    /// Cut the file down, or extend it with zeros, to `length` bytes.
    pub fn set_size(&self, length: u64) -> Result<(), Error> {
        let mut state = lock(&self.state);
        if length < state.size {
            let within = (length % PAGE_SIZE as u64) as usize;
            let boundary = length / PAGE_SIZE as u64;
            if within != 0 {
                // The bytes after the new end must read as zeros if the
                // file grows again.
                let page = state.page(boundary)?;
                page.bytes()[within..].fill(0);
                page.dirty = true;
                CHANGED.store(true, Ordering::Relaxed);
            }
            state.free_pages_from(length.div_ceil(PAGE_SIZE as u64));
        }
        state.size = length;
        fs::lock()?.truncate(self.number, length)
    }

    /// Write the file's changes back to the disk now.
    pub fn flush(&self) -> Result<(), Error> {
        lock(&self.state).write_back(true)
    }

    /// Page `index` of the file, for `mmap` to map into a program, with
    /// that mapping already counted as a sharer of its frame (so it can't
    /// be evicted from under it, and unmapping it drops the share).
    /// `shared_writable` for a shared, writable mapping, whose writes
    /// reach the file. NothingThere if the page starts past the end of the file.
    pub fn map_page(&self, index: u64, shared_writable: bool) -> Result<PhysFrame, Error> {
        let mut state = lock(&self.state);
        if index * PAGE_SIZE as u64 >= state.size {
            return Err(Error::NothingThere);
        }
        state.read_around(index);
        state.page(index)?;
        if shared_writable {
            // Writes to it can't fail later, so it needs its blocks now.
            let start = index * PAGE_SIZE as u64;
            let end = state.size.min(start + PAGE_SIZE as u64);
            fs::lock()?.allocate(self.number, start, end)?;
        }
        let page = state.page(index)?;
        if !memory::share_frame(page.frame) {
            return Err(Error::OutOfMemory);
        }
        if shared_writable && !page.shared_writable {
            page.shared_writable = true;
            SHARED_WRITABLE.fetch_add(1, Ordering::Relaxed);
        }
        Ok(page.frame)
    }
}

impl Inode {
    /// Those of `wanted` pages that are cached, as `map_page` gives them; the
    /// others aren't read.
    pub fn map_cached<const N: usize>(&self, wanted: &[Option<u64>; N]) -> [Option<PhysFrame>; N] {
        let state = lock(&self.state);
        let end = state.size.div_ceil(PAGE_SIZE as u64);
        core::array::from_fn(|i| {
            let page = wanted[i].filter(|&index| index < end).and_then(|index| state.pages.get(&index))?;
            memory::share_frame(page.frame).then_some(page.frame)
        })
    }
}

/// Write back every file with pages a shared mapping may have changed.
/// Called on `munmap`, `msync`, `execve` and exit; does nothing unless a
/// shared writable mapping has been made.
pub fn sync_shared() {
    crate::mapped::sweep();
    if SHARED_WRITABLE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        let mut state = lock(&inode.state);
        if state.pages.values().any(|p| p.shared_writable) {
            let _ = state.write_back(true);
        }
    }
}

/// Write back the files with any of `frames` among their pages, mapped
/// shared and maybe changed (`shared_writable`): `msync` and `munmap` of a
/// range, which only concern the files mapped there.
pub fn sync_frames(frames: &[PhysFrame]) {
    if frames.is_empty() || SHARED_WRITABLE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let wanted: alloc::collections::BTreeSet<u64> = frames.iter().map(|f| f.start_address().as_u64()).collect();
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        let mut state = lock(&inode.state);
        if state.pages.values().any(|p| p.shared_writable && wanted.contains(&p.frame.start_address().as_u64())) {
            let _ = state.write_back(true);
        }
    }
}

/// Write back every cached file, and settle the disk: `sync`.
pub fn sync_all() {
    crate::mapped::sweep();
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        let _ = inode.flush();
    }
    let _ = fs::flush(true);
}

/// Write back what programs have written since the last time: called every
/// couple of seconds. What they've written through shared mappings isn't
/// known, so that waits for `sync_shared` or `sync_all`.
pub fn write_dirty() {
    crate::mapped::sweep();
    if !CHANGED.swap(false, Ordering::Relaxed) {
        return;
    }
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        if lock(&inode.state).write_back(false).is_err() {
            CHANGED.store(true, Ordering::Relaxed); // try again
        }
    }
}
