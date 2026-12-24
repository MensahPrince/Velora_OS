// ============================================================
// cores.rs
// The processor's other cores. A PC starts on one of them, and the rest
// sleep until they're told where to begin. This wakes each, gives it a
// stack, tables and a timer of its own (src/this_core.rs has the rest of
// what each has), and has it wait.
//
// They don't run programs yet. Everything else in the kernel takes "no
// interrupts" to mean that nothing else is running, which is only true on
// one core. cores.md has what has to change first.
//
// A core wakes as a PC did in 1981: in 16-bit mode, at an address below
// 1 MiB, which is all that the message that wakes it has room for. So the
// first steps (`core_start`) are copied to a page there.
//
// Written from Intel's Software Developer's Manual, volume 3, chapters 9
// (starting several processors) and 11 (the APIC).
// ============================================================

use crate::{acpi, apic, entry, gdt, interrupts, memory, serial_println, this_core, time};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use conquer_once::spin::OnceCell;
use core::sync::atomic::{AtomicUsize, Ordering};
use x86_64::registers::control::{Cr3, Cr4};
use x86_64::registers::model_specific::{Efer, EferFlags, Msr};

const STACK_SIZE: usize = 16 * 1024;
const IA32_PAT: u32 = 0x277;
const MILLISECOND: u64 = 1_000_000;

// AT&T's syntax, since the assembler's 16-bit mode is made for it. The page
// it's copied to is only known when it runs, so everything is counted from
// `core_start`, and the kernel fills in what's in `Start`.
core::arch::global_asm!(
    ".global core_start, core_start_values, core_start_end",
    ".code16",
    "core_start:",
    "cli",
    "cld",
    "movw %cs, %ax", // its segment is the page
    "movw %ax, %ds",
    "lgdtl core_start_gdt - core_start",
    // Straight to 64-bit mode: large entries (PAE), the page tables, long
    // mode in EFER, then protection and paging together. That also turns
    // the caches on, which are off after waking.
    "movl $0x20, %eax",
    "movl %eax, %cr4",
    "movl core_start_low_table - core_start, %eax",
    "movl %eax, %cr3",
    "movl $0xC0000080, %ecx",
    "movl core_start_efer - core_start, %eax",
    "xorl %edx, %edx",
    "wrmsr",
    "movl $0x80010033, %eax", // PG, WP, NE, ET, MP, PE
    "movl %eax, %cr0",
    "ljmpl *(core_start_jump - core_start)",
    ".code64",
    "core_start_64:",
    "xorl %eax, %eax",
    "movw %ax, %ds",
    "movw %ax, %es",
    "movw %ax, %ss",
    "movw %ax, %fs",
    "movw %ax, %gs",
    "movq core_start_table(%rip), %rax",
    "movq %rax, %cr3",
    "movq core_start_stack(%rip), %rsp",
    "movq core_start_core(%rip), %rdi",
    "movq core_start_entry(%rip), %rax",
    "xorl %ebp, %ebp",
    "pushq $0", // as if called
    "jmpq *%rax",
    ".balign 8",
    "core_start_flat:", // no segment, then 64-bit code
    ".quad 0, 0x00AF9B000000FFFF",
    // From here on, `Start`.
    "core_start_values:",
    "core_start_table: .quad 0",
    "core_start_stack: .quad 0",
    "core_start_core: .quad 0",
    "core_start_entry: .quad 0",
    "core_start_low_table: .long 0",
    "core_start_efer: .long 0",
    "core_start_jump: .long core_start_64 - core_start",
    ".long 8",
    "core_start_gdt: .word 15",
    ".long core_start_flat - core_start",
    "core_start_end:",
    options(att_syntax)
);

unsafe extern "C" {
    static core_start: u8;
    static core_start_values: u8;
    static core_start_end: u8;
}

