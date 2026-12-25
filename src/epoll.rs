// ============================================================
// epoll.rs
// epoll and eventfd, as Linux has them (fs/eventpoll.c, fs/eventfd.c):
// what event loops are built on (libuv, and so Neovim; Python's asyncio;
// most servers).
//
// An epoll instance is an open file (`file::Object::Epoll`) holding an
// interest list: the descriptions it watches, each with the events asked
// for and 64 bits of the program's own data to hand back. `epoll_wait`
// reports the ones that are ready.
//
// Linux keeps a ready list that wakeup callbacks fill in. Velora has no
// callbacks (a wakeup is a channel number, see `scheduler::Wait`), so
// `epoll_wait` looks at every entry instead, and sleeps on the channels
// of everything watched. What the callbacks give Linux, it gets this way:
//
// - Level-triggered (the default): an entry is reported whenever it's
//   ready.
// - Edge-triggered (EPOLLET): reported once when ready, then again only
//   once something new has happened to it. Each pipe, eventfd and the
//   terminal counts how many times it has had new data and new room
//   (`file::EventCounts`); an entry remembers the counts it last saw.
//   Linux's callbacks are filtered by the event they're for (a read
//   wakes writers, not readers), so the two counts are kept apart.
// - EPOLLONESHOT: after one report the entry asks for nothing until
//   EPOLL_CTL_MOD.
//
// An entry is keyed by its description and the descriptor number it was
// added with, as Linux's (file, fd). It holds the description weakly: it
// goes away when the description does (the last descriptor for it
// closed), not when the descriptor it was added with is closed while a
// `dup` of it lives on. Linux does the same, a well-known surprise.
//
// Epoll instances can watch each other, up to Linux's limits: no loops,
// and no chain of more than five (EP_MAX_NESTS links). A global lock and
// a list of every instance stand in for Linux's `epnested_mutex` and
// reverse links, for those checks.
// ============================================================

use crate::error::Error;
use crate::personality::linux::errno::{EBADF, EEXIST, EFAULT, EINTR, EINVAL, ELOOP, EMFILE, ENOENT, EPERM};
use crate::file::{self, Description, EventCounts};
use crate::personality::linux::kernel;
use crate::process;
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::{copy_to_user, user_range_ok};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Mutex;

pub const EPOLLIN: u32 = 0x1;
pub const EPOLLOUT: u32 = 0x4;
pub const EPOLLERR: u32 = 0x8;
pub const EPOLLHUP: u32 = 0x10;
pub const EPOLLRDNORM: u32 = 0x40;
pub const EPOLLWRNORM: u32 = 0x100;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLEXCLUSIVE: u32 = 1 << 28;
pub const EPOLLWAKEUP: u32 = 1 << 29;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;

/// The bits that say how to report, not what: never in what's reported,
/// and all a one-shot entry keeps once it has fired.
const PRIVATE_BITS: u32 = EPOLLWAKEUP | EPOLLONESHOT | EPOLLET | EPOLLEXCLUSIVE;

/// What an EPOLLEXCLUSIVE entry may ask for.
const EXCLUSIVE_OK_BITS: u32 = EPOLLIN | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLWAKEUP | EPOLLET | EPOLLEXCLUSIVE;

pub const EPOLL_CTL_ADD: u64 = 1;
pub const EPOLL_CTL_DEL: u64 = 2;
pub const EPOLL_CTL_MOD: u64 = 3;

/// The most links in a chain of epoll instances watching each other.
const MAX_NESTS: usize = 4;

/// `struct epoll_event` on x86-64: a u32 of events and a u64 of data,
/// packed (12 bytes).
const EVENT_SIZE: usize = 12;

/// The most events one `epoll_wait` may ask for: as many as fit in
/// INT_MAX bytes.
const MAX_EVENTS: u64 = i32::MAX as u64 / EVENT_SIZE as u64;

/// Where user memory ends (bit 47).
const USER_END: u64 = 0x0000_8000_0000_0000;

/// How many events go out to the program at a time, through the stack.
const CHUNK: usize = 32;

/// Held across `epoll_ctl`'s loop check and change, as Linux's
/// `epnested_mutex`, so two changes can't each pass the check and make a
/// loop together.
static CTL: Mutex<()> = Mutex::new(());

/// Every epoll instance, for finding which ones watch a given one (the
/// loop check's "how far up"). Dead ones are dropped as instances are
/// made.
static INSTANCES: Mutex<Vec<Weak<Description>>> = Mutex::new(Vec::new());

