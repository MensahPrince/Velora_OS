// File locks: `flock`, which locks a whole file, and `fcntl`'s record locks,
// which lock a range of its bytes. Both are advisory: they keep out only
// programs that ask for them too.
//
// A `flock` lock belongs to an open file description (so to every
// descriptor made from it by `dup` or `fork`) and goes with it. A record
// lock belongs to a process: `fork` doesn't copy it, `execve` keeps it, and
// closing any descriptor of the file, not only the one it was made
// through, gives it up. An "open file description" record lock (F_OFD_*)
// has a record's range and `flock`'s owner. The two kinds don't see each
// other.
//
// Checked against Linux's fs/locks.c for behaviour; the code is Velora's
// own.

use crate::error::Error;
use crate::scheduler::{self, Channel, Pid};
use alloc::vec::Vec;
use spin::Mutex;

/// The last byte there can be: a range to the end of the file, however
/// long it gets, ends here.
pub const TO_END: u64 = i64::MAX as u64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Process(Pid),
    /// An open file description, by its address.
    Open(usize),
}

/// A lock on bytes `start` to `end`, the last included, of file `file`: an
/// inode number, or for something not on the disk its description's
/// address (`file::lock_key`).
#[derive(Clone, Copy)]
pub struct Record {
    pub file: u64,
    pub owner: Owner,
    pub exclusive: bool,
    pub start: u64,
    pub end: u64,
}

struct Whole {
    file: u64,
    owner: usize,
    exclusive: bool,
}

/// A thread asleep until `blocker` gives something up.
struct Waiter {
    thread: Pid,
    owner: Owner,
    blocker: Owner,
}

struct Locks {
    whole: Vec<Whole>,
    records: Vec<Record>,
    waiters: Vec<Waiter>,
}

/// Every lock there is. A leaf lock: nothing else is taken under it.
static LOCKS: Mutex<Locks> = Mutex::new(Locks { whole: Vec::new(), records: Vec::new(), waiters: Vec::new() });

/// Run `f` on the locks with interrupts off: a thread can be ended, and its
/// descriptors closed, from the timer interrupt, which must never find
/// them held by whoever it interrupted.
fn with<R>(f: impl FnOnce(&mut Locks) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut LOCKS.lock()))
}

/// What waiting for a lock sleeps on: any lock being given up.
pub fn channel() -> Channel {
    &LOCKS as *const _ as Channel
}

impl Locks {
    /// The first of somebody else's records in the way of `wanted`.
    fn in_the_way(&self, wanted: &Record) -> Option<Record> {
        self.records
            .iter()
            .filter(|r| r.file == wanted.file && r.owner != wanted.owner && (r.exclusive || wanted.exclusive))
            .filter(|r| r.start <= wanted.end && wanted.start <= r.end)
            .min_by_key(|r| r.start)
            .copied()
    }

    /// Cut `start` to `end` out of `owner`'s records on `file`. Whether
    /// there was anything there.
    fn cut(&mut self, file: u64, owner: Owner, start: u64, end: u64) -> bool {
        let mut pieces = Vec::new();
        let mut any = false;
        self.records.retain(|r| {
            if r.file != file || r.owner != owner || r.start > end || start > r.end {
                return true;
            }
            any = true;
            if r.start < start {
                pieces.push(Record { end: start - 1, ..*r });
            }
            if r.end > end {
                pieces.push(Record { start: end + 1, ..*r });
            }
            false
        });
        self.records.append(&mut pieces);
        any
    }

    /// Add a record nothing is in the way of, joined with its owner's of
    /// the same kind on either side of it.
    fn add(&mut self, mut new: Record) {
        self.records.retain(|r| {
            let beside = r.end.checked_add(1) == Some(new.start) || new.end.checked_add(1) == Some(r.start);
            if r.file != new.file || r.owner != new.owner || r.exclusive != new.exclusive || !beside {
                return true;
            }
            new.start = new.start.min(r.start);
            new.end = new.end.max(r.end);
            false
        });
        self.records.push(new);
    }

    /// `owner` gave something up: whoever waited for it is about to look
    /// again, and isn't waiting for it any more.
    fn gave_up(&mut self, owner: Owner) {
        self.waiters.retain(|w| w.blocker != owner);
    }

