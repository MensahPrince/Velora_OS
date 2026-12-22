// ============================================================
// time.rs
// Wall-clock and uptime. The date and time are read once, at boot, from
// the PC's battery-backed real-time clock (the CMOS RTC); after that, time
// is measured with the CPU's timestamp counter (TSC), which counts cycles
// at a fixed rate. That's enough for `clock_gettime` (src/personality/linux/mod.rs), so
// programs like `date` and `ls -l` show real values.
//
// Counting timer interrupts instead would lose time: any stretch the
// kernel spends with interrupts off drops the ticks that arrive meanwhile.
// The TSC keeps counting regardless. Its rate isn't reported anywhere simple,
// so it's measured at boot against a known delay on the 8254 PIT's
// channel 2 (the one wired to the PC speaker, so using it disturbs
// nothing else). The RTC is assumed to hold UTC, which is what QEMU gives
// it by default.
// ============================================================

use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

const PIT_INPUT_HZ: u64 = 1_193_182;
/// How long the calibration waits: PIT_INPUT_HZ / 100 is 10 ms.
const CALIBRATION_DIVISOR: u64 = 100;

static BOOT_EPOCH_SECONDS: AtomicU64 = AtomicU64::new(0);
static BOOT_TSC: AtomicU64 = AtomicU64::new(0);
/// Measured TSC rate; 0 until `init` has run.
static TSC_HZ: AtomicU64 = AtomicU64::new(0);

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Time since boot, in nanoseconds.
pub fn uptime_nanos() -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return 0;
    }
    let cycles = rdtsc().saturating_sub(BOOT_TSC.load(Ordering::Relaxed)) as u128;
    (cycles * 1_000_000_000 / hz as u128) as u64
}

/// The TSC's rate in Hz (0 before `init`).
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

/// Convert a count of TSC cycles to nanoseconds.
pub fn cycles_to_nanos(cycles: u64) -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return 0;
    }
    (cycles as u128 * 1_000_000_000 / hz as u128) as u64
}

/// The time Velora booted, in seconds since the Unix epoch.
pub fn boot_epoch_seconds() -> u64 {
    BOOT_EPOCH_SECONDS.load(Ordering::Relaxed)
}

/// The current time as seconds and nanoseconds since the Unix epoch.
pub fn now() -> (u64, u64) {
    let uptime = uptime_nanos();
    (
        BOOT_EPOCH_SECONDS.load(Ordering::Relaxed) + uptime / 1_000_000_000,
        uptime % 1_000_000_000,
    )
}

/// Measure the TSC's rate and read the date and time from the RTC. Call
/// once, early in boot.
pub fn init() {
    let hz = measure_tsc_hz();
    BOOT_TSC.store(rdtsc(), Ordering::Relaxed);
    TSC_HZ.store(hz, Ordering::Relaxed);
    BOOT_EPOCH_SECONDS.store(read_rtc_epoch_seconds(), Ordering::Relaxed);
    set_timer_rate(TIMER_HZ);
    crate::serial_println!("[time]  TSC runs at {} MHz; timer at {} Hz", hz / 1_000_000, TIMER_HZ);
}

/// How often the timer interrupt fires, and so how often the scheduler
/// switches. The PC's default is 18.2 Hz, which left a waiting program up
/// to 55 ms behind its input: long enough for vi to read Escape and the
/// next key as one escape sequence. 250 Hz is a 4 ms tick.
pub const TIMER_HZ: u64 = 250;

/// Program PIT channel 0 (the timer interrupt, IRQ 0) to fire `hz` times
/// a second.
fn set_timer_rate(hz: u64) {
    let divisor = (PIT_INPUT_HZ / hz).clamp(1, 0xFFFF);
    let mut mode: Port<u8> = Port::new(0x43);
    let mut channel0: Port<u8> = Port::new(0x40);
    unsafe {
        // Channel 0, low byte then high byte, mode 3 (square wave), binary.
        mode.write(0b0011_0110);
        channel0.write((divisor & 0xFF) as u8);
        channel0.write((divisor >> 8) as u8);
    }
}

/// Count TSC cycles across a 10 ms countdown on PIT channel 2.
fn measure_tsc_hz() -> u64 {
    let mut control: Port<u8> = Port::new(0x61); // channel 2 gate (bit 0), speaker (bit 1), output (bit 5)
    let mut mode: Port<u8> = Port::new(0x43);
    let mut channel2: Port<u8> = Port::new(0x42);
    let count = PIT_INPUT_HZ / CALIBRATION_DIVISOR;
    unsafe {
        // Gate off and speaker off while it's set up.
        let original = control.read();
        control.write(original & !0x03);
        // Channel 2, low byte then high byte, mode 0 (output goes high when
        // the count reaches zero), binary.
        mode.write(0b1011_0000);
        channel2.write((count & 0xFF) as u8);
        channel2.write((count >> 8) as u8);
        // Raising the gate starts the countdown.
        control.write((original & !0x02) | 0x01);
        let start = rdtsc();
        while control.read() & 0x20 == 0 {}
        let end = rdtsc();
        control.write(original);
        (end - start) * CALIBRATION_DIVISOR
    }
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
pub fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12; // March = 0
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The year, month and day that is `days` days after 1970-01-01: the other
/// way from `days_from_civil`.
pub fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let mut year = 1970 + days / 366; // never past the right one
    while days_from_civil(year + 1, 1, 1) <= days {
        year += 1;
    }
    let mut month = 12;
    while days_from_civil(year, month, 1) > days {
        month -= 1;
    }
    (year, month, days - days_from_civil(year, month, 1) + 1)
}

#[test_case]
fn test_civil_from_days() {
    for days in (0..60_000).step_by(17).chain([59, 60, 364, 365, 789, 790, 11_016, 11_017]) {
        let (year, month, day) = civil_from_days(days);
        assert_eq!(days_from_civil(year, month, day), days);
        assert!((1..=12).contains(&month) && (1..=31).contains(&day));
    }
    assert_eq!(civil_from_days(11_016), (2000, 2, 29));
}

#[test_case]
fn test_clock_advances() {
    // The library's own test kernel skips `crate::init`.
    if TSC_HZ.load(Ordering::Relaxed) == 0 {
        init();
    }
    let (start, start_nanos) = now();
    assert!(start > 1_700_000_000, "the RTC gave a date before late 2023");
    let before = uptime_nanos();
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }
    assert!(uptime_nanos() > before);
    let (later, later_nanos) = now();
    assert!((later, later_nanos) >= (start, start_nanos));
}

#[test_case]
fn test_days_from_civil() {
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    assert_eq!(days_from_civil(2026, 12, 8), 20_795);
}
