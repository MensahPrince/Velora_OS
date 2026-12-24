use crate::this_core;
use core::sync::atomic::Ordering;
use lazy_static::lazy_static;
use x86_64::VirtAddr;
use x86_64::PrivilegeLevel;
use x86_64::structures::DescriptorTablePointer;
use x86_64::structures::gdt::Descriptor;
use x86_64::structures::tss::TaskStateSegment;
use x86_64::structures::gdt::SegmentSelector;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

// RSP0 — the kernel stack the CPU switches to automatically on any
// ring3 -> ring0 transition (a syscall, or *any* hardware interrupt that
// happens to fire while ring-3 code is running) — used to be a single
// shared static here, which only worked with one ring-3 thread at a time:
// two threads transitioning through the same physical stack region can
// corrupt each other's in-flight state. It's now per-thread instead (see
// `set_rsp0` and `scheduler::schedule`, which calls it on every switch),
// (and each core has a TSS of its own: this is the first's), which means `TSS` has to be genuinely mutable at runtime rather than a
// `lazy_static!` — that only ever hands out `&TaskStateSegment`, by
// design, since it's meant for one-time initialization. A plain
// `static mut`, written through raw pointers (`&raw mut`/`&raw const`,
// never a live `&mut` or `&` reference held across other code), is the
// standard way to have real mutable global state in a `no_std` kernel.
static mut TSS: TaskStateSegment = TaskStateSegment::new();

lazy_static! {
    static ref GDT: Tables = Tables::new(unsafe { &*core::ptr::addr_of!(TSS) }, 0);
}

// The order matters: the `syscall`/`sysret` instructions (src/entry.rs)
// don't read descriptors, they derive segment selectors from the STAR MSR by
// fixed offsets. `syscall` loads CS = kernel code and SS = kernel code + 8,
// so kernel data must come right after kernel code; `sysret` loads
// SS = base + 8 and CS = base + 16, so user data must come right before user
// code.
const KERNEL_CODE: SegmentSelector = SegmentSelector::new(1, PrivilegeLevel::Ring0);
const KERNEL_DATA: SegmentSelector = SegmentSelector::new(2, PrivilegeLevel::Ring0);
const USER_DATA: SegmentSelector = SegmentSelector::new(3, PrivilegeLevel::Ring3);
const USER_CODE: SegmentSelector = SegmentSelector::new(4, PrivilegeLevel::Ring3);
/// The first core's TSS, which takes two entries. Each core has its TSS in a
/// place of its own, so the selector in its task register says which core it
/// is (`number_of`).
const FIRST_TSS: usize = 5;

/// A core's segment table. Each has its own, since each needs its own TSS;
/// the rest is the same. (The `x86_64` crate's holds only eight entries.)
#[repr(C, align(8))]
pub struct Tables {
    entries: [u64; FIRST_TSS + 2 * this_core::MAX],
    tss: SegmentSelector,
}

/// The core whose TSS `selector` is for; the first, if it's from before there
/// was one.
pub fn number_of(selector: u16) -> usize {
    (selector as usize).saturating_sub(FIRST_TSS * 8) / 16
}

impl Tables {
    fn new(tss: &'static TaskStateSegment, number: usize) -> Tables {
        let mut entries = [0; FIRST_TSS + 2 * this_core::MAX];
        let mut put = |at: usize, descriptor| match descriptor {
            Descriptor::UserSegment(value) => entries[at] = value,
            Descriptor::SystemSegment(low, high) => (entries[at], entries[at + 1]) = (low, high),
        };
        let at = FIRST_TSS + 2 * number;
        put(1, Descriptor::kernel_code_segment());
        put(2, Descriptor::kernel_data_segment());
        put(3, Descriptor::user_data_segment());
        put(4, Descriptor::user_code_segment());
        put(at, Descriptor::tss_segment(tss));
        Tables { entries, tss: SegmentSelector::new(at as u16, PrivilegeLevel::Ring0) }
    }

