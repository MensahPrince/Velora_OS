// ============================================================
// inotify.rs
// inotify, as Linux has it (fs/notify): a program asks to be told when
// files and directories change, and reads what happened as records from a
// descriptor. File managers, editors and build tools use it.
//
// - An `Instance` is an open file (`file::Object::Inotify`): the inodes it
//   watches, each with what it's told about, and the events waiting to be
//   read. Watches go by inode number, so they stay with a file through
//   renames, and end when the inode does (`gone`).
// - src/file.rs says what happens to files as it does it: `named` for
//   something with a place in a directory, which that directory's watches
//   hear about with its name, and then its own; `itself` for only its own.
//   What reads and writes report is said once per system call, by
//   src/personality/linux/mod.rs.
// - A `Place` is where an open file was found: its directory and name. An
//   open file is reported by the name it has now, so there's a table of the
//   places of open files, and `rename` moves them, as Linux's dentries do.
//
// Everything here is done with interrupts off: it's quick, and its locks
// are taken while others are held, but never the other way round.
// ============================================================

use crate::error::Error;
use crate::file::EventCounts;
use crate::scheduler;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

pub const IN_ACCESS: u32 = 0x1;
pub const IN_MODIFY: u32 = 0x2;
pub const IN_ATTRIB: u32 = 0x4;
pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_CLOSE_NOWRITE: u32 = 0x10;
pub const IN_OPEN: u32 = 0x20;
const IN_MOVED_FROM: u32 = 0x40;
const IN_MOVED_TO: u32 = 0x80;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const IN_DELETE_SELF: u32 = 0x400;
const IN_MOVE_SELF: u32 = 0x800;
/// Everything that can be asked for.
pub const IN_ALL_EVENTS: u32 = 0xfff;
const IN_Q_OVERFLOW: u32 = 0x4000;
const IN_IGNORED: u32 = 0x8000;
const IN_ISDIR: u32 = 0x4000_0000;
pub const IN_ONLYDIR: u32 = 0x0100_0000;
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_EXCL_UNLINK: u32 = 0x0400_0000;
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
pub const IN_MASK_ADD: u32 = 0x2000_0000;
const IN_ONESHOT: u32 = 0x8000_0000;
/// Every bit `inotify_add_watch` takes.
pub const ALL_BITS: u32 = IN_ALL_EVENTS | 0xE000 | 0xF700_0000;

/// As Linux's limits (/proc/sys/fs/inotify): events waiting in an instance,
/// watches (Linux counts each user's; here it's everybody's), and instances
/// a user may have.
const MAX_EVENTS: usize = 16384;
const MAX_WATCHES: usize = 8192;
const MAX_INSTANCES: usize = 128;

/// `struct inotify_event` without the name.
const HEADER: usize = 16;

struct Watch {
    number: i32,
    inode: u64,
    /// What it's told about, and IN_ONESHOT and IN_EXCL_UNLINK.
    mask: u32,
}

#[derive(PartialEq)]
struct Event {
    watch: i32,
    mask: u32,
    cookie: u32,
    name: String,
}

impl Event {
    /// How long it is to read: the name has at least one zero after it, and
    /// is padded to a multiple of the header's size.
    fn size(&self) -> usize {
        HEADER + if self.name.is_empty() { 0 } else { (self.name.len() + 1).next_multiple_of(HEADER) }
    }
}

#[derive(Default)]
struct State {
    watches: Vec<Watch>,
    /// The number the last watch was given: they aren't used again.
    last: i32,
    events: VecDeque<Event>,
    counts: EventCounts,
}

pub struct Instance {
    user: u32,
    state: Mutex<State>,
}

/// Every instance. Dead ones are dropped as others are made.
static INSTANCES: Mutex<Vec<Weak<Instance>>> = Mutex::new(Vec::new());
/// How many watches there are: with none, nothing needs saying.
static WATCHES: AtomicUsize = AtomicUsize::new(0);
/// The last cookie given to a rename.
static COOKIE: AtomicU32 = AtomicU32::new(0);

