// ============================================================
// apic.rs
// The processor's own interrupt controller (the local APIC), as far as
// message-signalled interrupts (MSI) need it. A PCI device with MSI
// interrupts by writing a number to an address that belongs to the APIC,
// with no interrupt line involved. A PC started by UEFI may give its
// devices no line at all on the old controllers (the PICs), so for them
// it's this or looking now and then.
//
// The timer and the keyboard still come through the PICs, which reach the
// processor through the APIC's LINT0 pin, or past it while it's off. So
// turning it on has to keep that way open.
//
// It's also how one core wakes another (src/cores.rs).
//
// Written from Intel's Software Developer's Manual, volume 3, chapter 11.
// ============================================================

use crate::memory;
use crate::pci;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::registers::model_specific::Msr;

const IA32_APIC_BASE: u32 = 0x1B;
const BASE_X2APIC: u64 = 1 << 10;
const BASE_ENABLED: u64 = 1 << 11;

// Registers, offsets from its base; in x2APIC mode, MSR 0x800 + offset / 16.
const ID: u64 = 0x20;
const TASK_PRIORITY: u64 = 0x80;
const END_OF_INTERRUPT: u64 = 0xB0;
const SPURIOUS: u64 = 0xF0;
const COMMAND: u64 = 0x300;
const COMMAND_TO: u64 = 0x310;
const LVT_TIMER: u64 = 0x320;
const TIMER_START: u64 = 0x380;
const TIMER_NOW: u64 = 0x390;
const TIMER_DIVIDE: u64 = 0x3E0;
const LVT_LINT0: u64 = 0x350;
const LVT_LINT1: u64 = 0x360;

const SOFTWARE_ENABLE: u32 = 1 << 8;
const MASKED: u32 = 1 << 16;
/// The timer starts over by itself, and counts every 16th beat.
const PERIODIC: u32 = 1 << 17;
const BY_16: u32 = 3;
/// What LINT0 delivers: whatever the PICs say. And LINT1: an NMI.
const EXTINT: u32 = 7 << 8;
const NMI: u32 = 4 << 8;

/// The vector it uses when an interrupt goes away before it's taken.
pub const SPURIOUS_VECTOR: u8 = 0xFF;

/// Where its registers are; 0 when it isn't in use, and `X2APIC` when
/// they're MSRs.
static BASE: AtomicU64 = AtomicU64::new(0);
const X2APIC: u64 = 1;

fn read(base: u64, register: u64) -> u32 {
    unsafe {
        if base == X2APIC {
            Msr::new(0x800 + (register >> 4) as u32).read() as u32
        } else {
            core::ptr::read_volatile((base + register) as *const u32)
        }
    }
}

fn write(base: u64, register: u64, value: u32) {
    unsafe {
        if base == X2APIC {
            Msr::new(0x800 + (register >> 4) as u32).write(value as u64);
        } else {
            core::ptr::write_volatile((base + register) as *mut u32, value);
        }
    }
}

/// Turn it on, if it isn't. Gives its number, or `None` if there's none.
pub fn enable() -> Option<u32> {
    if core::arch::x86_64::__cpuid(1).edx & 1 << 9 == 0 {
        return None;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut msr = Msr::new(IA32_APIC_BASE);
        let state = unsafe { msr.read() };
        let base = if state & BASE_ENABLED != 0 && state & BASE_X2APIC != 0 {
            X2APIC
        } else {
            memory::map_registers(state & 0xF_FFFF_F000, 4096)?
        };
        if BASE.load(Ordering::SeqCst) == 0 {
            if state & BASE_ENABLED == 0 {
                unsafe { msr.write(state | BASE_ENABLED) };
            }
            // Already on: the firmware has settled how the PICs get through.
            if read(base, SPURIOUS) & SOFTWARE_ENABLE == 0 {
                write(base, SPURIOUS, SOFTWARE_ENABLE | SPURIOUS_VECTOR as u32);
                write(base, LVT_LINT0, EXTINT);
                write(base, LVT_LINT1, NMI);
            } else {
                write(base, SPURIOUS, read(base, SPURIOUS) & !0xFF | SPURIOUS_VECTOR as u32);
            }
            // The firmware may have left its timer running.
            write(base, LVT_TIMER, MASKED);
            write(base, TASK_PRIORITY, 0);
            BASE.store(base, Ordering::SeqCst);
        }
        let id = read(base, ID);
        Some(if base == X2APIC { id } else { id >> 24 })
    })
}

