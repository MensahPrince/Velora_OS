// ============================================================
// cores.rs
// The processor's other cores. A PC starts on one of them, and the rest
// sleep until they're told where to begin. This wakes each, gives it a
// stack, tables and a timer of its own (src/this_core.rs has the rest of
// what each has), and has it wait.
//
// Once Velora has started, they run threads as the first one does (`join`).
//
// A core wakes as a PC did in 1981: in 16-bit mode, at an address below
// 1 MiB, which is all that the message that wakes it has room for. So the
// first steps (`core_start`) are copied to a page there.
//
// Written from Intel's Software Developer's Manual, volume 3, chapters 9
// (starting several processors) and 11 (the APIC).
// ============================================================

use crate::{acpi, apic, entry, gdt, interrupts, kernel_lock, memory, serial_println, this_core, time};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use conquer_once::spin::OnceCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use x86_64::registers::control::{Cr3, Cr4};
use x86_64::registers::model_specific::{Efer, EferFlags, Msr};

/// As big as any thread's: that's what it becomes.
const STACK_SIZE: usize = 64 * 1024;
const IA32_PAT: u32 = 0x277;
const IA32_TSC_ADJUST: u32 = 0x3B;
const IA32_TSC_AUX: u32 = 0xC000_0103;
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
    tables: &'static gdt::Tables,
    cr4: u64,
    pat: u64,
    /// What the first core's clock was moved by, where that can be known.
    clock_moved: Option<u64>,
}

/// The first core's questions about another's clock: each a new number, or
/// `IT_AGREES` or `IT_DIFFERS` once it has made up its mind. And the answer.
static QUESTION: AtomicU64 = AtomicU64::new(0);
static ANSWER: AtomicU64 = AtomicU64::new(0);
const IT_AGREES: u64 = u64::MAX;
const IT_DIFFERS: u64 = u64::MAX - 1;

/// Whether the cores may take the kernel's lock and run threads.
static JOINED: AtomicBool = AtomicBool::new(false);

/// The number of the core that last said it's up.
static ARRIVED: AtomicUsize = AtomicUsize::new(0);

/// The cores: their APICs' numbers, and what became of them.
static CORES: OnceCell<Vec<(u32, State)>> = OnceCell::uninit();

#[derive(Clone, Copy)]
enum State {
    /// It's up, with this number.
    Awake(usize),
    /// It's up, and halted for good, for this reason.
    Unused(&'static str),
    NotWoken,
    /// There are more than `this_core::MAX`.
    TooMany,
}

/// The stack of each core that's waiting to join, by its number.
static WAITING: spin::Mutex<Vec<(usize, &'static mut [u128])>> = spin::Mutex::new(Vec::new());

/// Wake the other cores. Call once: when the clock runs and the ACPI tables
/// have been read, and before there are any programs.
pub fn init() {
    let Some(this) = apic::enable() else {
        serial_println!("[cores] one, with no APIC");
        return;
    };
    let others: Vec<u32> = acpi::processors().iter().copied().filter(|id| *id != this).collect();
    this_core::block().apic.store(this, Ordering::Relaxed);
    set_number_for_programs();
    let mut cores = vec![(this, State::Awake(0))];
    if !others.is_empty() {
        match prepare() {
            Ok(page) => {
                let timer = apic::measure_timer(time::TIMER_HZ);
                // Numbered as they come, without gaps.
                let mut next = 1;
                for id in others {
                    let state = if next < this_core::MAX { wake(page, id, next, timer) } else { State::TooMany };
                    cores.push((id, state));
                    next += matches!(state, State::Awake(_)) as usize;
                }
                check_timers(&mut cores);
            }
            Err(why) => {
                serial_println!("[cores] can't wake the others: {}", why);
                cores.extend(others.into_iter().map(|id| (id, State::NotWoken)));
            }
        }
    }
    let awake = cores.iter().filter(|(_, state)| matches!(state, State::Awake(_))).count();
    serial_println!("[cores] {} of {} awake", awake, cores.len());
    CORES.init_once(|| cores);
}

/// Have the other cores run threads too. Call once, when Velora has started:
/// starting it counts on nothing else running.
pub fn join() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        for (number, stack) in WAITING.lock().drain(..) {
            crate::scheduler::add_core(number, stack);
        }
        JOINED.store(true, Ordering::Release);
        for number in this_core::numbers(this_core::used() & !1) {
            kernel_lock::call(number);
        }
    });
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

