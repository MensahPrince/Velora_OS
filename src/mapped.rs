// ============================================================
// mapped.rs
// The files whose pages programs have mapped but not touched yet.
//
// Mapping a file, or starting a program, reads nothing by itself: each page
// gets an entry in the page table that isn't present and says which file it
// is of, and which page of it (`memory::FILE_PAGE`). The page is found in the
// page cache, or read from the disk, when the program first touches it. Of a
// large library a program often uses a tenth.
//
// An entry has no room for a file, only for a number: its place in the list
// here. A file stays in the list, and so stays there to be read even if its
// last name is removed, for as long as an entry names it.
//
// Entries go away in places where a file can't be let go of, as that may
// write to the disk (a process's memory is freed with interrupts off). So
// there it's only counted, and `sweep` lets go of the files later.
//
// A running program has one entry more (`PROGRAM`), at an address no program
// can use. It's copied by `fork` and freed with the rest, so it says which
// programs run: those can't be written to, as their pages may not have been
// read yet (`runs`).
// ============================================================

use crate::cache::Inode;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::PhysAddr;
use x86_64::instructions::interrupts::without_interrupts;

/// How many files there's room for. Any more are read when they're mapped.
const FILES: usize = 4096;
/// The bits of an entry's address that say which page of the file it is; the
/// 12 above them say which file.
const PAGE_BITS: u32 = 28;

/// The page number that means the file is the program that runs here.
const PROGRAM: u64 = (1 << PAGE_BITS) - 1;

/// Only looked at with interrupts off, so nobody ever waits for it.
static LIST: Mutex<[Option<Arc<Inode>>; FILES]> = Mutex::new([const { None }; FILES]);
/// How many entries name each, and who holds it besides (`Held`).
static ENTRIES: [AtomicU32; FILES] = [const { AtomicU32::new(0) }; FILES];
/// How many processes run it.
static RUNNING: [AtomicU32; FILES] = [const { AtomicU32::new(0) }; FILES];
/// One more than the last place that has ever been used.
static USED: AtomicUsize = AtomicUsize::new(0);
/// Whether a file may have no entries left.
static LEFT: AtomicBool = AtomicBool::new(false);

/// A file that's in the list for as long as this is there, for making
/// entries that name it.
pub struct Held(usize);

/// Put `file` in the list, if it isn't there. None if the list is full. Under
/// the kernel's page table, as everything here but `another` and `let_go`.
pub fn hold(file: &Arc<Inode>) -> Option<Held> {
    sweep();
    without_interrupts(|| {
        let mut list = LIST.lock();
        let used = USED.load(Ordering::Relaxed);
        let there = list[..used].iter().position(|other| other.as_ref().is_some_and(|other| Arc::ptr_eq(other, file)));
        let place = there.or_else(|| list.iter().position(Option::is_none))?;
        if there.is_none() {
            list[place] = Some(file.clone());
            USED.fetch_max(place + 1, Ordering::Relaxed);
        }
        ENTRIES[place].fetch_add(1, Ordering::Relaxed);
        Some(Held(place))
    })
}

impl Held {
    /// What the entry for page `page` of it has as its address, counted as
    /// there from now on. None if the file is too long for that.
    pub fn entry(&self, page: u64) -> Option<PhysAddr> {
        (page < PROGRAM).then(|| self.address(page))
    }

    /// The same for the entry that says a process runs it.
    pub fn program(&self) -> PhysAddr {
        self.address(PROGRAM)
    }

    fn address(&self, page: u64) -> PhysAddr {
        let address = PhysAddr::new(((self.0 as u64) << PAGE_BITS | page) << 12);
        another(address);
        address
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        release(self.0);
    }
}

fn place(entry: PhysAddr) -> (usize, u64) {
    let number = entry.as_u64() >> 12;
    ((number >> PAGE_BITS) as usize, number & PROGRAM)
}

/// There's one more entry like `entry`, which is there.
pub fn another(entry: PhysAddr) {
    let (place, page) = place(entry);
    ENTRIES[place].fetch_add(1, Ordering::Relaxed);
    if page == PROGRAM {
        RUNNING[place].fetch_add(1, Ordering::Relaxed);
    }
}

/// `entry` has been taken out of a page table.
pub fn let_go(entry: PhysAddr) {
    let (place, page) = place(entry);
    if page == PROGRAM {
        RUNNING[place].fetch_sub(1, Ordering::Relaxed);
    }
    release(place);
}

fn release(place: usize) {
    if ENTRIES[place].fetch_sub(1, Ordering::Relaxed) == 1 {
        LEFT.store(true, Ordering::Relaxed);
    }
}

/// The file `entry` names, and the page of it. With interrupts off, and still
/// off since the entry was seen to be there.
pub fn file(entry: PhysAddr) -> Option<(Arc<Inode>, u64)> {
    let (place, page) = place(entry);
    Some((LIST.lock()[place].clone()?, page))
}

/// Let go of the files that no entry names any more. That can write to the
/// disk.
pub fn sweep() {
    if !LEFT.swap(false, Ordering::Relaxed) {
        return;
    }
    for place in 0..USED.load(Ordering::Relaxed) {
        let gone = without_interrupts(|| {
            let mut list = LIST.lock();
            if ENTRIES[place].load(Ordering::Relaxed) == 0 { list[place].take() } else { None }
        });
        drop(gone);
    }
}

/// Whether some process runs `file`: it's its program, not a library.
pub fn runs(file: &Arc<Inode>) -> bool {
    without_interrupts(|| {
        let list = LIST.lock();
        let used = USED.load(Ordering::Relaxed);
        (0..used).any(|place| {
            RUNNING[place].load(Ordering::Relaxed) != 0 && list[place].as_ref().is_some_and(|other| Arc::ptr_eq(other, file))
        })
    })
}
