// ============================================================
// waitable.rs
// Things a thread can wait for by a handle: events, mutexes, semaphores, and
// threads, which are waited for until they end. For systems that have those
// as Windows does. (Linux's programs have futexes instead: src/futex.rs.)
//
// Whoever sets an event off, or gives a mutex back, hands it to a waiting
// thread there and then, before that thread runs. Programs count on it: an
// event set twice lets two threads go on, even if the first hasn't run yet by
// the second time. If it only woke them to look for themselves, they'd find it
// set once.
//
// A thread can wait for several at once, for any of them or for all. Waiting
// for all takes none until it can have every one.
//
// All of this runs under the kernel's page table, since it's on the heap, and
// each step with interrupts off, so nothing comes between (src/kernel_lock.rs).
// No two states are ever locked at once.
// ============================================================

use crate::error::Error;
use crate::process;
use crate::scheduler::{self, Pid, Wait};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use x86_64::instructions::interrupts::without_interrupts;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Set or not. One that `stays` set lets everyone go on until it's reset;
    /// the other kind lets one thread go on, and is reset by that.
    Event { stays: bool },
    /// One thread's at a time, which may take it again.
    Mutex,
    /// So many can have it at once.
    Semaphore { most: u32 },
    /// Set once the thread has ended.
    Thread,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Event { .. } => "event",
            Kind::Mutex => "mutex",
            Kind::Semaphore { .. } => "semaphore",
            Kind::Thread => "thread",
        }
    }

    /// Whether both are events, or both mutexes, and so on.
    fn same_as(self, other: Kind) -> bool {
        core::mem::discriminant(&self) == core::mem::discriminant(&other)
    }
}

struct State {
    /// A semaphore's count. For an event or a thread, 1 if it's set.
    count: u32,
    /// Whose a mutex is, or 0; and which thread a thread is, or 0 before it
    /// has started.
    thread: Pid,
    /// How often a mutex's owner has taken it.
    taken: u32,
    /// The mutex's last owner ended without giving it back.
    abandoned: bool,
    /// What a thread's program calls its priority. It changes nothing.
    priority: i32,
    /// What a thread said as it ended.
    code: Option<u32>,
    /// Who waits for it, in the order they came.
    waiters: Vec<Arc<Waiter>>,
    /// The mutexes a thread has, or has had.
    mutexes: Vec<Weak<Waitable>>,
}

pub struct Waitable {
    pub kind: Kind,
    state: spin::Mutex<State>,
}

/// A thread that waits.
pub struct Waiter {
    thread: Arc<Waitable>,
    pid: Pid,
    objects: Vec<Arc<Waitable>>,
    all: bool,
    /// `PENDING`, or what it got: see `Waited::pack`.
    result: AtomicU32,
}

const PENDING: u32 = u32::MAX;
const ABANDONED: u32 = 1 << 31;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Waited {
    /// It got this one of them (the first, if it waited for all). `abandoned`
    /// if it's a mutex whose last owner ended without giving it back.
    Got { index: usize, abandoned: bool },
    TimedOut,
    /// The process, or this thread, is to end.
    Interrupted,
}

impl Waiter {
    /// `thread`, which is `pid`, wants any of `objects`, or all of them.
    pub fn new(thread: Arc<Waitable>, pid: Pid, objects: Vec<Arc<Waitable>>, all: bool) -> Arc<Waiter> {
        Arc::new(Waiter { thread, pid, objects, all, result: AtomicU32::new(PENDING) })
    }

    /// What it has got, if it has.
    pub fn result(&self) -> Option<Waited> {
        match self.result.load(Ordering::Relaxed) {
            PENDING => None,
            got => Some(Waited::Got { index: (got & !ABANDONED) as usize, abandoned: got & ABANDONED != 0 }),
        }
    }

    /// Take what it waits for if that can be had now, or else join those who are
    /// waiting for it.
    pub fn join(self: &Arc<Self>) {
        without_interrupts(|| match self.take() {
            Some(got) => self.result.store(got, Ordering::Relaxed),
            None => {
                for object in &self.objects {
                    object.with(|state| state.waiters.push(self.clone()));
                }
            }
        });
    }

    /// Not any more. What it was given until now counts.
    pub fn leave(self: &Arc<Self>) {
        without_interrupts(|| {
            for object in &self.objects {
                object.with(|state| state.waiters.retain(|other| !Arc::ptr_eq(other, self)));
            }
        });
    }

