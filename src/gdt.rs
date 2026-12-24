use lazy_static::lazy_static;
use x86_64::VirtAddr;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable};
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
// which means `TSS` has to be genuinely mutable at runtime rather than a
// `lazy_static!` — that only ever hands out `&TaskStateSegment`, by
// design, since it's meant for one-time initialization. A plain
// `static mut`, written through raw pointers (`&raw mut`/`&raw const`,
// never a live `&mut` or `&` reference held across other code), is the
// standard way to have real mutable global state in a `no_std` kernel.
static mut TSS: TaskStateSegment = TaskStateSegment::new();

lazy_static! {
    // The order matters: the `syscall`/`sysret` instructions (the Linux
    // syscall path, src/personality/linux/mod.rs) don't read descriptors, they derive
    // segment selectors from the STAR MSR by fixed offsets. `syscall`
    // loads CS = kernel code and SS = kernel code + 8, so kernel data must
    // come right after kernel code; `sysret` loads SS = base + 8 and
    // CS = base + 16, so user data must come right before user code.
    static ref GDT: Tables = Tables::new(unsafe { &*core::ptr::addr_of!(TSS) });
}

/// A core's segment table and the selectors for what's in it. Each core has
/// its own, since each needs its own TSS; the selectors are the same.
pub struct Tables(GlobalDescriptorTable, Selectors);

impl Tables {
    fn new(tss: &'static TaskStateSegment) -> Tables {
        let mut gdt = GlobalDescriptorTable::new();
        let code_selector = gdt.add_entry(Descriptor::kernel_code_segment());
        let kernel_data_selector = gdt.add_entry(Descriptor::kernel_data_segment());
        let user_data_selector = gdt.add_entry(Descriptor::user_data_segment());
        let user_code_selector = gdt.add_entry(Descriptor::user_code_segment());
        let tss_selector = gdt.add_entry(Descriptor::tss_segment(tss));
        Tables(
            gdt,
            Selectors {
                code_selector,
                kernel_data_selector,
                tss_selector,
                user_code_selector,
                user_data_selector,
            },
        )
    }

    /// New ones for another core, with a stack for double faults. They're
    /// never freed.
    pub fn for_core() -> Tables {
        use alloc::boxed::Box;
        let stack = Box::leak(alloc::vec![0u128; 4096 * 5 / 16].into_boxed_slice());
        let mut tss = TaskStateSegment::new();
        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = VirtAddr::from_ptr(stack.as_ptr_range().end);
        Tables::new(Box::leak(Box::new(tss)))
    }

    /// Have this core use them. Only once: a TSS can't be loaded twice.
    pub fn load(&'static self) {
        use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
        self.0.load();
        unsafe {
            CS::set_reg(self.1.code_selector);
            // Every other segment register gets the kernel data selector too,
            // so none is left holding a selector from the bootloader's GDT,
            // whose layout differs from this one.
            SS::set_reg(self.1.kernel_data_selector);
            DS::set_reg(self.1.kernel_data_selector);
            ES::set_reg(self.1.kernel_data_selector);
            x86_64::instructions::tables::load_tss(self.1.tss_selector);
        }
    }
}

struct Selectors {
    code_selector: SegmentSelector,
    kernel_data_selector: SegmentSelector,
    tss_selector: SegmentSelector,
    user_code_selector: SegmentSelector,
    user_data_selector: SegmentSelector,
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
}

/// The (code, data) segment selectors for ring 3, for whoever's about to
/// drop into user mode (see `src/userspace.rs`) to load into CS/SS (via
/// the `iretq` frame) and DS/ES/FS/GS respectively.
pub fn user_selectors() -> (SegmentSelector, SegmentSelector) {
    (GDT.1.user_code_selector, GDT.1.user_data_selector)
}

/// The four selectors the STAR MSR needs for `syscall`/`sysret`, in the
/// order `x86_64::registers::model_specific::Star::write` takes them:
/// user code, user data, kernel code, kernel data.
pub fn syscall_selectors() -> (SegmentSelector, SegmentSelector, SegmentSelector, SegmentSelector) {
    (
        GDT.1.user_code_selector,
        GDT.1.user_data_selector,
        GDT.1.code_selector,
        GDT.1.kernel_data_selector,
    )
}

/// The current thread's RSP0, mirrored for `entry::syscall_entry`. The CPU
/// switches to RSP0 by itself on an interrupt from ring 3, but `syscall`
/// doesn't switch stacks at all, so the entry stub loads this by hand.
/// Read only from that stub, with interrupts off.
#[unsafe(no_mangle)]
pub static mut SYSCALL_KERNEL_RSP: u64 = 0;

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
/// Must not be called concurrently from two contexts — true today, since
/// this kernel is single-core and every call site already runs with
/// interrupts disabled.
pub unsafe fn set_rsp0(stack_top: VirtAddr) {
    unsafe {
        (*core::ptr::addr_of_mut!(TSS)).privilege_stack_table[0] = stack_top;
        *core::ptr::addr_of_mut!(SYSCALL_KERNEL_RSP) = stack_top.as_u64();
    }
}
