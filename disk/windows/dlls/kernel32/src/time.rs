// ============================================================
// time.rs
// What time it is.
// ============================================================

use crate::ntdll::NtQuerySystemTime;

/// In units of 100 ns since the start of 1601, in UTC.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetSystemTimeAsFileTime(out: *mut u64) {
    let mut time = 0;
    // SAFETY: the caller's, at a multiple of 4.
    unsafe {
        NtQuerySystemTime(&mut time);
        out.write_unaligned(time);
    }
}