/// Whether anybody is watching anything.
pub fn watched() -> bool {
    WATCHES.load(Ordering::Relaxed) > 0
}

impl State {
    /// Add an event, unless it's just like the last one. Too many, and one
    /// that says so takes the place of any more.
    fn push(&mut self, event: Event) {
        let same = |last: &Event| (last.watch, last.mask, &last.name) == (event.watch, event.mask, &event.name);
        if self.events.back().is_some_and(same) {
            return;
        }
        let event = match self.events.len() {
            0..MAX_EVENTS => event,
            MAX_EVENTS => Event { watch: -1, mask: IN_Q_OVERFLOW, cookie: 0, name: String::new() },
            _ => return,
        };
        self.events.push_back(event);
        self.counts.input += 1;
    }

    /// Take out the watch at `index`, and say so.
    fn remove(&mut self, index: usize) {
        let watch = self.watches.remove(index);
        WATCHES.fetch_sub(1, Ordering::Relaxed);
        self.push(Event { watch: watch.number, mask: IN_IGNORED, cookie: 0, name: String::new() });
    }
}

impl Instance {
    /// A new one, for `user`: TooManyOpen if they have too many.
    pub fn new(user: u32) -> Result<Arc<Instance>, Error> {
        without_interrupts(|| {
            let mut instances = INSTANCES.lock();
            instances.retain(|instance| instance.strong_count() > 0);
            // Only this list is held on to here, so none of these is the
            // last to let go of one.
            let theirs = instances.iter().filter(|i| i.upgrade().is_some_and(|i| i.user == user)).count();
            if theirs >= MAX_INSTANCES {
                return Err(Error::TooManyOpen);
            }
            let instance = Arc::new(Instance { user, state: Mutex::new(State::default()) });
            instances.push(Arc::downgrade(&instance));
            Ok(instance)
        })
    }

    /// What a reader sleeps on.
    pub fn channel(&self) -> scheduler::Channel {
        self as *const Instance as scheduler::Channel
    }

    /// Whether there's something to read, and the counts for epoll.
    pub fn status(&self) -> (bool, EventCounts) {
        without_interrupts(|| {
            let state = self.state.lock();
            (!state.events.is_empty(), state.counts)
        })
    }

    /// How many bytes all the events waiting take.
    pub fn bytes_ready(&self) -> usize {
        without_interrupts(|| self.state.lock().events.iter().map(Event::size).sum())
    }

    /// Take as many events as fit into `buf`. InvalidArgument if the first doesn't;
    /// `None` if there are none.
    pub fn read(&self, buf: &mut [u8]) -> Result<Option<usize>, Error> {
        without_interrupts(|| {
            let mut state = self.state.lock();
            let mut at = 0;
            while let Some(event) = state.events.front() {
                let size = event.size();
                if at + size > buf.len() {
                    return if at == 0 { Err(Error::InvalidArgument) } else { Ok(Some(at)) };
                }
                let out = &mut buf[at..at + size];
                out.fill(0);
                out[0..4].copy_from_slice(&event.watch.to_le_bytes());
                out[4..8].copy_from_slice(&event.mask.to_le_bytes());
                out[8..12].copy_from_slice(&event.cookie.to_le_bytes());
                out[12..16].copy_from_slice(&((size - HEADER) as u32).to_le_bytes());
                out[HEADER..HEADER + event.name.len()].copy_from_slice(event.name.as_bytes());
                at += size;
                state.events.pop_front();
            }
            Ok((at > 0).then_some(at))
        })
    }