pub struct Epoll {
    entries: Vec<Entry>,
    /// How many changes `epoll_ctl` has made: an epoll instance watched
    /// by another has new events when that changes.
    changes: u64,
}

struct Entry {
    target: Weak<Description>,
    /// The descriptor number it was added with: part of its key.
    fd: i32,
    /// What's asked for, with EPOLLERR and EPOLLHUP always added, as
    /// Linux adds them.
    events: u32,
    data: u64,
    /// Edge-triggered: the target's event counts when it was last
    /// reported, or last found not ready. `None` until it's first looked
    /// at, or after EPOLL_CTL_MOD.
    seen: Option<EventCounts>,
}

/// One event found ready: what `epoll_wait` hands back, and what to mark
/// on its entry once it has.
#[derive(Clone, Copy)]
pub struct Ready {
    key: (usize, i32),
    events: u32,
    data: u64,
    counts: EventCounts,
}

impl Entry {
    fn key(&self) -> (usize, i32) {
        (Weak::as_ptr(&self.target) as usize, self.fd)
    }

    /// Asks for anything: not a one-shot entry that has fired.
    fn active(&self) -> bool {
        self.events & !PRIVATE_BITS != 0
    }

    /// What it has to report now (of what it asks for), and the target's
    /// event counts, and when to look again. `None` if the target has gone.
    fn look(&self, depth: usize) -> Option<(u32, EventCounts, Option<u64>)> {
        let target = self.target.upgrade()?;
        let status = file::status_of(&target, depth + 1);
        let mut mask = 0;
        if status.readable {
            mask |= EPOLLIN | EPOLLRDNORM;
        }
        if status.writable {
            mask |= EPOLLOUT | EPOLLWRNORM;
        }
        if status.hung_up {
            mask |= EPOLLHUP;
        }
        if status.error {
            mask |= EPOLLERR;
        }
        if status.read_hung_up {
            mask |= EPOLLRDHUP;
        }
        Some((mask & self.events, status.events, status.due))
    }

    /// Whether it may be reported: always, unless edge-triggered and
    /// nothing new has happened to it since it was last seen.
    fn armed(&self, counts: EventCounts) -> bool {
        if self.events & EPOLLET == 0 {
            return true;
        }
        match self.seen {
            None => true,
            Some(seen) => {
                (counts.input != seen.input && self.events & (EPOLLIN | EPOLLRDNORM) != 0)
                    || (counts.output != seen.output && self.events & (EPOLLOUT | EPOLLWRNORM) != 0)
            }
        }
    }
}

impl Epoll {
    pub fn new() -> Epoll {
        Epoll { entries: Vec::new(), changes: 0 }
    }

    /// What its own waiters sleep on, besides what it watches: woken by
    /// `epoll_ctl`.
    fn channel(&self) -> scheduler::Channel {
        self as *const Epoll as scheduler::Channel
    }

    /// Every channel a wait on this instance sleeps on: its own, and
    /// those of everything it watches (an epoll instance's, in turn).
    pub fn channels(&self, push: &mut dyn FnMut(scheduler::Channel)) {
        push(self.channel());
        for entry in &self.entries {
            if let Some(target) = entry.target.upgrade() {
                file::channels_of(&target, push);
            }
        }
    }

    /// Forget entries whose description has gone.
    fn prune(&mut self) {
        self.entries.retain(|entry| entry.target.strong_count() > 0);
    }

    /// For `poll` on it, or another epoll instance watching it: readable
    /// when something would be reported, as Linux's
    /// `__ep_eventpoll_poll`. Reports nothing (and so doesn't use up an
    /// edge).
    pub fn status(&mut self, depth: usize) -> file::PollStatus {
        let mut status = file::PollStatus::default();
        if depth > MAX_NESTS {
            return status;
        }
        self.prune();
        let mut counts = EventCounts { input: self.changes, output: 0 };
        for entry in self.entries.iter_mut().filter(|entry| entry.active()) {
            let Some((events, now, due)) = entry.look(depth) else { continue };
            status.due = file::sooner(status.due, due);
            counts.input = counts.input.wrapping_add(now.input).wrapping_add(now.output);
            if entry.armed(now) {
                if events != 0 {
                    status.readable = true;
                } else if entry.events & EPOLLET != 0 {
                    entry.seen = Some(now); // woken, but nothing to report
                }
            }
        }
        status.events = counts;
        status
    }