/// See that every core's timer comes. Without it, a program could keep the
/// core for good: then it isn't used.
fn check_timers(cores: &mut [(u32, State)]) {
    let silent = |state: &State| match state {
        State::Awake(number) => *number != 0 && this_core::block_of(*number).ticks.load(Ordering::Relaxed) == 0,
        _ => false,
    };
    wait(100 * MILLISECOND, || !cores.iter().any(|(_, state)| silent(state)));
    for (_, state) in cores.iter_mut().filter(|(_, state)| silent(state)) {
        let State::Awake(number) = *state else { continue };
        serial_println!("[cores] core {}'s timer doesn't come", number);
        WAITING.lock().retain(|(waiting, _)| *waiting != number);
        *state = State::Unused("its timer doesn't come");
    }
}

/// Whether the clock of the core that just woke says the same as this one's:
/// asked for in between two looks at this one's, it has to be in between too.
/// Threads go from one to the other, and time mustn't go back for them.
fn clock_agrees() -> bool {
    let now = || unsafe {
        core::arch::x86_64::_mm_lfence();
        let now = core::arch::x86_64::_rdtsc();
        core::arch::x86_64::_mm_lfence();
        now
    };
    let agrees = (1..=100).all(|question| {
        ANSWER.store(0, Ordering::SeqCst);
        let before = now();
        QUESTION.store(question, Ordering::SeqCst);
        let answered = wait(100 * MILLISECOND, || ANSWER.load(Ordering::SeqCst) != 0);
        let after = now();
        answered && (before..=after).contains(&ANSWER.load(Ordering::SeqCst))
    });
    QUESTION.store(if agrees { IT_AGREES } else { IT_DIFFERS }, Ordering::SeqCst);
    agrees
}

/// The other core's side of it. Gives whether it's to go on.
fn answer_for_clock() -> bool {
    let mut last = 0;
    loop {
        match QUESTION.load(Ordering::SeqCst) {
            IT_AGREES => return true,
            IT_DIFFERS => return false,
            question if question != last => {
                last = question;
                let now = unsafe {
                    core::arch::x86_64::_mm_lfence();
                    core::arch::x86_64::_rdtsc()
                };
                ANSWER.store(now, Ordering::SeqCst);
            }
            _ => core::hint::spin_loop(),
        }
    }
}

/// Whether what a clock was moved by is in a register (IA32_TSC_ADJUST).
fn clock_can_be_moved() -> bool {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & 1 << 1 != 0
}

/// Tell programs which core they're on, for those that ask the processor
/// (`rdtscp`, `rdpid`) and not the kernel.
fn set_number_for_programs() {
    use core::arch::x86_64::__cpuid;
    if __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & 1 << 27 != 0 {
        unsafe { Msr::new(IA32_TSC_AUX).write(this_core::number() as u64) };
    }
}