    /// Whether `blocker` is itself waiting, perhaps through others, for
    /// `owner`.
    fn would_deadlock(&self, owner: Owner, mut blocker: Owner) -> bool {
        // Threads of one process can wait for several things at once, which
        // could make this go round for ever.
        for _ in 0..10 {
            match self.waiters.iter().find(|w| w.owner == blocker) {
                Some(w) if w.blocker == owner => return true,
                Some(w) => blocker = w.blocker,
                None => return false,
            }
        }
        false
    }
}

/// flock: take the lock on `file` for the description at `owner`, shared or
/// `exclusive`, or give it up for `None`. WouldWait if somebody else's is in
/// the way. As on Linux, changing from one kind to the other gives up the
/// old one first, and it stays given up if the new one can't be had.
pub fn lock_whole(file: u64, owner: usize, exclusive: Option<bool>) -> Result<(), Error> {
    let (freed, result) = with(|locks| {
        if locks.whole.iter().any(|l| l.owner == owner && Some(l.exclusive) == exclusive) {
            return (false, Ok(()));
        }
        let before = locks.whole.len();
        locks.whole.retain(|l| l.owner != owner);
        let freed = locks.whole.len() != before;
        let result = match exclusive {
            None => Ok(()),
            Some(exclusive) if locks.whole.iter().any(|l| l.file == file && (exclusive || l.exclusive)) => Err(Error::WouldWait),
            Some(exclusive) => {
                locks.whole.push(Whole { file, owner, exclusive });
                Ok(())
            }
        };
        (freed, result)
    });
    if freed {
        scheduler::wake(channel());
    }
    result
}

/// F_SETLK: take `wanted`, replacing what its owner had there. WouldWait if
/// somebody else's is in the way; with `wait` (F_SETLKW), the caller is then
/// noted as waiting for it, until `stop_waiting`, or it's Deadlock if they
/// are waiting for the caller.
pub fn lock_record(wanted: Record, wait: bool) -> Result<(), Error> {
    let changed = with(|locks| {
        if let Some(other) = locks.in_the_way(&wanted) {
            // An open file description doesn't wait: any process that has
            // it might give its lock up.
            if wait && matches!(wanted.owner, Owner::Process(_)) {
                if locks.would_deadlock(wanted.owner, other.owner) {
                    return Err(Error::Deadlock);
                }
                let thread = scheduler::current_pid();
                locks.waiters.retain(|w| w.thread != thread);
                locks.waiters.push(Waiter { thread, owner: wanted.owner, blocker: other.owner });
            }
            return Err(Error::WouldWait);
        }
        let changed = locks.cut(wanted.file, wanted.owner, wanted.start, wanted.end);
        locks.add(wanted);
        if changed {
            locks.gave_up(wanted.owner); // exclusive to shared lets others in
        }
        Ok(changed)
    })?;
    if changed {
        scheduler::wake(channel());
    }
    Ok(())
}

/// The running thread is done waiting, whichever way it went.
pub fn stop_waiting() {
    let thread = scheduler::current_pid();
    with(|locks| locks.waiters.retain(|w| w.thread != thread));
}

/// F_UNLCK: give up what `owner` has of bytes `start` to `end`.
pub fn unlock_record(file: u64, owner: Owner, start: u64, end: u64) {
    let freed = with(|locks| {
        let freed = locks.cut(file, owner, start, end);
        if freed {
            locks.gave_up(owner);
        }
        freed
    });
    if freed {
        scheduler::wake(channel());
    }
}

/// F_GETLK: the lock that would be in the way of `wanted`, if any.
pub fn find_record(wanted: &Record) -> Option<Record> {
    with(|locks| locks.in_the_way(wanted))
}

/// An open file description, at address `owner`, is going away.
pub fn description_closed(owner: usize) {
    release(|l| l.owner == owner, Owner::Open(owner));
}

/// Process `pid` is ending.
pub fn process_ended(pid: Pid) {
    release(|_| false, Owner::Process(pid));
}

fn release(whole: impl Fn(&Whole) -> bool, owner: Owner) {
    let freed = with(|locks| {
        let before = locks.whole.len() + locks.records.len();
        locks.whole.retain(|l| !whole(l));
        locks.records.retain(|r| r.owner != owner);
        let freed = locks.whole.len() + locks.records.len() != before;
        if freed {
            locks.gave_up(owner);
        }
        freed
    });
    if freed {
        scheduler::wake(channel());
    }
}
