// ============================================================
// cache.rs
// The page cache: file contents kept in memory in 4 KiB pages, shared by
// everyone who has the file open, and kept after the last close so the
// next open (or the next `execve` of BusyBox) doesn't go back to the disk.
//
// Each file on the disk that's been opened has an `Inode` here, found by
// its canonical path (`fs::Metadata::canonical`: every part's 8.3 short
// name), which is the same however the file is named. FAT matches names
// regardless of case and accepts a short alias for a long name, so a path
// as typed isn't enough: two spellings would get two inodes, each with its
// own copy of the file. Every path this module takes is canonical.
// Its pages are loaded when first read, a run of up to `READ_AHEAD` at a
// time; a write changes the pages and marks them dirty. Dirty pages go
// back to the disk (`fs::write_back`) when the file is fsync'ed, when a
// descriptor for it is closed, or when the page has to be evicted.
//
// Each page is a physical frame from the frame allocator, reached through
// the bootloader's map of all physical memory, rather than heap memory:
// the cache can grow past the 16 MiB heap, and a frame is what a
// file-backed `mmap` would map into a program later. The cache is held to
// a quarter of physical memory (`limit`). When it's full, or the frame
// allocator runs out, the least recently used clean pages are dropped,
// after writing their file back if needed (`evict`).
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
// A file that's unlinked while still open keeps its contents, as on
// Linux: the rest of it is read in, and the inode leaves the table, so its
// pages live until the last descriptor closes and are never written back.
//
// Locks. The table (`INODES`) is only held briefly, and never while
// waiting for an inode's lock: an inode's lock can be held across disk
// I/O, and its holder may need the table. Eviction only ever `try_lock`s
// other inodes, skipping busy ones. Every lock is taken by yielding until
// it's free, as `fs::lock_volume` does: the holder can be preempted, and with
// interrupts on, spinning would just waste its turn.
//
// Like src/file.rs, everything here runs with the kernel's page table
// active.
// ============================================================

use crate::fs;
use crate::memory::{self, GlobalFrameAllocator};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, FrameDeallocator, PhysFrame};

pub const PAGE_SIZE: usize = 4096;

/// How many pages one cache miss reads from the disk: the missed page and
/// the ones after it, which a program reading the file in order will want
/// next. Each disk read finds the file again, so
/// reading 64 KiB at once is much cheaper than 16 separate pages.
const READ_AHEAD: u64 = 16;

/// How many pages one eviction frees, so it doesn't run again for the
/// very next page.
const EVICT_BATCH: usize = 32;

/// One file's cached contents.
pub struct Inode {
    state: Mutex<State>,
}

