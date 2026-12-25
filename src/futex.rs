// ============================================================
// futex.rs
// futex(2): sleeping until a word of user memory changes, which is all a
// C library needs to build mutexes, condition variables, `pthread_join`
// and the rest on top of atomic instructions. Waiters sleep on a wait
// channel (src/scheduler) made from the word's address.
//
// Which waiters a wake reaches is decided by the channel, so it has to be
// the same for every thread that means the same word:
// - Usually that's (address space, virtual address): threads of one
//   process share the address space. Not the physical address, because
//   after `fork` the page is copy-on-write, and the first write (the one
//   about to wake a waiter) moves it to a new frame, so a waiter keyed by
//   the old frame would never be found.
// - In a shared mapping (`MAP_SHARED`), it's the physical address, so
//   separate processes sharing the memory meet. Those pages never move.
// Two different words that happen to give the same channel only cause
// a spurious wakeup, which futex callers already allow for.
//
// Waking more threads than asked is also allowed, but this wakes exactly
// as many as asked, and FUTEX_REQUEUE really moves waiters to the other
// word's channel rather than waking them all. A waiter's bitset
// (FUTEX_WAIT_BITSET) is kept with the thread, and a wake passes over
// waiters it doesn't share a bit with, without counting them.
// ============================================================

use crate::error::Error;
use crate::personality::linux::errno::{EAGAIN, EFAULT, EINTR, EINVAL, ENOSYS, ERESTARTSYS, ETIMEDOUT};
use crate::process;
use crate::scheduler::{self, Channel};
use crate::user_copy::{copy_from_user, user_range_ok};
use x86_64::VirtAddr;

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 3;
const FUTEX_CMP_REQUEUE: u64 = 4;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
/// Only this process uses the word: the default here anyway.
const FUTEX_PRIVATE_FLAG: u64 = 128;
/// FUTEX_WAIT_BITSET's deadline is on the real-time clock, not the
/// monotonic one.
const FUTEX_CLOCK_REALTIME: u64 = 256;
/// What FUTEX_WAIT and FUTEX_WAKE use: every bit.
const FUTEX_BITSET_MATCH_ANY: u32 = u32::MAX;

/// A futex channel: a tag in the top byte, the key hashed below it.
const CHANNEL_FUTEX: Channel = 0xF7 << 56;