    /// New ones for core `number`, with a stack for double faults. They're
    /// never freed.
    ///
    /// Not on the heap: the processor reads them whatever the page tables,
    /// and a program's don't map it. They're in frames of their own, reached
    /// through the map of all physical memory, which every one has.
    pub fn for_core(number: usize) -> Option<&'static Tables> {
        #[repr(C, align(16))]
        struct Room {
            stack: [u8; 4096 * 5],
            tss: TaskStateSegment,
            tables: Tables,
        }
        let frame = crate::memory::allocate_contiguous(size_of::<Room>().div_ceil(4096) as u64)?;
        let room: *mut Room = (crate::memory::physical_memory_offset() + frame.start_address().as_u64()).as_mut_ptr();
        unsafe {
            let mut tss = TaskStateSegment::new();
            // The end of its stack is where the next field is.
            tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = VirtAddr::from_ptr(&raw const (*room).tss).align_down(16u64);
            (&raw mut (*room).tss).write(tss);
            this_core::block_of(number).tss.store(&raw mut (*room).tss, Ordering::Relaxed);
            (&raw mut (*room).tables).write(Tables::new(&*(&raw const (*room).tss), number));
            Some(&*(&raw const (*room).tables))
        }
    }

    /// Have this core use them. Only once: a TSS can't be loaded twice.
    pub fn load(&'static self) {
        use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
        let table = DescriptorTablePointer {
            limit: (size_of_val(&self.entries) - 1) as u16,
            base: VirtAddr::from_ptr(&self.entries),
        };
        unsafe {
            x86_64::instructions::tables::lgdt(&table);
            CS::set_reg(KERNEL_CODE);
            // Every other segment register gets the kernel data selector too,
            // so none is left holding a selector from the bootloader's GDT,
            // whose layout differs from this one.
            SS::set_reg(KERNEL_DATA);
            DS::set_reg(KERNEL_DATA);
            ES::set_reg(KERNEL_DATA);
            x86_64::instructions::tables::load_tss(self.tss);
        }
    }
}

pub fn init() {
    unsafe {
        let tss = &mut *core::ptr::addr_of_mut!(TSS);
        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = {
            const STACK_SIZE: usize = 4096 * 5;
            static mut STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];

            let stack_start = VirtAddr::from_ptr(&raw const STACK);
            let stack_end = stack_start + STACK_SIZE;
            stack_end
        };
        // A default RSP0, for any thread that hasn't been assigned its
        // own yet (in practice, just thread 0 — see `scheduler::init` —
        // which is never actually expected to enter ring 3). Every other
        // thread gets its own via `set_rsp0`, called on every scheduler
        // switch (`scheduler::schedule`).
        tss.privilege_stack_table[0] = {
            const STACK_SIZE: usize = 4096 * 5;
            static mut STACK: [u8; STACK_SIZE] = [0; STACK_SIZE];

            let stack_start = VirtAddr::from_ptr(&raw const STACK);
            let stack_end = stack_start + STACK_SIZE;
            stack_end
        };
    }

    GDT.load();
    this_core::block().tss.store(&raw mut TSS, Ordering::Relaxed);
}

/// The (code, data) segment selectors for ring 3, for whoever's about to
/// drop into user mode (see `src/userspace.rs`) to load into CS/SS (via
/// the `iretq` frame) and DS/ES/FS/GS respectively.
pub fn user_selectors() -> (SegmentSelector, SegmentSelector) {
    (USER_CODE, USER_DATA)
}

/// The four selectors the STAR MSR needs for `syscall`/`sysret`, in the
/// order `x86_64::registers::model_specific::Star::write` takes them:
/// user code, user data, kernel code, kernel data.
pub fn syscall_selectors() -> (SegmentSelector, SegmentSelector, SegmentSelector, SegmentSelector) {
    (
        USER_CODE,
        USER_DATA,
        KERNEL_CODE,
        KERNEL_DATA,
    )
}

/// Point RSP0 at `stack_top` — called by `scheduler::schedule` on every
/// switch, so whichever thread is about to run has its *own* privilege-
/// transition stack rather than sharing one with every other ring-3-
/// capable thread in the system.
///
/// Safe to call as a plain write, unlike the CR3 switch
/// `scheduler::context::switch_to` performs: this doesn't change what
/// memory is currently accessible (RSP0 is only consulted by the CPU
/// later, at the next actual interrupt/syscall), so there's no
/// "in-between" state to worry about, and no reason it needs to happen
/// atomically with the register/stack switch the way CR3 does.
///
/// # Safety
/// Interrupts must be off, so that it stays on one core and nothing comes
/// between.
pub unsafe fn set_rsp0(stack_top: VirtAddr) {
    let core = this_core::block();
    // `syscall` doesn't switch stacks as an interrupt does: its entry stub
    // takes this by hand.
    core.kernel_rsp.store(stack_top.as_u64(), Ordering::Relaxed);
    unsafe { (*core.tss.load(Ordering::Relaxed)).privilege_stack_table[0] = stack_top };
}