    /// What `epoll_wait` would report, at most `max` entries, without
    /// marking anything reported yet (`reported` does, for what reached
    /// the program). And when to look again, if there's nothing.
    fn ready(&mut self, max: usize) -> (Vec<Ready>, Option<u64>) {
        self.prune();
        let mut again = None;
        let mut found = Vec::new();
        for entry in self.entries.iter_mut().filter(|entry| entry.active()) {
            if found.len() == max {
                break;
            }
            let Some((events, counts, due)) = entry.look(0) else { continue };
            again = file::sooner(again, due);
            if !entry.armed(counts) {
                continue;
            }
            if events != 0 {
                found.push(Ready { key: entry.key(), events, data: entry.data, counts });
            } else if entry.events & EPOLLET != 0 {
                entry.seen = Some(counts);
            }
        }
        (found, again)
    }

    /// Mark what reached the program as reported: a one-shot entry asks
    /// for nothing more, an edge-triggered one waits for something new,
    /// and a level-triggered one goes to the back of the list, so one
    /// that's always ready can't crowd out the rest when `maxevents` is
    /// small (Linux re-queues it at the tail of its ready list).
    fn reported(&mut self, events: &[Ready]) {
        for event in events {
            let Some(index) = self.entries.iter().position(|entry| entry.key() == event.key) else { continue };
            let entry = &mut self.entries[index];
            if entry.events & EPOLLONESHOT != 0 {
                entry.events &= PRIVATE_BITS;
            } else if entry.events & EPOLLET != 0 {
                entry.seen = Some(event.counts);
            } else {
                let entry = self.entries.remove(index);
                self.entries.push(entry);
            }
        }
    }

    /// EPOLL_CTL_ADD, DEL or MOD of `target` as descriptor `fd`.
    fn change(&mut self, op: u64, target: &Arc<Description>, fd: i32, event: (u32, u64)) -> Result<(), Error> {
        self.prune();
        let key = (Arc::as_ptr(target) as usize, fd);
        let found = self.entries.iter().position(|entry| entry.key() == key);
        let (events, data) = (event.0 | EPOLLERR | EPOLLHUP, event.1);
        match (op, found) {
            (EPOLL_CTL_ADD, Some(_)) => return Err(EEXIST),
            (EPOLL_CTL_ADD, None) => {
                self.entries.push(Entry { target: Arc::downgrade(target), fd, events, data, seen: None })
            }
            (EPOLL_CTL_DEL, Some(index)) => drop(self.entries.remove(index)),
            (EPOLL_CTL_MOD, Some(index)) => {
                let entry = &mut self.entries[index];
                // Exclusive entries can't be changed, as on Linux.
                if entry.events & EPOLLEXCLUSIVE != 0 {
                    return Err(EINVAL);
                }
                entry.events = events;
                entry.data = data;
                entry.seen = None;
            }
            (EPOLL_CTL_DEL | EPOLL_CTL_MOD, None) => return Err(ENOENT),
            _ => return Err(EINVAL),
        }
        self.changes += 1;
        // A thread waiting on this instance looks again: what was added
        // or changed may be ready.
        scheduler::wake(self.channel());
        Ok(())
    }

    /// The epoll instances it watches.
    fn watched_instances(&self) -> Vec<Arc<Description>> {
        self.entries.iter().filter_map(|entry| entry.target.upgrade()).collect()
    }

    fn watches(&self, target: &Description) -> bool {
        self.entries.iter().any(|entry| core::ptr::eq(Weak::as_ptr(&entry.target), target))
    }
}

// ------------------------------------------------------------------
// The loop check, as Linux's `ep_loop_check`.
// ------------------------------------------------------------------

/// How many links of epoll instances go down from `instance` at most;
/// `Err` if one of them reaches `into` (adding `instance` to `into` would
/// make a loop) or it goes too deep.
fn depth_below(instance: &Description, into: &Description, level: usize) -> Result<usize, ()> {
    let watched = file::with_epoll(instance, |epoll| epoll.watched_instances()).unwrap_or_default();
    let mut deepest = 0;
    for target in watched.iter().filter(|target| file::is_epoll(target)) {
        if core::ptr::eq(Arc::as_ptr(target), into) || level > MAX_NESTS {
            return Err(());
        }
        deepest = deepest.max(depth_below(target, into, level + 1)? + 1);
        if deepest > MAX_NESTS {
            return Err(());
        }
    }
    Ok(deepest)
}