/// Wake the core whose APIC is `id`, as core `number`, and wait until it's up.
/// If it doesn't answer it's put back to sleep, so it can't turn up later with
/// the next one's stack.
fn wake(page: u64, id: u32, number: usize, timer: u32) -> State {
    // Said first: if the machine hangs here, this is the last that's seen.
    serial_println!("[cores] waking {}", id);
    let Some(tables) = gdt::Tables::for_core(number) else { return State::Unused("there's no memory for it") };
    let stack = alloc::boxed::Box::leak(vec![0u128; STACK_SIZE / 16].into_boxed_slice());
    let core: &'static Core = alloc::boxed::Box::leak(alloc::boxed::Box::new(Core {
        number,
        timer,
        tables,
        cr4: Cr4::read_raw(),
        pat: unsafe { Msr::new(IA32_PAT).read() },
        clock_moved: clock_can_be_moved().then(|| unsafe { Msr::new(IA32_TSC_ADJUST).read() }),
    }));
    this_core::block_of(number).apic.store(id, Ordering::Relaxed);
    QUESTION.store(0, Ordering::SeqCst);
    ARRIVED.store(0, Ordering::SeqCst); // (it may be someone's who had the number and isn't used)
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
        return State::NotWoken;
    }
    wait(10 * MILLISECOND, || false);
    for patience in [MILLISECOND, 200 * MILLISECOND] {
        if !apic::send(id, apic::Message::Start((page >> 12) as u8)) {
            break;
        }
        if wait(patience, up) {
            if !clock_agrees() {
                serial_println!("[cores] {}'s clock differs: it isn't used", id);
                return State::Unused("its clock differs");
            }
            WAITING.lock().push((number, stack));
            return State::Awake(number);
        }
    }
    serial_println!("[cores] {} doesn't answer", id);
    apic::send(id, apic::Message::Reset);
    wait(10 * MILLISECOND, || false);
    State::NotWoken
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
/// only its own timer interrupting, until it may join in. Until then it
/// mustn't call what counts on having the kernel's lock, which is nearly
/// everything.
extern "C" fn arrive(core: &'static Core) -> ! {
    core.tables.load();
    interrupts::init_idt();
    unsafe {
        Cr4::write_raw(core.cr4);
        // What the page tables' caching bits mean: cores mustn't differ.
        Msr::new(IA32_PAT).write(core.pat);
        if let Some(moved) = core.clock_moved
            && Msr::new(IA32_TSC_ADJUST).read() != moved
        {
            Msr::new(IA32_TSC_ADJUST).write(moved);
        }
        // And nothing remembered from before that.
        x86_64::instructions::tlb::flush_all();
    }
    entry::init(); // programs' way in
    apic::enable_here();
    // Were it to take itself for another, it would use that one's stack: then
    // it had better not have come.
    if this_core::number() != core.number {
        crate::hlt_loop();
    }
    ARRIVED.store(core.number, Ordering::Release);
    if !answer_for_clock() {
        crate::hlt_loop();
    }
    set_number_for_programs();
    apic::start_timer(interrupts::CORE_TIMER_VECTOR, core.timer);
    while !JOINED.load(Ordering::Acquire) || this_core::used() & 1 << core.number == 0 {
        x86_64::instructions::interrupts::enable_and_hlt();
        x86_64::instructions::interrupts::disable();
    }
    kernel_lock::acquire();
    crate::scheduler::idle()
}

/// /proc/cores: a line for each.
pub fn list() -> String {
    let times: Vec<(usize, [u64; 3])> = crate::scheduler::cpu_times().collect();
    let line = |number: usize| {
        let busy = times.iter().find(|(core, _)| *core == number).map_or(0, |(_, times)| times[0] + times[1]);
        format!("core {number}: runs programs, busy for {}.{:02} s so far", busy / 1_000_000_000, busy / 10_000_000 % 100)
    };
    let Ok(cores) = CORES.try_get() else {
        return line(0) + "\n";
    };
    cores
        .iter()
        .map(|(id, state)| match state {
            State::Awake(number) => format!("{} (APIC {id})\n", line(*number)),
            State::Unused(why) => format!("a core that isn't used: {why} (APIC {id})\n"),
            State::NotWoken => format!("a core that didn't wake (APIC {id})\n"),
            State::TooMany => format!("a core that isn't used: Velora uses {} at most (APIC {id})\n", this_core::MAX),
        })
        .collect()
}

const _: () = assert!(size_of::<Start>() == 54);
