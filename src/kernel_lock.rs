// ============================================================
// kernel_lock.rs
// The one lock around the whole kernel: a core has it exactly while it runs
// the kernel's code, and gives it back when it goes on with a program or has
// nothing to do. So programs run at once on every core, and the kernel on
// one at a time, as all of it was written for.
//
// It's the core's, not a thread's. A thread that sleeps or is preempted in
// the kernel does so on a core that has the lock, and that core goes on with
// it; when the thread goes on, maybe elsewhere, that's again on a core that
// has it.
//
// What "interrupts off" promised is still true: with them on, the timer may
// let another thread go first, or another core (`let_others`), and with them
// off nothing comes between.
//
// Whoever is there first gets it, but a core that gives it back lets those who
// wait go before it comes again (`release`), so none waits for long. Strictly
// in the order they came would be fairer, and is much slower in a virtual
// machine with more cores than the real one has free: it's often the turn of
// one that isn't running.
// ============================================================

use crate::apic;
use crate::this_core;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use x86_64::instructions::interrupts;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::PhysFrame;

/// Each on its own line of the cache.
#[repr(align(64))]
struct Line(AtomicU32);

/// Whether a core has it: the first does from the start
/// (`this_core::Block::has_kernel`). And how many wait.
static TAKEN: Line = Line(AtomicU32::new(1));
static WAITING: Line = Line(AtomicU32::new(0));

/// How often a core that gave it back looks whether another has taken it,
/// before it goes on: a few microseconds. One that waits takes it in a tenth
/// of that, if it's running at all.
const LOOKS: u32 = 50;

/// The kernel has panicked: whoever comes is to stay out, for good.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Have every other core stop as soon as it comes to the kernel.
pub fn stop_others() {
    STOPPED.store(true, Ordering::SeqCst);
}

/// Take it, waiting for as long as another core has it. Interrupts must be
/// off, and this core mustn't have it.
pub fn acquire() {
    let core = this_core::block();
    assert!(!core.has_kernel.load(Ordering::Relaxed), "the kernel's lock taken twice");
    // From here on it touches no program's memory: see `pause_others`.
    core.in_program.store(false, Ordering::Release);
    if TAKEN.0.swap(1, Ordering::Acquire) != 0 {
        WAITING.0.fetch_add(1, Ordering::Relaxed);
        loop {
            if STOPPED.load(Ordering::Relaxed) {
                loop {
                    interrupts::disable();
                    x86_64::instructions::hlt();
                }
            }
            if TAKEN.0.load(Ordering::Relaxed) == 0 && TAKEN.0.swap(1, Ordering::Acquire) == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        WAITING.0.fetch_sub(1, Ordering::Relaxed);
    }
    // The clock is read after this, not before: it mustn't seem to have gone
    // back since another core read it.
    unsafe { core::arch::x86_64::_mm_lfence() };
    core.has_kernel.store(true, Ordering::Relaxed);
    core.idle.store(false, Ordering::Relaxed);
    if core.stale.load(Ordering::Relaxed) {
        core.stale.store(false, Ordering::Relaxed);
        let (table, flags) = Cr3::read();
        unsafe { Cr3::write(table, flags) };
    }
}

/// Give it back, to go on with a program (`to_program`) or to do nothing.
/// Interrupts must be off, and stay off until then.
pub fn release(to_program: bool) {
    let core = this_core::block();
    core.in_program.store(to_program, Ordering::Relaxed);
    core.has_kernel.store(false, Ordering::Relaxed);
    TAKEN.0.store(0, Ordering::Release);
    for _ in 0..LOOKS {
        if WAITING.0.load(Ordering::Relaxed) == 0 || TAKEN.0.load(Ordering::Relaxed) != 0 {
            break;
        }
        core::hint::spin_loop();
    }
}

/// Let the cores that wait for it go first, if there are any. Only where the
/// running thread could be preempted too.
pub fn let_others() {
    interrupts::without_interrupts(|| {
        if WAITING.0.load(Ordering::Relaxed) != 0 {
            release(false);
            acquire();
        }
    });
}

/// An interrupt's stay in the kernel: takes the lock, unless it interrupted
/// the kernel itself, and gives it back at the end.
pub struct Interrupt {
    took: bool,
    from_program: bool,
}

impl Interrupt {
    /// `code_segment`: of what was interrupted.
    pub fn enter(code_segment: u64) -> Interrupt {
        let took = !this_core::block().has_kernel.load(Ordering::Relaxed);
        if took {
            acquire();
        }
        Interrupt { took, from_program: code_segment & 3 == 3 }
    }

    /// Whether it was the kernel's own work that was interrupted.
    pub fn of_kernel(&self) -> bool {
        !self.took
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        // (By now the thread may be on another core, which has it as well.)
        if self.took {
            interrupts::disable();
            release(self.from_program);
        }
    }
}

/// Interrupt core `number`: it looks at what there is for its thread, if it's
/// running a program, and at what there is to do, if nothing.
pub fn call(number: usize) {
    let apic = this_core::block_of(number).apic.load(Ordering::Relaxed);
    apic::send(apic, apic::Message::Interrupt(crate::interrupts::CALL_VECTOR));
}

/// Make sure that no other core is using the page tables at `table`, before
/// taking pages away or allowing less: a core remembers what it has looked
/// up. Those running a program there are called into the kernel, where they
/// wait for the lock, and forget it all before they go on.
///
/// Before or after changing them: if after, then before the pages are used for
/// anything else. (If before, the change has to come while interrupts are
/// still off.) This core's own memory of them is
/// the caller's to see to.
pub fn pause_others(table: PhysFrame) {
    pause(Some(table.start_address().as_u64()));
}

/// Have every other core that's running a program, whichever it is, come into
/// the kernel: whatever it wrote before that is seen by all, and it sees what
/// they wrote.
pub fn pause_all() {
    interrupts::without_interrupts(|| pause(None));
}

/// Those that use `table`, or all of them.
fn pause(table: Option<u64>) {
    debug_assert!(!interrupts::are_enabled());
    let this = this_core::number();
    for number in this_core::numbers(this_core::used() & !(1 << this)) {
        let core = this_core::block_of(number);
        if table.is_some_and(|table| core.table.load(Ordering::Relaxed) != table) {
            continue;
        }
        core.stale.store(true, Ordering::Relaxed);
        if core.in_program.load(Ordering::Acquire) {
            call(number);
            while core.in_program.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
    }
}