struct State {
    /// Where the file is on the disk (canonical). `None` once it's been
    /// unlinked: its
    /// contents are all in `pages` then, and nothing is written back.
    path: Option<String>,
    /// The file's length, as programs see it.
    size: u64,
    /// How many leading bytes can be read from the disk. Past this, a page
    /// that isn't cached is zeros: the file was shortened (and maybe grown
    /// again) since it was last written back, or extended past its end.
    backed: u64,
    /// How long the file is on the disk.
    on_disk: u64,
    /// When its contents last changed, in seconds since 1970, rounded as FAT
    /// keeps it (`fs::round_time`).
    modified: u64,
    /// `modified` has changed, maybe alone, and isn't on the disk yet.
    restamped: bool,
    /// Cached pages, by page number within the file.
    pages: BTreeMap<u64, Page>,
    /// Being read in whole by `unlink`: none of its pages may be evicted,
    /// or they'd read back as zeros once it's off the disk.
    pinned: bool,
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

/// Every cached file, by canonical path.
static INODES: Mutex<BTreeMap<String, Arc<Inode>>> = Mutex::new(BTreeMap::new());
/// How many pages the cache holds, across every inode.
static CACHED_PAGES: AtomicUsize = AtomicUsize::new(0);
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

fn key(path: &str) -> String {
    path.to_ascii_uppercase()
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

    fn needs_writing(&self) -> bool {
        self.dirty || self.shared_writable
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
    (total as usize / PAGE_SIZE / 4).max(EVICT_BATCH * 2)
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

impl State {
    /// Its contents change now.
    fn touch(&mut self) {
        self.modified = fs::round_time(crate::time::now().0);
        self.restamped = true;
    }

    /// A frame for a new page of this file, zeroed. Makes room first if
    /// the cache is full; `None` if memory has run out even after that.
    fn new_frame(&mut self) -> Option<PhysFrame> {
        if CACHED_PAGES.load(Ordering::Relaxed) >= limit() {
            evict(self, EVICT_BATCH);
        }
        let frame = GlobalFrameAllocator.allocate_frame().or_else(|| {
            evict(self, EVICT_BATCH);
            GlobalFrameAllocator.allocate_frame()
        })?;
        CACHED_PAGES.fetch_add(1, Ordering::Relaxed);
        unsafe { frame_bytes(frame) }.fill(0);
        Some(frame)
    }

    /// Make sure page `index` is cached, reading it (and the uncached pages
    /// after it, up to `READ_AHEAD`) from the disk if it isn't. Returns it.
    fn page(&mut self, index: u64) -> Result<&mut Page, i64> {
        if !self.pages.contains_key(&index) {
            let start = index * PAGE_SIZE as u64;
            let count = if start >= self.backed || self.path.is_none() {
                1 // nothing on the disk: a page of zeros
            } else {
                let backed_pages = self.backed.div_ceil(PAGE_SIZE as u64);
                (index..(index + READ_AHEAD).min(backed_pages))
                    .take_while(|i| !self.pages.contains_key(i))
                    .count() as u64
            };
            let mut frames = Vec::new();
            for _ in 0..count {
                match self.new_frame() {
                    Some(frame) => frames.push(frame),
                    None if !frames.is_empty() => break, // read what fits
                    None => return Err(crate::file::ENOMEM),
                }
            }
            if start < self.backed
                && let Some(path) = &self.path
            {
                // Safety: the frames are fresh, each referenced once here.
                let mut buffers: Vec<&mut [u8]> =
                    frames.iter().map(|&f| unsafe { frame_bytes(f) }.as_mut_slice()).collect();
                if fs::read_at(path, start, self.backed - start, &mut buffers).is_none() {
                    frames.into_iter().for_each(free_frame);
                    return Err(crate::file::EIO);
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

    /// Write every dirty page back, and make the file on the disk exactly
    /// `size` bytes long.
    fn write_back(&mut self) -> Result<(), i64> {
        // Whether a shared mapping was written to can't be seen: say it was.
        if self.path.is_some() && self.pages.values().any(|p| p.shared_writable) {
            self.touch();
        }
        let Some(path) = &self.path else { return Ok(()) };
        let size = self.size;
        let mut pieces: Vec<(u64, &[u8])> = Vec::new();
        for (&index, page) in self.pages.iter().filter(|(_, p)| p.needs_writing()) {
            let offset = index * PAGE_SIZE as u64;
            if offset >= size {
                continue; // wholly past the end: nothing of it is the file's
            }
            let length = (size - offset).min(PAGE_SIZE as u64) as usize;
            // Safety: read-only views, while `self` is borrowed.
            let bytes: &[u8; PAGE_SIZE] = unsafe { frame_bytes(page.frame) };
            pieces.push((offset, &bytes[..length]));
        }
        if pieces.is_empty() && self.backed == size && self.on_disk == size && !self.restamped {
            return Ok(()); // already matches the disk
        }
        fs::write_back(path, self.backed, &pieces, size, self.modified).ok_or(crate::file::EIO)?;
        drop(pieces);
        for page in self.pages.values_mut() {
            page.dirty = false;
            if page.shared_writable && !memory::frame_is_shared(page.frame) {
                page.shared_writable = false; // unmapped: it can't change now
                SHARED_WRITABLE.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.backed = size;
        self.on_disk = size;
        self.restamped = false;
        Ok(())
    }

    fn free_pages_from(&mut self, first: u64) {
        for (_, page) in self.pages.split_off(&first) {
            free_page(page);
        }
    }
}

/// Drop up to `count` of the least recently used clean pages from the
/// cache, from `own` (the inode the caller has locked) and whichever other
/// inodes aren't busy. If too few pages are clean, files are written back
/// first so their pages can go. The pages of unlinked files stay: they
/// couldn't be read again.
fn evict(own: &mut State, count: usize) {
    let others: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    let mut guards: Vec<MutexGuard<'_, State>> = others.iter().filter_map(|i| i.state.try_lock()).collect();
    let mut states: Vec<&mut State> = guards.iter_mut().map(|g| &mut **g).collect();
    states.push(own);
    states.retain(|s| s.path.is_some() && !s.pinned);

    let clean = |states: &[&mut State]| states.iter().flat_map(|s| s.pages.values()).filter(|p| p.evictable()).count();
    if clean(&states) < count {
        for state in states.iter_mut() {
            let _ = state.write_back();
        }
    }

    let mut ages: Vec<u64> = states.iter().flat_map(|s| s.pages.values()).filter(|p| p.evictable()).map(|p| p.used).collect();
    if ages.is_empty() {
        return;
    }
    let nth = count.min(ages.len()) - 1;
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

/// The inode for the file on the disk that `meta` describes, from the
/// table if it's there.
pub fn open(meta: &fs::Metadata) -> Arc<Inode> {
    let (path, size) = (meta.canonical.as_str(), meta.size);
    let mut table = lock(&INODES);
    table
        .entry(key(path))
        .or_insert_with(|| {
            Arc::new(Inode {
                state: Mutex::new(State {
                    path: Some(String::from(path)),
                    size,
                    backed: size,
                    on_disk: size,
                    modified: meta.modified,
                    restamped: false,
                    pages: BTreeMap::new(),
                    pinned: false,
                }),
            })
        })
        .clone()
}

/// The cached inode for `path`, if there is one.
fn find(path: &str) -> Option<Arc<Inode>> {
    lock(&INODES).get(&key(path)).cloned()
}

/// The length of the file at canonical path `path`, and when it last
/// changed, as the cache sees them (which can be ahead of the disk), if
/// it's cached.
pub fn size_and_time(path: &str) -> Option<(u64, u64)> {
    let inode = find(path)?;
    let state = lock(&inode.state);
    Some((state.size, state.modified))
}

/// The whole file at `path` (any spelling), through the cache. For
/// `execve`.
pub fn read_whole(path: &str) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).filter(|m| !m.is_dir)?;
    let inode = open(&meta);
    let mut data = alloc::vec![0u8; inode.size() as usize];
    let count = inode.read(0, &mut data).ok()?;
    data.truncate(count);
    Some(data)
}

impl Inode {
    pub fn size(&self) -> u64 {
        lock(&self.state).size
    }

    /// When its contents last changed, in seconds since 1970.
    pub fn modified(&self) -> u64 {
        lock(&self.state).modified
    }

    /// Say it last changed at `seconds` since 1970 (`utimensat`), on the
    /// disk too.
    pub fn set_modified(&self, seconds: u64) -> Result<(), i64> {
        let mut state = lock(&self.state);
        state.write_back()?; // first: that can set the time itself
        state.modified = fs::round_time(seconds);
        state.restamped = true;
        state.write_back()
    }

    /// Read from `offset` into `buf`, as far as the end of the file.
    /// Returns how many bytes were read.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, i64> {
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
    /// A gap left between the old end and `offset` reads as zeros.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), i64> {
        let mut state = lock(&self.state);
        let end = offset.checked_add(data.len() as u64).ok_or(crate::file::EFBIG)?;
        if !data.is_empty() {
            state.touch();
        }
        let mut position = offset;
        while position < end {
            let index = position / PAGE_SIZE as u64;
            let within = (position % PAGE_SIZE as u64) as usize;
            let count = (PAGE_SIZE - within).min((end - position) as usize);
            let page = if count == PAGE_SIZE && !state.pages.contains_key(&index) {
                // Every byte gets replaced: no need to read it first.
                let frame = state.new_frame().ok_or(crate::file::ENOMEM)?;
                state.pages.entry(index).or_insert(Page { frame, dirty: false, shared_writable: false, used: tick() })
            } else {
                state.page(index)?
            };
            let done = (position - offset) as usize;
            page.bytes()[within..within + count].copy_from_slice(&data[done..done + count]);
            page.dirty = true;
            position += count as u64;
            // Grown page by page, not once at the end: making room for the
            // next page can write this file back (`evict`), and that must
            // see a size that covers every page written so far, or it
            // would store them cut short and then let them go as clean.
            state.size = state.size.max(position);
        }
        Ok(())
    }

    /// Cut the file down, or extend it with zeros, to `length` bytes.
    pub fn set_size(&self, length: u64) -> Result<(), i64> {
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
            }
            state.free_pages_from(length.div_ceil(PAGE_SIZE as u64));
            state.backed = state.backed.min(length);
        }
        state.size = length;
        state.touch();
        Ok(())
    }

    /// Write the file's changes back to the disk now.
    pub fn flush(&self) -> Result<(), i64> {
        lock(&self.state).write_back()
    }

    /// Page `index` of the file, for `mmap` to map into a program, with
    /// that mapping already counted as a sharer of its frame (so it can't
    /// be evicted from under it, and unmapping it drops the share).
    /// `shared_writable` for a shared, writable mapping, whose writes
    /// reach the file. ENXIO if the page starts past the end of the file.
    pub fn map_page(&self, index: u64, shared_writable: bool) -> Result<PhysFrame, i64> {
        let mut state = lock(&self.state);
        if index * PAGE_SIZE as u64 >= state.size {
            return Err(crate::file::ENXIO);
        }
        let page = state.page(index)?;
        if !memory::share_frame(page.frame) {
            return Err(crate::file::ENOMEM);
        }
        if shared_writable && !page.shared_writable {
            page.shared_writable = true;
            SHARED_WRITABLE.fetch_add(1, Ordering::Relaxed);
        }
        Ok(page.frame)
    }
}

/// Write back every file with pages a shared mapping may have changed.
/// Called on `munmap`, `msync`, `execve` and exit; does nothing unless a
/// shared writable mapping has been made.
pub fn sync_shared() {
    if SHARED_WRITABLE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        let mut state = lock(&inode.state);
        if state.pages.values().any(|p| p.shared_writable) {
            let _ = state.write_back();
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
            let _ = state.write_back();
        }
    }
}

/// Write back every cached file, and settle the disk: `sync`.
pub fn sync_all() {
    let inodes: Vec<Arc<Inode>> = lock(&INODES).values().cloned().collect();
    for inode in inodes {
        let _ = inode.flush();
    }
    fs::sync();
}

/// What `unlink` took out of the cache, for `relink` to put back if the
/// file couldn't be deleted after all.
pub struct Unlinked(Option<(String, Arc<Inode>)>);

impl Unlinked {
    /// Nothing taken out (a directory, which isn't cached).
    pub const NONE: Unlinked = Unlinked(None);
}

/// The file at canonical path `path` is about to be deleted. If anyone has
/// it open, read the rest of it in so they can keep using it, and stop it
/// being written back; either way, it leaves the table. Its pages are
/// pinned while they're read in, so making room for one can't evict
/// another (that would lose it: once the file is off the disk, a page
/// that isn't cached reads as zeros). Call `relink` with the result if
/// the file isn't deleted after all.
pub fn unlink(path: &str) -> Result<Unlinked, i64> {
    let Some(inode) = lock(&INODES).remove(&key(path)) else { return Ok(Unlinked::NONE) };
    if Arc::strong_count(&inode) > 1 {
        let mut state = lock(&inode.state);
        state.pinned = true;
        let pages = state.size.div_ceil(PAGE_SIZE as u64);
        let read = (0..pages).try_for_each(|index| state.page(index).map(|_| ()));
        state.pinned = false;
        if let Err(error) = read {
            drop(state);
            lock(&INODES).insert(key(path), inode);
            return Err(error);
        }
        state.path = None;
    }
    Ok(Unlinked(Some((String::from(path), inode))))
}

/// Undo `unlink`: the file is still on the disk, so its descriptors go on
/// writing to it, and it's back in the table (unless the path has been
/// opened again meanwhile, as a new inode).
pub fn relink(unlinked: Unlinked) {
    let Some((path, inode)) = unlinked.0 else { return };
    lock(&inode.state).path = Some(path.clone());
    lock(&INODES).entry(key(&path)).or_insert(inode);
}

/// Rename the file or directory at canonical path `from` on the disk with
/// `rename`, which returns the new canonical path, keeping the cache in
/// step: every cached file at or under `from` moves to the matching path
/// under the new one. The inodes are held locked across the rename, so
/// none of them is written back under a path that no longer exists.
pub fn rename(from: &str, rename: impl FnOnce() -> Option<String>) -> Option<()> {
    let (from_key, prefix) = (key(from), key(from) + "/");
    let moving: Vec<(String, Arc<Inode>)> = lock(&INODES)
        .iter()
        .filter(|(k, _)| **k == from_key || k.starts_with(&prefix))
        .map(|(k, i)| (k.clone(), i.clone()))
        .collect();
    // In key order, so two renames can't each hold what the other wants.
    let mut guards: Vec<MutexGuard<'_, State>> = moving.iter().map(|(_, i)| lock(&i.state)).collect();
    let to = rename()?;
    let mut table = lock(&INODES);
    for ((old_key, inode), state) in moving.iter().zip(guards.iter_mut()) {
        if let Some(path) = &state.path {
            let mut new_path = to.clone();
            new_path.push_str(&path[from.len()..]);
            state.path = Some(new_path.clone());
            table.remove(old_key);
            table.insert(key(&new_path), inode.clone());
        }
    }
    Some(())
}