    /// Watch `inode` as `mask` says, changing the watch there is if it's
    /// watched already. Returns the watch's number.
    pub fn watch(&self, inode: u64, mask: u32) -> Result<i32, Error> {
        let kept = mask & (IN_ALL_EVENTS | IN_ONESHOT | IN_EXCL_UNLINK);
        without_interrupts(|| {
            let mut state = self.state.lock();
            if let Some(watch) = state.watches.iter_mut().find(|watch| watch.inode == inode) {
                if mask & IN_MASK_CREATE != 0 {
                    return Err(Error::AlreadyExists);
                }
                watch.mask = if mask & IN_MASK_ADD != 0 { watch.mask | kept } else { kept };
                return Ok(watch.number);
            }
            if WATCHES.load(Ordering::Relaxed) >= MAX_WATCHES {
                return Err(Error::DiskFull);
            }
            state.last += 1;
            let number = state.last;
            state.watches.push(Watch { number, inode, mask: kept });
            WATCHES.fetch_add(1, Ordering::Relaxed);
            Ok(number)
        })
    }

    /// Stop watch `number`.
    pub fn unwatch(&self, number: i32) -> Result<(), Error> {
        without_interrupts(|| {
            let mut state = self.state.lock();
            let index = state.watches.iter().position(|watch| watch.number == number).ok_or(Error::InvalidArgument)?;
            state.remove(index);
            Ok::<(), Error>(())
        })?;
        scheduler::wake(self.channel());
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        WATCHES.fetch_sub(self.state.lock().watches.len(), Ordering::Relaxed);
    }
}

/// Tell whoever watches `inode` that `mask` happened: to what's called
/// `name` in it, or to itself if that's empty. `unlinked` says that name is
/// gone.
fn send(inode: u64, mask: u32, name: &str, cookie: u32, unlinked: bool) {
    if !watched() {
        return;
    }
    let instances: Vec<Arc<Instance>> = without_interrupts(|| INSTANCES.lock().iter().filter_map(Weak::upgrade).collect());
    for instance in instances {
        let told = without_interrupts(|| {
            let mut state = instance.state.lock();
            let Some(index) = state.watches.iter().position(|watch| watch.inode == inode) else { return false };
            let watch = &state.watches[index];
            if watch.mask & mask & IN_ALL_EVENTS == 0 || (unlinked && watch.mask & IN_EXCL_UNLINK != 0) {
                return false;
            }
            let (number, once) = (watch.number, watch.mask & IN_ONESHOT != 0);
            state.push(Event { watch: number, mask, cookie, name: String::from(name) });
            if once {
                state.remove(index);
            }
            true
        });
        if told {
            scheduler::wake(instance.channel());
        }
    }
}

fn directory_bit(is_dir: bool) -> u32 {
    if is_dir { IN_ISDIR } else { 0 }
}

/// `mask` happened to `inode`, which is `name` in directory `parent` (""
/// for the root, which isn't in one).
pub fn named(parent: u32, name: &str, inode: u32, mask: u32, is_dir: bool) {
    let mask = mask | directory_bit(is_dir);
    if !name.is_empty() {
        send(parent as u64, mask, name, 0, false);
    }
    send(inode as u64, mask, "", 0, false);
}

/// `named`, for an open file, by the name it has now.
pub fn opened(place: &Place, inode: u32, mask: u32, is_dir: bool) {
    if !watched() {
        return;
    }
    let mask = mask | directory_bit(is_dir);
    let (parent, name) = without_interrupts(|| place.at.lock().clone());
    if !name.is_empty() {
        send(parent as u64, mask, &name, 0, place.unlinked.load(Ordering::Relaxed));
    }
    send(inode as u64, mask, "", 0, false);
}

/// Something's names or attributes changed, which only its own watches
/// hear of.
pub fn attributes(inode: u32) {
    send(inode as u64, IN_ATTRIB, "", 0, false);
}

/// `name` was made in directory `parent`.
pub fn created(parent: u32, name: &str, is_dir: bool) {
    send(parent as u64, IN_CREATE | directory_bit(is_dir), name, 0, false);
}

/// `name` was removed from directory `parent`. Descriptors for it are still
/// reported by that name.
pub fn deleted(parent: u32, name: &str, is_dir: bool) {
    send(parent as u64, IN_DELETE | directory_bit(is_dir), name, 0, false);
}

