// ============================================================
// signals.rs
// C's signals, as far as a program sends them to itself. Ctrl+C and crashes
// don't come here yet: they end the program.
// ============================================================

use crate::errors::{EINVAL, set_errno};
use crate::start::end_now;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub const SIGABRT: i32 = 22;
/// SIGINT, SIGILL, SIGFPE, SIGSEGV, SIGTERM, SIGBREAK and SIGABRT.
const SIGNALS: [i32; 7] = [2, 4, 8, 11, 15, 21, SIGABRT];

const DEFAULT: usize = 0;
const IGNORE: usize = 1;
const REFUSED: usize = usize::MAX;

/// What the program has set for each.
static HANDLERS: [AtomicUsize; SIGNALS.len()] = [const { AtomicUsize::new(DEFAULT) }; SIGNALS.len()];

fn handler(signal: i32) -> Option<&'static AtomicUsize> {
    let found = SIGNALS.iter().position(|&s| s == signal);
    if found.is_none() {
        set_errno(EINVAL);
    }
    found.map(|i| &HANDLERS[i])
}

/// The one there was before.
#[unsafe(no_mangle)]
pub extern "C" fn signal(signal: i32, new: usize) -> usize {
    handler(signal).map_or(REFUSED, |handler| handler.swap(new, Relaxed))
}

#[unsafe(no_mangle)]
pub extern "C" fn raise(signal: i32) -> i32 {
    let Some(handler) = handler(signal) else { return -1 };
    match handler.load(Relaxed) {
        DEFAULT => end_now(3),
        IGNORE => {}
        address => {
            // It's for once, until it's set again.
            handler.store(DEFAULT, Relaxed);
            // SAFETY: a function the program gave for this.
            unsafe { core::mem::transmute::<usize, extern "C" fn(i32)>(address)(signal) };
        }
    }
    0
}