/// The channel waiters on the word at `addr` sleep on (see the top of this
/// file).
pub fn channel(addr: u64) -> Channel {
    // (A page of a file has to be there to say where it is.)
    if x86_64::instructions::interrupts::are_enabled() {
        crate::memory::populate_file_page(VirtAddr::new_truncate(addr));
    }
    let key = match crate::memory::shared_physical_address(VirtAddr::new_truncate(addr)) {
        Some(physical) => physical ^ 0x5348_4152_4544, // "SHARED": apart from private keys
        None => scheduler::current_page_table().start_address().as_u64().rotate_left(23) ^ addr,
    };
    // Mix the bits so nearby keys don't line up, then keep 56 of them.
    let mixed = (key ^ (key >> 31)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    CHANNEL_FUTEX | (mixed >> 8)
}

/// futex(uaddr, op, val, timeout or val2, uaddr2, val3), with Linux's
/// argument checks: FUTEX_CLOCK_REALTIME only with FUTEX_WAIT_BITSET
/// (ENOSYS otherwise), a bitset of 0 is EINVAL, and so is a negative count
/// to wake or requeue for the requeue operations.
pub fn futex(uaddr: u64, op: u64, val: u64, timeout: u64, uaddr2: u64, val3: u64) -> i64 {
    // op, val, val2 (the requeue count, in the timeout's place) and val3
    // are ints.
    let (op, val, val3) = (op as u32 as u64, val as u32, val3 as u32);
    let command = op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
    if op & FUTEX_CLOCK_REALTIME != 0 && command != FUTEX_WAIT_BITSET {
        return -ENOSYS;
    }
    if uaddr % 4 != 0 {
        return -EINVAL;
    }
    // Linux's futex_wake wakes one waiter even when asked for none.
    let wake_count = |count: u32| (count as i32).max(1) as usize;
    match command {
        FUTEX_WAIT => wait(uaddr, val, timeout, Deadline::Relative, FUTEX_BITSET_MATCH_ANY),
        FUTEX_WAIT_BITSET => {
            if val3 == 0 {
                return -EINVAL;
            }
            let clock = if op & FUTEX_CLOCK_REALTIME != 0 { Deadline::Realtime } else { Deadline::Monotonic };
            wait(uaddr, val, timeout, clock, val3)
        }
        FUTEX_WAKE => scheduler::wake_futex(channel(uaddr), wake_count(val), FUTEX_BITSET_MATCH_ANY) as i64,
        FUTEX_WAKE_BITSET => {
            if val3 == 0 {
                return -EINVAL;
            }
            scheduler::wake_futex(channel(uaddr), wake_count(val), val3) as i64
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            let (wake, requeue) = (val as i32, timeout as u32 as i32);
            if wake < 0 || requeue < 0 {
                return -EINVAL;
            }
            if uaddr2 % 4 != 0 {
                return -EINVAL;
            }
            if command == FUTEX_CMP_REQUEUE {
                match read_word(uaddr) {
                    Ok(word) if word == val3 => {}
                    Ok(_) => return -EAGAIN,
                    Err(errno) => return -errno,
                }
            }
            let woken = scheduler::wake_futex(channel(uaddr), wake as usize, FUTEX_BITSET_MATCH_ANY);
            let moved = scheduler::requeue(channel(uaddr), channel(uaddr2), requeue as usize);
            (woken + moved) as i64
        }
        _ => -ENOSYS,
    }
}

/// Wake at most `count` threads waiting on the word at `addr`. For a
/// thread's exit (its `clear_child_tid`).
pub fn wake(addr: u64, count: usize) -> usize {
    scheduler::wake_futex(channel(addr), count, FUTEX_BITSET_MATCH_ANY)
}

/// How a wait's timeout is given.
#[derive(Clone, Copy)]
enum Deadline {
    /// A duration from now (FUTEX_WAIT).
    Relative,
    /// A time on the monotonic clock (FUTEX_WAIT_BITSET).
    Monotonic,
    /// A time on the real-time clock (FUTEX_WAIT_BITSET with
    /// FUTEX_CLOCK_REALTIME).
    Realtime,
}

fn read_word(addr: u64) -> Result<u32, Error> {
    if !user_range_ok(addr, 4, false) {
        return Err(EFAULT);
    }
    let mut word = [0u8; 4];
    copy_from_user(addr, &mut word);
    Ok(u32::from_le_bytes(word))
}

/// FUTEX_WAIT: if the word at `addr` still holds `expected`, sleep until
/// woken, a signal, or the timeout.
///
/// Only a wake whose bits share one with `bitset` reaches it. Once a wake
/// has reached it, it returns 0 even if a signal or its timeout came at
/// the same time: the wake isn't lost, as on Linux.
fn wait(addr: u64, expected: u32, timeout: u64, kind: Deadline, bitset: u32) -> i64 {
    let deadline = if timeout == 0 {
        None
    } else {
        if !user_range_ok(timeout, 16, false) {
            return -EFAULT;
        }
        let mut spec = [0u8; 16];
        copy_from_user(timeout, &mut spec);
        let seconds = i64::from_le_bytes(spec[..8].try_into().unwrap());
        let nanos = i64::from_le_bytes(spec[8..].try_into().unwrap());
        if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
            return -EINVAL;
        }
        let given = (seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64);
        let now = crate::time::uptime_nanos();
        Some(match kind {
            Deadline::Relative => now.saturating_add(given),
            Deadline::Monotonic => given,
            Deadline::Realtime => {
                let (epoch_seconds, epoch_nanos) = crate::time::now();
                let real_now = epoch_seconds * 1_000_000_000 + epoch_nanos;
                now.saturating_add(given.saturating_sub(real_now))
            }
        })
    };
    // Armed before the word is read, so a wake that comes between reading
    // it and going to sleep isn't missed: it disarms the wait, and the
    // sleep returns at once.
    scheduler::set_futex_wait(bitset);
    let wait = scheduler::Wait::new(&[channel(addr)], deadline);
    match read_word(addr) {
        Ok(word) if word == expected => {}
        Ok(_) => return -EAGAIN,
        Err(errno) => return -errno,
    }
    // Interrupted: a wait with no timeout can start over under SA_RESTART
    // (Linux's ERESTARTSYS); one with a timeout is EINTR, as Linux gives
    // a handler there unless it restarts the wait with its time left.
    let interrupted = if deadline.is_none() { -ERESTARTSYS } else { -EINTR };
    if !scheduler::futex_woken() && process::interrupted() {
        return interrupted;
    }
    wait.sleep();
    drop(wait);
    if scheduler::futex_woken() {
        return 0;
    }
    if deadline.is_some_and(|d| crate::time::uptime_nanos() >= d) {
        return -ETIMEDOUT;
    }
    if process::interrupted() {
        return interrupted;
    }
    0 // woken (or spuriously: callers check the word again)
}