/// `inode` was renamed. `replaced` is what had the new name before.
pub fn moved(inode: u32, is_dir: bool, from: (u32, &str), to: (u32, &str), replaced: Option<u32>) {
    if !watched() {
        return;
    }
    let cookie = COOKIE.fetch_add(1, Ordering::Relaxed).wrapping_add(1).max(1);
    let bit = directory_bit(is_dir);
    send(from.0 as u64, IN_MOVED_FROM | bit, from.1, cookie, false);
    send(to.0 as u64, IN_MOVED_TO | bit, to.1, cookie, false);
    if let Some(replaced) = replaced {
        attributes(replaced);
    }
    send(inode as u64, IN_MOVE_SELF, "", 0, false);
}

/// `inode` is about to be freed: its watches end.
pub fn gone(inode: u32) {
    if !watched() {
        return;
    }
    let inode = inode as u64;
    send(inode, IN_DELETE_SELF, "", 0, false);
    let instances: Vec<Arc<Instance>> = without_interrupts(|| INSTANCES.lock().iter().filter_map(Weak::upgrade).collect());
    for instance in instances {
        let told = without_interrupts(|| {
            let mut state = instance.state.lock();
            let index = state.watches.iter().position(|watch| watch.inode == inode);
            index.map(|index| state.remove(index)).is_some()
        });
        if told {
            scheduler::wake(instance.channel());
        }
    }
}

// ------------------------------------------------------------------
// Where open files are.
// ------------------------------------------------------------------

/// The directory an open file is in, and its name there.
pub struct Place {
    at: Mutex<(u32, String)>,
    /// Whether that name has been removed, or given to another file.
    unlinked: AtomicBool,
}

/// The places of open files, by directory and name.
static PLACES: Mutex<BTreeMap<(u32, String), Weak<Place>>> = Mutex::new(BTreeMap::new());

/// The place `name` in directory `parent`, for something being opened.
pub fn place(parent: u32, name: &str) -> Arc<Place> {
    let at = (parent, String::from(name));
    without_interrupts(|| {
        let mut places = PLACES.lock();
        if let Some(place) = places.get(&at).and_then(Weak::upgrade) {
            return place;
        }
        let place = Arc::new(Place { at: Mutex::new(at.clone()), unlinked: AtomicBool::new(false) });
        places.insert(at, Arc::downgrade(&place));
        place
    })
}

impl Drop for Place {
    fn drop(&mut self) {
        without_interrupts(|| {
            let mut places = PLACES.lock();
            // Unless another has taken it over since.
            let at = &*self.at.lock();
            if places.get(at).is_some_and(|place| place.strong_count() == 0) {
                places.remove(at);
            }
        });
    }
}

/// `name` in directory `parent` was removed.
pub fn unlinked(parent: u32, name: &str) {
    let place = without_interrupts(|| PLACES.lock().remove(&(parent, String::from(name))).and_then(|place| place.upgrade()));
    if let Some(place) = place {
        place.unlinked.store(true, Ordering::Relaxed);
    }
}

/// `from` was renamed to `to`: what's there is gone, or if `exchange`, at
/// `from` now.
pub fn renamed(from: (u32, &str), to: (u32, &str), exchange: bool) {
    let key = |(parent, name): (u32, &str)| (parent, String::from(name));
    let (from, to) = (key(from), key(to));
    if from == to {
        return;
    }
    // Let go of only once the table is unlocked: the last to do so locks it.
    let _places = without_interrupts(|| {
        let mut places = PLACES.lock();
        let moving = places.remove(&from).and_then(|place| place.upgrade());
        let there = places.remove(&to).and_then(|place| place.upgrade());
        if let Some(place) = &moving {
            *place.at.lock() = to.clone();
            places.insert(to, Arc::downgrade(place));
        }
        match &there {
            Some(place) if exchange => {
                *place.at.lock() = from.clone();
                places.insert(from, Arc::downgrade(place));
            }
            Some(place) => place.unlinked.store(true, Ordering::Relaxed),
            None => {}
        }
        (moving, there)
    });
}