/// How many links of epoll instances go up from `instance` at most.
fn depth_above(instance: &Description, level: usize) -> usize {
    if level > MAX_NESTS {
        return level;
    }
    let all: Vec<Arc<Description>> = INSTANCES.lock().iter().filter_map(Weak::upgrade).collect();
    all.iter()
        .filter(|parent| file::with_epoll(parent, |epoll| epoll.watches(instance)).unwrap_or(false))
        .map(|parent| depth_above(parent, level + 1) + 1)
        .max()
        .unwrap_or(0)
}

/// Whether `target`, an epoll instance, may be added to `into`.
fn loop_check(into: &Description, target: &Description) -> Result<(), Error> {
    let below = depth_below(target, into, 0).map_err(|_| ELOOP)?;
    if below + 1 + depth_above(into, 0) > MAX_NESTS {
        return Err(ELOOP);
    }
    Ok(())
}

// ------------------------------------------------------------------
// The syscalls.
// ------------------------------------------------------------------

/// epoll_create1(flags): a new epoll instance. EPOLL_CLOEXEC (O_CLOEXEC)
/// is the only flag.
pub fn create(flags: u64) -> i64 {
    let flags = flags as u32 as u64;
    if flags & !file::O_CLOEXEC != 0 {
        return -EINVAL;
    }
    kernel(|| {
        let handle = file::epoll();
        let weak = Arc::downgrade(&handle);
        let fd = scheduler::fd_install(handle, flags & file::O_CLOEXEC != 0, 0).ok_or(EMFILE)?;
        let mut instances = INSTANCES.lock();
        instances.retain(|instance| instance.strong_count() > 0);
        instances.push(weak);
        Ok(fd as i64)
    })
}

/// epoll_create(size): the old form, where `size` must be positive and
/// is otherwise ignored.
pub fn create_sized(size: u64) -> i64 {
    if size as i32 <= 0 {
        return -EINVAL;
    }
    create(0)
}

/// epoll_ctl(epfd, op, fd, event). The checks come in Linux's order:
/// the event (EFAULT), the descriptors (EBADF), whether the target can
/// be watched at all (EPERM), then the rest (EINVAL, ELOOP, EEXIST,
/// ENOENT).
pub fn ctl(epfd: u64, op: u64, fd: u64, event_ptr: u64) -> i64 {
    let op = op as u32 as u64;
    let mut event = (0u32, 0u64);
    if op != EPOLL_CTL_DEL {
        if !user_range_ok(event_ptr, EVENT_SIZE, false) {
            return -EFAULT;
        }
        let mut raw = [0u8; EVENT_SIZE];
        crate::user_copy::copy_from_user(event_ptr, &mut raw);
        event = (u32::from_le_bytes(raw[0..4].try_into().unwrap()), u64::from_le_bytes(raw[4..12].try_into().unwrap()));
    }
    let (epfd, fd) = (epfd as i32, fd as i32);
    kernel(|| {
        let instance = descriptor(epfd)?;
        let target = descriptor(fd)?;
        if !file::can_poll(&target) {
            return Err(EPERM);
        }
        if Arc::ptr_eq(&instance, &target) || !file::is_epoll(&instance) {
            return Err(EINVAL);
        }
        let nested = file::is_epoll(&target);
        if op != EPOLL_CTL_DEL && event.0 & EPOLLEXCLUSIVE != 0 {
            if op == EPOLL_CTL_MOD || (op == EPOLL_CTL_ADD && (nested || event.0 & !EXCLUSIVE_OK_BITS != 0)) {
                return Err(EINVAL);
            }
        }
        let _guard = CTL.lock();
        if op == EPOLL_CTL_ADD && nested {
            loop_check(&instance, &target)?;
        }
        file::with_epoll(&instance, |epoll| epoll.change(op, &target, fd, event)).ok_or(EINVAL)??;
        Ok(0)
    })
}

/// The description descriptor `fd` refers to; EBADF for a negative or
/// closed one.
fn descriptor(fd: i32) -> Result<Arc<Description>, Error> {
    if fd < 0 {
        return Err(EBADF);
    }
    scheduler::fd_get(fd as u64).ok_or(EBADF)
}