/// What `core_start` is given, as it's laid out there.
#[repr(C, packed)]
struct Start {
    table: u64,
    stack: u64,
    core: u64,
    entry: u64,
    /// The top page table again, where a 32-bit register reaches.
    low_table: u32,
    efer: u32,
    /// Where 64-bit mode starts, and the segment; and the segment table's
    /// size and place. Offsets until the page's address is added.
    jump: u32,
    segment: u32,
    gdt_limit: u16,
    gdt: u32,
}

/// What a core needs, made ready for it: it takes no memory itself.
struct Core {
    /// Which one it is, by our count.
    number: usize,
    /// How far its timer counts between interrupts.
    timer: u32,
    tables: gdt::Tables,
    cr4: u64,
    pat: u64,
}

/// The number of the core that last said it's up.
static ARRIVED: AtomicUsize = AtomicUsize::new(0);

/// The cores: their APICs' numbers, and ours for them if they woke. The first
/// is the one everything runs on.
static CORES: OnceCell<Vec<(u32, Option<usize>)>> = OnceCell::uninit();

/// Wake the other cores. Call once: when the clock runs and the ACPI tables
/// have been read, and before there are any programs.
pub fn init() {
    let Some(this) = apic::enable() else {
        serial_println!("[cores] one, with no APIC");
        return;
    };
    let others: Vec<u32> = acpi::processors().iter().copied().filter(|id| *id != this).collect();
    let mut cores = vec![(this, Some(0))];
    if !others.is_empty() {
        match prepare() {
            Ok(page) => {
                let timer = apic::measure_timer(time::TIMER_HZ);
                // Numbered as they come, without gaps.
                let mut next = 1;
                for id in others {
                    let awake = next < this_core::MAX && wake(page, id, next, timer);
                    cores.push((id, awake.then_some(next)));
                    next += awake as usize;
                }
                check_timers(next);
            }
            Err(why) => {
                serial_println!("[cores] can't wake the others: {}", why);
                cores.extend(others.into_iter().map(|id| (id, None)));
            }
        }
    }
    let awake = cores.iter().filter(|(_, number)| number.is_some()).count();
    serial_println!("[cores] {} of {} awake", awake, cores.len());
    CORES.init_once(|| cores);
}

/// Copy `core_start` to low memory, whose address this gives.
fn prepare() -> Result<u64, &'static str> {
    use x86_64::structures::paging::PageTable;
    let page = memory::low_pages().ok_or("no memory below 640 KiB")?;
    // It has to go on running there after changing to the kernel's tables.
    if !memory::runs_in_place(page) {
        return Err("the low memory isn't mapped");
    }
    let offset = memory::physical_memory_offset();
    let length = &raw const core_start_end as usize - &raw const core_start as usize;
    assert!(length <= 4096);
    unsafe {
        core::ptr::copy_nonoverlapping(&raw const core_start, (offset + page).as_mut_ptr::<u8>(), length);
        let (table, _) = Cr3::read();
        let from: *const PageTable = (offset + table.start_address().as_u64()).as_ptr();
        core::ptr::copy_nonoverlapping(from, (offset + page + 4096u64).as_mut_ptr::<PageTable>(), 1);
    }
    Ok(page)
}

/// Say whether every core's timer comes: each is seen working on its own.
fn check_timers(count: usize) {
    let silent = |core: &usize| this_core::block_of(*core).ticks.load(Ordering::Relaxed) == 0;
    wait(100 * MILLISECOND, || !(1..count).any(|core| silent(&core)));
    for core in (1..count).filter(silent) {
        serial_println!("[cores] core {}'s timer doesn't come", core);
    }
}