    /// Take what it waits for, if that can be had now.
    fn take(&self) -> Option<u32> {
        if self.all {
            if !self.objects.iter().all(|object| object.free_for(self.pid)) {
                return None;
            }
            let mut abandoned = false;
            for object in &self.objects {
                abandoned |= object.taken_by(&self.thread, self.pid);
            }
            return Some(if abandoned { ABANDONED } else { 0 });
        }
        let index = self.objects.iter().position(|object| object.free_for(self.pid))?;
        let abandoned = self.objects[index].taken_by(&self.thread, self.pid);
        Some(index as u32 | if abandoned { ABANDONED } else { 0 })
    }
}

impl Waitable {
    fn new(kind: Kind, count: u32, thread: Pid) -> Arc<Waitable> {
        let state = State { count, thread, taken: 0, abandoned: false, priority: 0, code: None, waiters: Vec::new(), mutexes: Vec::new() };
        Arc::new(Waitable { kind, state: spin::Mutex::new(state) })
    }

    pub fn event(stays: bool, set: bool) -> Arc<Waitable> {
        Waitable::new(Kind::Event { stays }, set as u32, 0)
    }

    pub fn mutex() -> Arc<Waitable> {
        Waitable::new(Kind::Mutex, 0, 0)
    }

    pub fn semaphore(count: u32, most: u32) -> Arc<Waitable> {
        Waitable::new(Kind::Semaphore { most }, count, 0)
    }

    /// Thread `pid`, or one that's still to be started (0).
    pub fn thread(pid: Pid) -> Arc<Waitable> {
        Waitable::new(Kind::Thread, 0, pid)
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        without_interrupts(|| f(&mut self.state.lock()))
    }

    /// Whether `pid` could have it now.
    fn free_for(&self, pid: Pid) -> bool {
        self.with(|state| match self.kind {
            Kind::Mutex => state.thread == 0 || state.thread == pid,
            _ => state.count > 0,
        })
    }

    /// `thread`, which is `pid`, gets it. True if it was abandoned.
    fn taken_by(self: &Arc<Self>, thread: &Waitable, pid: Pid) -> bool {
        let abandoned = self.with(|state| {
            match self.kind {
                Kind::Event { stays: true } | Kind::Thread => {}
                Kind::Event { stays: false } => state.count = 0,
                Kind::Semaphore { .. } => state.count = state.count.saturating_sub(1),
                Kind::Mutex => {
                    state.thread = pid;
                    state.taken = state.taken.saturating_add(1);
                    return core::mem::take(&mut state.abandoned);
                }
            }
            false
        });
        if self.kind == Kind::Mutex {
            thread.with(|state| {
                state.mutexes.retain(|mutex| mutex.strong_count() > 0 && mutex.as_ptr() != Arc::as_ptr(self));
                state.mutexes.push(Arc::downgrade(self));
            });
        }
        abandoned
    }

    /// Give it to those who wait for it, as long as there's something to give.
    fn hand_over(&self) {
        without_interrupts(|| {
            let waiters = self.with(|state| state.waiters.clone());
            for waiter in &waiters {
                if waiter.result.load(Ordering::Relaxed) == PENDING
                    && self.free_for(waiter.pid)
                    && let Some(result) = waiter.take()
                {
                    waiter.result.store(result, Ordering::Relaxed);
                    scheduler::wake_thread(waiter.pid);
                }
            }
        });
    }

    /// Set or reset an event. Which it was.
    pub fn set(&self, on: bool) -> bool {
        without_interrupts(|| {
            let before = self.with(|state| core::mem::replace(&mut state.count, on as u32));
            if on {
                self.hand_over();
            }
            before != 0
        })
    }

    /// Let those go on who are waiting for an event just now, and no others.
    pub fn pulse(&self) -> bool {
        without_interrupts(|| {
            let before = self.set(true);
            self.set(false);
            before
        })
    }

    /// Add to a semaphore. What it was, or None if that's too many.
    pub fn add(&self, count: u32) -> Option<u32> {
        let Kind::Semaphore { most } = self.kind else { return None };
        without_interrupts(|| {
            let before = self.with(|state| {
                let sum = state.count.checked_add(count).filter(|&sum| sum <= most)?;
                Some(core::mem::replace(&mut state.count, sum))
            })?;
            self.hand_over();
            Some(before)
        })
    }