/// epoll_wait(epfd, events, maxevents, timeout), with the timeout already
/// a deadline (`None`: forever). Waits until something is ready, the
/// deadline passes (0), or a signal arrives: EINTR, never restarted, as
/// on Linux whatever SA_RESTART says.
pub fn wait(epfd: u64, events_ptr: u64, max: u64, deadline: Option<u64>) -> i64 {
    let max = max as i32;
    if max <= 0 || max as u64 > MAX_EVENTS {
        return -EINVAL;
    }
    // Only that the array is in user memory (Linux's `access_ok`): a page
    // in it that isn't mapped is found when an event is copied there.
    if events_ptr.checked_add(max as u64 * EVENT_SIZE as u64).is_none_or(|end| end > USER_END) {
        return -EFAULT;
    }
    let epfd = epfd as i32;
    let checked = kernel(|| match file::is_epoll(&*descriptor(epfd)?) {
        true => Ok(0),
        false => Err(EINVAL),
    });
    if checked < 0 {
        return checked;
    }

    loop {
        // Watch everything first, then look: anything that happens after
        // the look wakes the sleep below.
        let mut channels = [0 as scheduler::Channel; scheduler::MAX_WAIT_CHANNELS + 1];
        let mut watched = 0;
        let found = with_kernel_page_table(|| {
            let instance = descriptor(epfd).ok()?;
            file::channels_of(&instance, &mut |channel| {
                if !channels[..watched].contains(&channel) && watched < channels.len() {
                    channels[watched] = channel;
                    watched += 1;
                }
            });
            Some(instance)
        });
        // Closed by another thread meanwhile.
        let Some(instance) = found else { return -EBADF };
        let wait = scheduler::Wait::new(&channels[..watched], deadline);

        let (delivered, again) = deliver(&instance, events_ptr, max as usize);
        with_kernel_page_table(|| drop(instance));
        if delivered != 0 || deadline.is_some_and(|d| crate::time::uptime_nanos() >= d) {
            return delivered;
        }
        if process::interrupted() {
            return -EINTR;
        }
        wait.until(file::sooner(deadline, again));
        wait.sleep();
    }
}

/// Hand what's ready on `instance` to the program's array: how many went
/// there, 0 if nothing was ready, or EFAULT if none could be written.
/// Only what was written counts as reported. And when to look again.
fn deliver(instance: &Description, events_ptr: u64, max: usize) -> (i64, Option<u64>) {
    // On the heap, so only touched under the kernel's page table.
    let (ready, again) = with_kernel_page_table(|| file::with_epoll(instance, |epoll| epoll.ready(max)).unwrap_or_default());
    let total = with_kernel_page_table(|| ready.len());
    let mut written = 0;
    'out: while written < total {
        let mut chunk = [0u8; CHUNK * EVENT_SIZE];
        let n = (total - written).min(CHUNK);
        with_kernel_page_table(|| {
            for (i, event) in ready[written..written + n].iter().enumerate() {
                chunk[i * EVENT_SIZE..i * EVENT_SIZE + 4].copy_from_slice(&event.events.to_le_bytes());
                chunk[i * EVENT_SIZE + 4..(i + 1) * EVENT_SIZE].copy_from_slice(&event.data.to_le_bytes());
            }
        });
        for i in 0..n {
            let at = events_ptr + ((written + i) * EVENT_SIZE) as u64;
            if !user_range_ok(at, EVENT_SIZE, true) {
                written += i;
                break 'out;
            }
            copy_to_user(at, &chunk[i * EVENT_SIZE..(i + 1) * EVENT_SIZE]);
        }
        written += n;
    }
    with_kernel_page_table(|| {
        file::with_epoll(instance, |epoll| epoll.reported(&ready[..written]));
        drop(ready);
    });
    if written == 0 && total > 0 {
        return (-EFAULT, again);
    }
    (written as i64, again)
}

/// EFD_SEMAPHORE.
const EFD_SEMAPHORE: u64 = 1;

/// eventfd2(initval, flags): a new eventfd holding `initval` (an unsigned
/// int). EFD_CLOEXEC, EFD_NONBLOCK and EFD_SEMAPHORE are the flags.
pub fn eventfd(initval: u64, flags: u64) -> i64 {
    let flags = flags as u32 as u64;
    if flags & !(file::O_CLOEXEC | file::O_NONBLOCK | EFD_SEMAPHORE) != 0 {
        return -EINVAL;
    }
    kernel(|| {
        let handle = file::eventfd(initval as u32 as u64, flags, flags & EFD_SEMAPHORE != 0);
        let fd = scheduler::fd_install(handle, flags & file::O_CLOEXEC != 0, 0).ok_or(EMFILE)?;
        Ok(fd as i64)
    })
}