/// Wake the core whose APIC is `id`, as core `number`, and wait until it's up. If it doesn't answer it's put
/// back to sleep, so it can't turn up later with the next one's stack.
fn wake(page: u64, id: u32, number: usize, timer: u32) -> bool {
    // Said first: if the machine hangs here, this is the last that's seen.
    serial_println!("[cores] waking {}", id);
    let stack = alloc::boxed::Box::leak(vec![0u128; STACK_SIZE / 16].into_boxed_slice());
    let core: &'static Core = alloc::boxed::Box::leak(alloc::boxed::Box::new(Core {
        number,
        timer,
        tables: gdt::Tables::for_core(number),
        cr4: Cr4::read_raw(),
        pat: unsafe { Msr::new(IA32_PAT).read() },
    }));
    let values = &raw const core_start_values as u64 - &raw const core_start as u64;
    let start: *mut Start = (memory::physical_memory_offset() + page + values).as_mut_ptr();
    unsafe {
        let original = (&raw const core_start_values as *const Start).read_unaligned();
        start.write_unaligned(Start {
            table: Cr3::read().0.start_address().as_u64(),
            stack: stack.as_ptr_range().end as u64,
            core: core as *const Core as u64,
            entry: arrive as *const () as u64,
            low_table: page as u32 + 4096,
            // (Long mode is active once paging is on: that bit is the
            // processor's to set.)
            efer: (Efer::read() & !EferFlags::LONG_MODE_ACTIVE).bits() as u32,
            jump: original.jump + page as u32,
            gdt: original.gdt + page as u32,
            ..original
        });
    }
    let up = || ARRIVED.load(Ordering::Acquire) == number;
    // The manual's order: reset it, 10 ms, start it, and once more if it
    // hasn't by then. One that's running ignores the second.
    if !apic::send(id, apic::Message::Reset) {
        return false;
    }
    wait(10 * MILLISECOND, || false);
    for patience in [MILLISECOND, 200 * MILLISECOND] {
        if !apic::send(id, apic::Message::Start((page >> 12) as u8)) {
            break;
        }
        if wait(patience, up) {
            return true;
        }
    }
    serial_println!("[cores] {} doesn't answer", id);
    apic::send(id, apic::Message::Reset);
    wait(10 * MILLISECOND, || false);
    false
}

/// Wait until `done`, for so many nanoseconds at most. Gives what it says.
fn wait(nanos: u64, done: impl Fn() -> bool) -> bool {
    let start = time::uptime_nanos();
    while !done() {
        if time::uptime_nanos() - start >= nanos {
            return done();
        }
        core::hint::spin_loop();
    }
    true
}

/// Where a core gets to from `core_start`, on its own stack: the settings
/// that each has for itself, as the first one's are, and then it waits, with
/// only its own timer interrupting. It mustn't call what counts on being
/// alone, which is nearly everything.
extern "C" fn arrive(core: &'static Core) -> ! {
    core.tables.load();
    interrupts::init_idt();
    unsafe {
        Cr4::write_raw(core.cr4);
        // What the page tables' caching bits mean: cores mustn't differ.
        Msr::new(IA32_PAT).write(core.pat);
        // And nothing remembered from before that.
        x86_64::instructions::tlb::flush_all();
    }
    // Programs' way in, for when it runs some.
    entry::init();
    apic::enable_here();
    // Were it to take itself for another, it would use that one's stack: then
    // it had better not have come.
    if this_core::number() == core.number {
        ARRIVED.store(core.number, Ordering::Release);
        apic::start_timer(interrupts::CORE_TIMER_VECTOR, core.timer);
        x86_64::instructions::interrupts::enable();
    }
    crate::hlt_loop()
}

/// /proc/cores: a line for each.
pub fn list() -> String {
    let Ok(cores) = CORES.try_get() else {
        return String::from("core 0: runs everything\n");
    };
    cores
        .iter()
        .map(|(id, number)| match number {
            Some(0) => format!("core 0: runs everything (APIC {id})\n"),
            Some(number) => {
                let ticks = this_core::block_of(*number).ticks.load(Ordering::Relaxed);
                format!("core {number}: awake, with nothing to do yet (APIC {id}, {ticks} timer interrupts)\n")
            }
            None => format!("a core that didn't wake (APIC {id})\n"),
        })
        .collect()
}

const _: () = assert!(size_of::<Start>() == 54);