    /// The running thread gives a mutex back, once for each time it took it.
    /// How often it had, or None if it isn't its.
    pub fn give_back(&self) -> Option<u32> {
        let pid = scheduler::current_pid();
        without_interrupts(|| {
            let before = self.with(|state| {
                if state.thread != pid {
                    return None;
                }
                let before = state.taken;
                state.taken -= 1;
                if state.taken == 0 {
                    state.thread = 0;
                }
                Some(before)
            })?;
            if before == 1 {
                self.hand_over();
            }
            Some(before)
        })
    }

    /// The running thread takes a mutex that was just made.
    pub fn take_new(self: &Arc<Self>) {
        self.taken_by(&own(), scheduler::current_pid());
    }

    /// Which thread it is: 0 if it hasn't started.
    pub fn pid(&self) -> Pid {
        self.with(|state| state.thread)
    }

    pub fn set_pid(&self, pid: Pid) {
        self.with(|state| state.thread = pid);
    }

    pub fn priority(&self) -> i32 {
        self.with(|state| state.priority)
    }

    pub fn set_priority(&self, priority: i32) {
        self.with(|state| state.priority = priority);
    }

    /// What a thread is going to have ended with. The first to say so counts.
    pub fn set_code(&self, code: u32) {
        self.with(|state| {
            state.code.get_or_insert(code);
        });
    }

    /// The same, or None while it runs.
    pub fn code(&self) -> Option<u32> {
        self.with(|state| (state.count > 0).then_some(state.code.unwrap_or(0)))
    }

    /// The thread has ended. The mutexes it had are abandoned.
    pub fn ended(&self) {
        without_interrupts(|| {
            let (pid, mutexes) = self.with(|state| {
                state.count = 1;
                (state.thread, core::mem::take(&mut state.mutexes))
            });
            for mutex in mutexes.iter().filter_map(Weak::upgrade) {
                let was_its = mutex.with(|state| {
                    let its = state.thread == pid && state.taken > 0;
                    if its {
                        (state.thread, state.taken, state.abandoned) = (0, 0, true);
                    }
                    its
                });
                if was_its {
                    mutex.hand_over();
                }
            }
            self.hand_over();
        });
    }
}

/// The running thread.
pub fn own() -> Arc<Waitable> {
    scheduler::current_waitable(Waitable::thread)
}

/// Wait for any of `objects`, or for all of them, until `deadline`
/// (nanoseconds since boot).
pub fn wait(objects: Vec<Arc<Waitable>>, all: bool, deadline: Option<u64>) -> Waited {
    let waiter = Waiter::new(own(), scheduler::current_pid(), objects, all);
    let late = || deadline.is_some_and(|deadline| crate::time::uptime_nanos() >= deadline);
    let wait = Wait::new(&[], deadline);
    waiter.join();
    let mut interrupted = false;
    while waiter.result().is_none() && !late() {
        interrupted = process::interrupted();
        if interrupted {
            break;
        }
        wait.sleep();
    }
    // From here on nobody gives it anything. What it was given before counts,
    // even if its time ran out meanwhile.
    waiter.leave();
    waiter.result().unwrap_or(if interrupted { Waited::Interrupted } else { Waited::TimedOut })
}

// ------------------------------------------------------------
// Names
// ------------------------------------------------------------

/// Those with a name, which another program of the same user can open by it.
/// They go when nobody has them open any more.
static NAMES: spin::Mutex<BTreeMap<(u32, String), Weak<Waitable>>> = spin::Mutex::new(BTreeMap::new());

fn key(name: &str) -> (u32, String) {
    (scheduler::current_credentials().user.effective, String::from(name))
}

/// The one of that name, if there is one. `InvalidArgument` if it's of another
/// kind than `kind`.
pub fn find(name: &str, kind: Kind) -> Result<Option<Arc<Waitable>>, Error> {
    let key = key(name);
    let found = without_interrupts(|| NAMES.lock().get(&key).and_then(Weak::upgrade));
    match found {
        Some(object) if !object.kind.same_as(kind) => Err(Error::InvalidArgument),
        found => Ok(found),
    }
}

/// `new` by that name, or the one there already is, and whether it was there.
pub fn name(new: Arc<Waitable>, name: &str) -> Result<(Arc<Waitable>, bool), Error> {
    let key = key(name);
    without_interrupts(|| {
        if let Some(object) = find(name, new.kind)? {
            return Ok((object, true));
        }
        let mut names = NAMES.lock();
        names.retain(|_, object| object.strong_count() > 0);
        names.insert(key, Arc::downgrade(&new));
        Ok((new, false))
    })
}
