// ============================================================
// time.rs
// What time it is, and how long something took.
// ============================================================

use crate::ntdll::{NtQueryPerformanceCounter, NtQuerySystemTime};
use crate::{Bool, SetLastError, worked};
use nt::error;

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

/// The clock here is as fine as it gets.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetSystemTimePreciseAsFileTime(out: *mut u64) {
    unsafe { GetSystemTimeAsFileTime(out) }
}

/// Since the computer started.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn QueryPerformanceCounter(counter: *mut i64) -> Bool {
    // SAFETY: the caller's, which the kernel checks.
    worked(unsafe { NtQueryPerformanceCounter(counter, core::ptr::null_mut()) }) as Bool
}

/// How much the counter goes up in a second.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn QueryPerformanceFrequency(frequency: *mut i64) -> Bool {
    let mut counter = 0;
    // SAFETY: as above.
    worked(unsafe { NtQueryPerformanceCounter(&mut counter, frequency) }) as Bool
}

/// Milliseconds since the computer started.
#[unsafe(no_mangle)]
pub extern "system" fn GetTickCount64() -> u64 {
    let (mut counter, mut frequency) = (0, 0);
    // SAFETY: both are where they say.
    unsafe { NtQueryPerformanceCounter(&mut counter, &mut frequency) };
    (counter / (frequency / 1000).max(1)) as u64
}

/// It starts again from 0 after 49.7 days.
#[unsafe(no_mangle)]
pub extern "system" fn GetTickCount() -> u32 {
    GetTickCount64() as u32
}

/// How the system's clock moves: by so much, so often. It does by itself, and
/// nobody adjusts it.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetSystemTimeAdjustment(step: *mut u32, every: *mut u32, by_itself: *mut Bool) -> Bool {
    const USUAL: u32 = 156_250; // 15.6 ms
    // SAFETY: the caller's.
    unsafe { (*step, *every, *by_itself) = (USUAL, USUAL, 1) };
    1
}

/// Programs can't set the clock.
#[unsafe(no_mangle)]
pub extern "system" fn SetSystemTime(_time: *const SystemTime) -> Bool {
    const PRIVILEGE_NOT_HELD: u32 = 1314;
    SetLastError(PRIVILEGE_NOT_HELD);
    0
}

/// SYSTEMTIME.
#[repr(C)]
pub struct SystemTime {
    year: u16,
    month: u16,
    /// 0 is Sunday.
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

/// The time as a date. Those after the year 30827 are refused.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn FileTimeToSystemTime(time: *const u64, out: *mut SystemTime) -> Bool {
    // SAFETY: the caller's, the first at a multiple of 4.
    let time = unsafe { time.read_unaligned() };
    if time >= 1 << 63 {
        SetLastError(error::INVALID_PARAMETER);
        return 0;
    }
    let milliseconds = time / 10_000;
    let (days, rest) = (milliseconds / 86_400_000, milliseconds % 86_400_000);
    // Count from 1 March 1600, 306 days before 1601: then leap days come last
    // in a year, and 400 years are always as long.
    let from_march = days + 306;
    let (centuries, day) = (from_march / 146_097, from_march % 146_097);
    let year_of = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day_of_year = day - (365 * year_of + year_of / 4 - year_of / 100);
    let month = (5 * day_of_year + 2) / 153;
    let new = SystemTime {
        year: (1600 + centuries * 400 + year_of + (month >= 10) as u64) as u16,
        month: (if month < 10 { month + 3 } else { month - 9 }) as u16,
        day_of_week: ((days + 1) % 7) as u16, // 1601 began on a Monday
        day: (day_of_year - (153 * month + 2) / 5 + 1) as u16,
        hour: (rest / 3_600_000) as u16,
        minute: (rest / 60_000 % 60) as u16,
        second: (rest / 1000 % 60) as u16,
        milliseconds: (rest % 1000) as u16,
    };
    unsafe { out.write(new) };
    1
}
