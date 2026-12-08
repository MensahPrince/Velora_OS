// ============================================================
// time.rs
// Wall-clock and uptime. The date and time are read once, at boot, from
// the PC's battery-backed real-time clock (the CMOS RTC); after that, time
// advances by counting timer interrupts. That's enough for `clock_gettime`
// (src/linux.rs), so programs like `date` and `ls -l` show real values.
//
// The timer is the 8253/8254 PIT at the rate the BIOS leaves it: an input
// clock of 1,193,182 Hz divided by 65,536, about 18.2 ticks a second. So
// time here has roughly 55 ms resolution. The RTC is assumed to hold UTC,
// which is what QEMU gives it by default.
// ============================================================

use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

const PIT_INPUT_HZ: u64 = 1_193_182;
const PIT_DIVISOR: u64 = 65_536;

static TICKS: AtomicU64 = AtomicU64::new(0);
static BOOT_EPOCH_SECONDS: AtomicU64 = AtomicU64::new(0);

/// Called from the timer interrupt, once per tick.
pub fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Time since boot, in nanoseconds.
pub fn uptime_nanos() -> u64 {
    let ticks = TICKS.load(Ordering::Relaxed) as u128;
    (ticks * PIT_DIVISOR as u128 * 1_000_000_000 / PIT_INPUT_HZ as u128) as u64
}

/// The current time as seconds and nanoseconds since the Unix epoch.
pub fn now() -> (u64, u64) {
    let uptime = uptime_nanos();
    (
        BOOT_EPOCH_SECONDS.load(Ordering::Relaxed) + uptime / 1_000_000_000,
        uptime % 1_000_000_000,
    )
}

/// Read the date and time from the RTC and remember it as the boot time.
/// Call once, early in boot.
pub fn init() {
    BOOT_EPOCH_SECONDS.store(read_rtc_epoch_seconds(), Ordering::Relaxed);
}

fn cmos_read(register: u8) -> u8 {
    let mut index: Port<u8> = Port::new(0x70);
    let mut data: Port<u8> = Port::new(0x71);
    unsafe {
        index.write(register);
        data.read()
    }
}

/// Seconds since the epoch, from the RTC's registers. The RTC can be
/// mid-update while being read, so this waits for no update to be in
/// progress and reads until two passes agree.
fn read_rtc_epoch_seconds() -> u64 {
    let read_all = || {
        while cmos_read(0x0A) & 0x80 != 0 {} // update in progress
        [cmos_read(0x00), cmos_read(0x02), cmos_read(0x04), cmos_read(0x07), cmos_read(0x08), cmos_read(0x09)]
    };
    let mut values = read_all();
    loop {
        let again = read_all();
        if again == values {
            break;
        }
        values = again;
    }
    let [mut second, mut minute, mut hour, mut day, mut month, mut year] = values;

    let status_b = cmos_read(0x0B);
    let pm = hour & 0x80 != 0;
    hour &= 0x7F;
    if status_b & 0x04 == 0 {
        // Values are in BCD unless status register B says binary.
        let bcd = |v: u8| (v & 0x0F) + (v >> 4) * 10;
        second = bcd(second);
        minute = bcd(minute);
        hour = bcd(hour);
        day = bcd(day);
        month = bcd(month);
        year = bcd(year);
    }
    if status_b & 0x02 == 0 && pm {
        hour = (hour % 12) + 12; // 12-hour mode
    }

    let year = 2000 + year as u64; // the RTC only stores two digits
    days_from_civil(year, month as u64, day as u64) * 86_400
        + hour as u64 * 3_600
        + minute as u64 * 60
        + second as u64
}

/// Days from 1970-01-01 to the given date in the proleptic Gregorian
/// calendar (the standard "days from civil" algorithm).
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12; // March = 0
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[test_case]
fn test_days_from_civil() {
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    assert_eq!(days_from_civil(2026, 12, 8), 20_795);
}