/// Turn on this core's, one that was just woken: only its timer and the
/// other cores can interrupt. The old controllers' lines go to the first core.
pub fn enable_here() {
    let base = BASE.load(Ordering::SeqCst);
    if base == 0 {
        return;
    }
    let mut msr = Msr::new(IA32_APIC_BASE);
    // Reached in the same way as the first one's.
    let mode = BASE_ENABLED | if base == X2APIC { BASE_X2APIC } else { 0 };
    unsafe {
        let state = msr.read();
        // (x2APIC can only be turned on once the APIC itself is.)
        msr.write(state | BASE_ENABLED);
        msr.write(state | mode);
    }
    write(base, LVT_TIMER, MASKED);
    write(base, LVT_LINT0, MASKED);
    write(base, LVT_LINT1, MASKED);
    write(base, TASK_PRIORITY, 0);
    write(base, SPURIOUS, SOFTWARE_ENABLE | SPURIOUS_VECTOR as u32);
}

/// How far the timer counts in one `hz`th of a second, measured with the
/// clock: every core's runs at the same rate. 0 if it can't be used.
pub fn measure_timer(hz: u64) -> u32 {
    const NANOS: u64 = 10_000_000;
    let base = BASE.load(Ordering::SeqCst);
    if base == 0 {
        return 0;
    }
    let now = || {
        x86_64::instructions::interrupts::without_interrupts(|| (read(base, TIMER_NOW), crate::time::uptime_nanos()))
    };
    write(base, LVT_TIMER, MASKED);
    write(base, TIMER_DIVIDE, BY_16);
    write(base, TIMER_START, u32::MAX);
    let (from, start) = now();
    let (to, end) = loop {
        let (count, time) = now();
        if time - start >= NANOS {
            break (count, time);
        }
        core::hint::spin_loop();
    };
    write(base, TIMER_START, 0); // stop
    let second = (from - to) as u128 * 1_000_000_000 / (end - start) as u128;
    u32::try_from(second / hz as u128).unwrap_or(0)
}

/// Have this core's timer interrupt with `vector` each time it has counted
/// `count`.
pub fn start_timer(vector: u8, count: u32) {
    let base = BASE.load(Ordering::SeqCst);
    if base == 0 || count == 0 {
        return;
    }
    write(base, TIMER_DIVIDE, BY_16);
    write(base, LVT_TIMER, PERIODIC | vector as u32);
    write(base, TIMER_START, count);
}

/// What one core can tell another.
#[derive(Clone, Copy)]
pub enum Message {
    /// Stop, and wait for `Start`.
    Reset,
    /// Begin at this page (its address / 4096), in 16-bit mode.
    Start(u8),
    /// An interrupt, with this vector.
    Interrupt(u8),
}

/// Send `message` to the core whose APIC has the number `to`. False if it
/// can't be reached.
pub fn send(to: u32, message: Message) -> bool {
    const ASSERT: u32 = 1 << 14;
    const PENDING: u32 = 1 << 12;
    let base = BASE.load(Ordering::SeqCst);
    let command = ASSERT | match message {
        Message::Reset => 5 << 8,
        Message::Start(page) => 6 << 8 | page as u32,
        Message::Interrupt(vector) => vector as u32,
    };
    // What was written to memory for it has to be there first.
    core::sync::atomic::fence(Ordering::SeqCst);
    match base {
        0 => false,
        X2APIC => {
            // One register for both, and no waiting. Writing it doesn't
            // wait for memory either, so that has to be asked for.
            unsafe {
                core::arch::asm!("mfence", "lfence", options(nostack, preserves_flags));
                Msr::new(0x800 + (COMMAND >> 4) as u32).write((to as u64) << 32 | command as u64);
            }
            true
        }
        // 8 bits for the number, of which 255 is everyone.
        _ if to >= 0xFF => false,
        _ => x86_64::instructions::interrupts::without_interrupts(|| {
            write(base, COMMAND_TO, to << 24);
            write(base, COMMAND, command);
            (0..1_000_000).any(|_| read(base, COMMAND) & PENDING == 0)
        }),
    }
}

/// An interrupt that came through the APIC has been dealt with.
pub fn end_of_interrupt() {
    let base = BASE.load(Ordering::Relaxed);
    if base != 0 {
        write(base, END_OF_INTERRUPT, 0);
    }
}

/// Have `device` interrupt with `vector`, by message. False if it can't.
pub fn message_interrupts(device: &pci::Device, vector: u8) -> bool {
    let Some(at) = device.capability(pci::CAPABILITY_MSI) else { return false };
    // The address has room for 8 bits of the processor's number.
    let Some(id) = enable().filter(|id| *id < 0x100) else { return false };
    let control = device.read16(at + 2);
    let wide = control & 1 << 7 != 0;
    device.write32(at + 4, 0xFEE0_0000 | id << 12);
    if wide {
        device.write32(at + 8, 0);
    }
    device.write32(at + if wide { 12 } else { 8 }, vector as u32);
    // One message, and on. (The low half of the word is read-only.)
    let word = device.read32(at) & !(0b111 << 20) | 1 << 16;
    device.write32(at, word);
    device.enable(pci::COMMAND_NO_LINE);
    true
}
