// ============================================================
// user_copy.rs
// Reading and writing a program's own memory from inside a system call,
// whichever system the program is for: never trusting the address.
// ============================================================

use crate::memory::{self, Filled};
use crate::scheduler;
use x86_64::VirtAddr;

/// Whether `[ptr, ptr + len)` is entirely mapped in the calling thread's
/// own address space — `need_write` selects which direction
/// (`memory::user_range_mapped`; `int 0x80` never switches CR3, so the
/// *currently active* table it checks is already exactly the calling
/// thread's own, isolated or not). The shared check behind
/// `copy_from_user`/`copy_to_user`, and also called directly by
/// `sys_read_stdin`/`sys_read_file` *before* they do anything
/// irreversible (popping a keystroke, advancing an open file's read
/// position) — checking only after would mean a bad `ptr` silently
/// discards real data instead of failing before it's ever touched.
pub(crate) fn user_range_ok(ptr: u64, len: usize, need_write: bool) -> bool {
    if ptr == 0 {
        return false;
    }
    match VirtAddr::try_new(ptr) {
        Ok(addr) => {
            let mapped = || memory::user_range_mapped(memory::physical_memory_offset(), addr, len, need_write);
            let can_read = x86_64::instructions::interrupts::are_enabled();
            // If not, another of its threads may be putting something else
            // there just now: then wait for that, and look again. (Both
            // questions at once, or it might be done in between.) What it put
            // there may be a file's, still to be read.
            loop {
                match mapped() {
                    Filled::Yes => return true,
                    Filled::Failed => return false,
                    Filled::Later if !can_read => return false,
                    Filled::No | Filled::Later => {}
                }
                let wait = x86_64::instructions::interrupts::without_interrupts(|| match mapped() {
                    Filled::Yes | Filled::Later => true,
                    Filled::No => scheduler::being_mapped(ptr, len as u64),
                    Filled::Failed => false,
                });
                if !wait {
                    return false;
                }
                scheduler::yield_now();
            }
        }
        Err(_) => false,
    }
}

/// Copy `out.len()` bytes from the calling thread's own address space at
/// `ptr` into `out`. Kills the calling thread (`scheduler::
/// kill_current_thread`) instead of returning an error if `ptr` is null,
/// isn't a canonical address at all, or any page the range covers isn't
/// mapped `PRESENT | USER_ACCESSIBLE` (`user_range_ok`) — the same class
/// of mistake a real OS answers with `SIGSEGV`, not something worth
/// handing back to the offending program as an ordinary return value to
/// maybe notice. Copying nothing does nothing, whatever `ptr` is, as on
/// Linux.
pub(crate) fn copy_from_user(ptr: u64, out: &mut [u8]) {
    if out.is_empty() {
        return; // touches nothing, so any pointer will do (poll(NULL, 0, ...))
    }
    if !user_range_ok(ptr, out.len(), false) {
        scheduler::kill_current_thread("syscall argument pointer not mapped for read");
    }
    for (i, part) in out.chunks_mut(CHUNK).enumerate() {
        let ptr = ptr + (i * CHUNK) as u64;
        while_mapped(ptr, part.len(), false, || unsafe {
            core::ptr::copy_nonoverlapping(ptr as *const u8, part.as_mut_ptr(), part.len());
        });
    }
}

/// How much is copied without letting anything come between.
const CHUNK: usize = 64 * 1024;

/// Do `copy`, of `[ptr, ptr + len)`, with that still mapped: another of the
/// program's threads may have unmapped it since it was checked, but can't
/// with interrupts off. If it did, that's as if it had never been mapped.
fn while_mapped(ptr: u64, len: usize, need_write: bool, copy: impl FnOnce()) {
    let mut copy = Some(copy);
    while !x86_64::instructions::interrupts::without_interrupts(|| {
        user_range_ok(ptr, len, need_write) && copy.take().is_some_and(|copy| { copy(); true })
    }) {
        // A page of a file mapped there meanwhile can't be read with them off.
        if !user_range_ok(ptr, len, need_write) {
            scheduler::kill_current_thread("syscall argument unmapped while in use");
        }
    }
}

/// The write-direction counterpart to `copy_from_user`: copy all of `data`
/// into the calling thread's own address space at `ptr`, killing the
/// calling thread under the same conditions `user_range_ok` rejects (with
/// `need_write: true`, so a read-only mapping counts as rejected too).
pub(crate) fn copy_to_user(ptr: u64, data: &[u8]) {
    if data.is_empty() {
        return; // as in `copy_from_user`
    }
    if !user_range_ok(ptr, data.len(), true) {
        scheduler::kill_current_thread("syscall argument pointer not mapped for write");
    }
    for (i, part) in data.chunks(CHUNK).enumerate() {
        let ptr = ptr + (i * CHUNK) as u64;
        while_mapped(ptr, part.len(), true, || unsafe {
            core::ptr::copy_nonoverlapping(part.as_ptr(), ptr as *mut u8, part.len());
        });
    }
}
