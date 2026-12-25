// ============================================================
// timerfd.rs
// Timers that are descriptors, as Linux has them (`timerfd_create`):
// readable once their time has come, so that a program can wait for one
// together with everything else it waits for.
//
// Nothing runs when a timer is due. What it has done is worked out from the
// clock whenever somebody looks (`look`), and whoever waits for it sleeps
// until `due` (see `PollStatus::due`).
//
// A timer that repeats counts the first time only, until it's read or asked
// about; then the times it missed are added. So one that nobody reads wakes
// its program once, not forever, as on Linux.
// ============================================================

use crate::file::EventCounts;
use crate::scheduler;

#[derive(Default)]
pub struct Timer {
    /// When it's due next (nanoseconds since boot; before 0 is long ago).
    /// None if it isn't set.
    next: Option<i64>,
    /// How long after that again. 0: only once.
    interval: i64,
    /// It was due, and `catch_up` hasn't been called since.
    rang: bool,
    /// How often it was due since it was last read.
    count: u64,
    events: EventCounts,
    /// Times given to it are the wall clock's. (It counts since boot anyhow.)
    pub wall: bool,
}

impl Timer {
    pub fn new(wall: bool) -> Timer {
        Timer { wall, ..Timer::default() }
    }

    /// What those waiting for it sleep on, besides the clock: woken when it's
    /// set.
    pub fn channel(&self) -> scheduler::Channel {
        self as *const Timer as scheduler::Channel
    }

    fn look(&mut self, now: i64) {
        if !self.rang && self.next.is_some_and(|next| next <= now) {
            self.rang = true;
            self.count += 1;
            self.events.input += 1;
        }
    }

    /// Count the times it was due since `look` saw the first, and go on to
    /// the next one.
    fn catch_up(&mut self, now: i64) {
        self.look(now);
        let Some(next) = self.next.filter(|_| self.rang) else { return };
        self.rang = false;
        self.next = None;
        if self.interval > 0 {
            let times = now.saturating_sub(next) / self.interval;
            self.count += times as u64;
            // (Past the end of time: it's never due again.)
            self.next = times.checked_add(1).and_then(|times| self.interval.checked_mul(times)).and_then(|more| next.checked_add(more));
        }
    }

    /// Have it due at `next`, and every `interval` after that.
    pub fn set(&mut self, next: Option<i64>, interval: i64) {
        *self = Timer { next, interval, rang: false, count: 0, events: self.events, wall: self.wall };
        scheduler::wake(self.channel());
    }

    /// How long until it's due (0 if it isn't set), and its interval.
    pub fn left(&mut self, now: i64) -> (i64, i64) {
        self.catch_up(now);
        (self.next.map_or(0, |next| next.saturating_sub(now).max(1)), self.interval)
    }

    /// How often it was due since the last time. None if it wasn't.
    pub fn take(&mut self, now: i64) -> Option<u64> {
        self.look(now);
        if self.count == 0 {
            return None;
        }
        self.catch_up(now);
        Some(core::mem::take(&mut self.count))
    }

    /// Whether there's something to read, what has happened to it so far, and
    /// when to look again.
    pub fn status(&mut self, now: i64) -> (bool, EventCounts, Option<u64>) {
        self.look(now);
        let due = self.next.filter(|_| !self.rang).map(|next| next as u64);
        (self.count > 0, self.events, due)
    }
}

/// The time that timers count in.
pub fn now() -> i64 {
    crate::time::uptime_nanos() as i64
}
