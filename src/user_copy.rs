// ============================================================
// user_copy.rs
// Reading and writing a program's own memory from inside a system call,
// whichever system the program is for: never trusting the address.
// ============================================================

use crate::{memory, scheduler};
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
        Ok(addr) => memory::user_range_mapped(memory::physical_memory_offset(), addr, len, need_write),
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
    unsafe {
        core::ptr::copy_nonoverlapping(ptr as *const u8, out.as_mut_ptr(), out.len());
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
    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
    }
}
