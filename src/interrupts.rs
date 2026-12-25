use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

use crate::println;
use core::sync::atomic::Ordering;
use lazy_static::lazy_static;

// in src/interrupts.rs

use crate::gdt;
use crate::memory::Filled;
use crate::kernel_lock::{self, Interrupt};
use crate::this_core;

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
        }
        // The CPU exceptions a program can cause: hand-written entry stubs
        // (`fault_stub!`), which save every register, so a fault in ring 3
        // can start the program's signal handler (see `fault_body`).
        unsafe {
            use x86_64::VirtAddr;
            let at = |stub: unsafe extern "C" fn()| VirtAddr::new(stub as *const () as u64);
            idt.divide_error.set_handler_addr(at(fault_0));
            idt.overflow.set_handler_addr(at(fault_4));
            idt.bound_range_exceeded.set_handler_addr(at(fault_5));
            idt.invalid_opcode.set_handler_addr(at(fault_6));
            idt.device_not_available.set_handler_addr(at(fault_7));
            idt.segment_not_present.set_handler_addr(at(fault_11));
            idt.stack_segment_fault.set_handler_addr(at(fault_12));
            idt.general_protection_fault.set_handler_addr(at(fault_13));
            idt.page_fault.set_handler_addr(at(fault_14));
            idt.x87_floating_point.set_handler_addr(at(fault_16));
            idt.alignment_check.set_handler_addr(at(fault_17));
            idt.simd_floating_point.set_handler_addr(at(fault_19));
        }
        // A hand-written entry stub rather than an `x86-interrupt`
        // function: it saves every register, so a signal handler can be
        // started from here (see `timer_entry`).
        unsafe {
            idt[InterruptIndex::Timer.as_usize()]
                .set_handler_addr(x86_64::VirtAddr::new(timer_entry as *const () as u64));
        }
        idt[InterruptIndex::Keyboard.as_usize()].set_handler_fn(keyboard_interrupt_handler);

        // Every other PIC line (spurious IRQ7/IRQ15, RTC, a second serial
        // port, ...) may be let through (`unmask_irq`). Without a
        // handler here, one of those firing would hit an empty IDT slot and
        // triple-fault the kernel. Give them all a minimal handler that just
        // acknowledges the interrupt.
        idt[(PIC_1_OFFSET + 2) as usize].set_handler_fn(irq2_handler);
        idt[(PIC_1_OFFSET + 3) as usize].set_handler_fn(irq3_handler);
        idt[(PIC_1_OFFSET + 4) as usize].set_handler_fn(irq4_handler);
        idt[(PIC_1_OFFSET + 5) as usize].set_handler_fn(irq5_handler);
        idt[(PIC_1_OFFSET + 6) as usize].set_handler_fn(irq6_handler);
        idt[(PIC_1_OFFSET + 7) as usize].set_handler_fn(irq7_handler);
        idt[PIC_2_OFFSET as usize].set_handler_fn(irq8_handler);
        idt[(PIC_2_OFFSET + 1) as usize].set_handler_fn(irq9_handler);
        idt[(PIC_2_OFFSET + 2) as usize].set_handler_fn(irq10_handler);
        idt[(PIC_2_OFFSET + 3) as usize].set_handler_fn(irq11_handler);
        idt[(PIC_2_OFFSET + 4) as usize].set_handler_fn(irq12_handler);
        idt[(PIC_2_OFFSET + 5) as usize].set_handler_fn(irq13_handler);
        idt[(PIC_2_OFFSET + 6) as usize].set_handler_fn(irq14_handler);
        idt[(PIC_2_OFFSET + 7) as usize].set_handler_fn(irq15_handler);

        // Past the PICs' lines: a device's message (src/apic.rs).
        idt[MESSAGE_VECTOR as usize].set_handler_fn(message_handler);
        idt[USB_VECTOR as usize].set_handler_fn(usb_handler);
        unsafe {
            idt[CORE_TIMER_VECTOR as usize]
                .set_handler_addr(x86_64::VirtAddr::new(core_timer_entry as *const () as u64));
            idt[CALL_VECTOR as usize].set_handler_addr(x86_64::VirtAddr::new(call_entry as *const () as u64));
        }
        idt[crate::apic::SPURIOUS_VECTOR as usize].set_handler_fn(spurious_handler);

        // The syscall gate (src/entry.rs). DPL 3 so ring-3 code is
        // actually allowed to reach it with `int 0x80` — every other gate
        // above defaults to DPL 0, meaning only the kernel itself could
        // ever trigger them with a software `int`, which is what we want
        // for those.
        //
        // `set_handler_addr`, not `set_handler_fn`: entry::interrupt_entry is a
        // naked function with no parameters, not an `extern "x86-interrupt"
        // fn` — see its doc comment for why. `set_handler_fn` only accepts
        // the latter (it's the only thing implementing `HandlerFuncType`);
        // `set_handler_addr` is the lower-level escape hatch that just
        // takes a raw address instead.
        unsafe {
            idt[SYSCALL_VECTOR as usize]
                .set_handler_addr(x86_64::VirtAddr::new(crate::entry::interrupt_entry as *const () as u64))
                .set_privilege_level(x86_64::PrivilegeLevel::Ring3);
        }

        idt
    };
}

pub fn init_idt() {
    IDT.load();
}

extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    println!("EXCEPTION: BREAKPOINT\n{:#?}", stack_frame);
}

extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) -> ! {
    use x86_64::registers::control::Cr2;
    panic!(
        "EXCEPTION: DOUBLE FAULT\nerror_code={:#x}\nCR2={:?}\n{:#?}",
        error_code,
        Cr2::read(),
        stack_frame
    );
}

/// Every register of the code a CPU exception interrupted, as
/// `fault_common` saves them: the general-purpose ones (in `TrapFrame`'s
/// order), the vector and error code the stub pushed (0 for an exception
/// without one), then what the CPU pushed.
#[repr(C)]
pub struct FaultFrame {
    pub registers: [u64; 15],
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl FaultFrame {
    /// The same registers as a `TrapFrame`, to share the timer's signal
    /// delivery.
    fn to_trap(&self) -> TrapFrame {
        let r = &self.registers;
        TrapFrame {
            r15: r[0], r14: r[1], r13: r[2], r12: r[3], rbx: r[4], rbp: r[5], r9: r[6], r8: r[7],
            r10: r[8], rdx: r[9], rsi: r[10], rdi: r[11], rax: r[12], r11: r[13], rcx: r[14],
            rip: self.rip, cs: self.cs, rflags: self.rflags, rsp: self.rsp, ss: self.ss,
        }
    }

    fn set_from_trap(&mut self, t: &TrapFrame) {
        self.registers = [t.r15, t.r14, t.r13, t.r12, t.rbx, t.rbp, t.r9, t.r8, t.r10, t.rdx, t.rsi, t.rdi, t.rax, t.r11, t.rcx];
        (self.rip, self.cs, self.rflags, self.rsp, self.ss) = (t.rip, t.cs, t.rflags, t.rsp, t.ss);
    }
}

/// An exception's entry stub: push a 0 where the CPU pushes no error code,
/// so every frame looks alike, then the vector, and go on to
/// `fault_common`.
macro_rules! fault_stub {
    ($name:ident, $vector:literal, error_code) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            core::arch::naked_asm!(concat!("push ", $vector), "jmp {common}", common = sym fault_common);
        }
    };
    ($name:ident, $vector:literal) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            core::arch::naked_asm!("push 0", concat!("push ", $vector), "jmp {common}", common = sym fault_common);
        }
    };
}

fault_stub!(fault_0, 0);
fault_stub!(fault_4, 4);
fault_stub!(fault_5, 5);
fault_stub!(fault_6, 6);
fault_stub!(fault_7, 7);
fault_stub!(fault_11, 11, error_code);
fault_stub!(fault_12, 12, error_code);
fault_stub!(fault_13, 13, error_code);
fault_stub!(fault_14, 14, error_code);
fault_stub!(fault_16, 16);
fault_stub!(fault_17, 17, error_code);
fault_stub!(fault_19, 19);

/// What every exception stub goes on to: save the general-purpose
/// registers into a `FaultFrame`, run `fault_body`, put back whatever it
/// left there, drop the vector and error code, and return. Alignment: the
/// CPU aligns RSP to 16 and pushes five or six words, the stub makes that
/// seven, and fifteen more make 22 words, a multiple of 16 bytes at the
/// `call`.
#[unsafe(naked)]
unsafe extern "C" fn fault_common() {
    core::arch::naked_asm!(
        "push rcx",
        "push r11",
        "push rax",
        "push rdi",
        "push rsi",
        "push rdx",
        "push r10",
        "push r8",
        "push r9",
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "cld",
        "call {body}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "pop r9",
        "pop r8",
        "pop r10",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop rax",
        "pop r11",
        "pop rcx",
        "add rsp, 16",
        "iretq",
        body = sym fault_body,
    );
}

fn fault_name(vector: u64) -> &'static str {
    match vector {
        0 => "divide error",
        4 => "overflow",
        5 => "bound range exceeded",
        6 => "invalid opcode",
        7 => "device not available (FPU/SSE)",
        11 => "segment not present",
        12 => "stack segment fault",
        13 => "general protection fault",
        14 => "page fault",
        16 => "x87 floating-point error",
        17 => "alignment check",
        19 => "SIMD floating-point error",
        _ => "exception",
    }
}

/// The signal a CPU exception in a program raises, with siginfo's code and
/// address, as Linux chooses them: SIGFPE for arithmetic (divide by zero,
/// or an unmasked floating-point exception, coded by which one), SIGILL
/// for an invalid opcode (at the instruction), SIGSEGV for a bad memory
/// access (at the address: SEGV_MAPERR if nothing is mapped there,
/// SEGV_ACCERR if the access isn't allowed) or a protection fault, SIGBUS
/// for misalignment and segment faults.
fn fault_signal(frame: &FaultFrame, cr2: u64, unreadable: bool) -> (u8, crate::signal::SigInfo) {
    use crate::signal::*;
    let info = |code: i32, addr: u64| SigInfo { code, addr, ..SigInfo::default() };
    match frame.vector {
        0 => (SIGFPE, info(FPE_INTDIV, frame.rip)),
        6 => (SIGILL, info(ILL_ILLOPN, frame.rip)),
        14 => {
            let present = PageFaultErrorCode::from_bits_truncate(frame.error_code)
                .contains(PageFaultErrorCode::PROTECTION_VIOLATION);
            if unreadable || !present && crate::memory::past_end_at(cr2) {
                return (SIGBUS, info(BUS_ADRERR, cr2)); // a file mapping past the file's end, or the disk failed
            }
            (SIGSEGV, info(if present { SEGV_ACCERR } else { SEGV_MAPERR }, cr2))
        }
        16 | 19 => (SIGFPE, info(float_exception_code(frame.vector), frame.rip)),
        17 => (SIGBUS, info(BUS_ADRALN, 0)),
        11 | 12 => (SIGBUS, SigInfo::KERNEL),
        _ => (SIGSEGV, SigInfo::KERNEL), // #GP, #OF, #BR, #NM
    }
}

/// siginfo's code for an x87 (#MF) or SSE (#XM) floating-point exception:
/// the first that's flagged and unmasked, in the order Linux checks them.
fn float_exception_code(vector: u64) -> i32 {
    use crate::signal::*;
    let (status, masks) = if vector == 19 {
        let mut mxcsr = 0u32;
        unsafe { core::arch::asm!("stmxcsr [{}]", in(reg) &mut mxcsr, options(nostack)) };
        (mxcsr & 0x3f, (mxcsr >> 7) & 0x3f)
    } else {
        let (mut sw, mut cw) = (0u16, 0u16);
        unsafe { core::arch::asm!("fnstsw [{}]", "fnstcw [{}]", in(reg) &mut sw, in(reg) &mut cw, options(nostack)) };
        ((sw & 0x3f) as u32, (cw & 0x3f) as u32)
    };
    let raised = status & !masks;
    // Invalid, divide by zero, overflow, underflow, precision (denormal,
    // bit 1, has no code of its own).
    for (bit, code) in [(0x1, FPE_FLTINV), (0x4, FPE_FLTDIV), (0x8, FPE_FLTOVF), (0x10, FPE_FLTUND), (0x20, FPE_FLTRES)] {
        if raised & bit != 0 {
            return code;
        }
    }
    0
}

/// A CPU exception. A write to a page shared copy-on-write after a fork
/// (by the program, or by the kernel on its behalf) gets the writer its
/// own copy, and carries on as if nothing happened.
///
/// Otherwise, from ring 3 (the low two bits of the saved CS, its
/// privilege level, are 3), it's the program's: the signal Linux would
/// send (`fault_signal`) is raised, and handled on the way out, as at a
/// timer interrupt: a handler starts when this returns (and can fix things
/// and return, or jump elsewhere), or the default action ends the
/// process. That's safe from here for the same reason it is from a
/// syscall: entering from ring 3 lands on the thread's own kernel stack,
/// and ring-3 code can't hold a kernel lock.
///
/// From ring 0 the kernel itself is broken, and this panics.
extern "C" fn fault_body(frame: &mut FaultFrame) {
    use x86_64::registers::control::Cr2;
    let cr2 = if frame.vector == 14 { Cr2::read().as_u64() } else { 0 };
    let _kernel = Interrupt::enter(frame.cs);
    let mut unreadable = false;
    if frame.vector == 14 {
        let error = PageFaultErrorCode::from_bits_truncate(frame.error_code);
        // Another thread of the program, on another core, may have come here
        // for the same page first, and then it's all done.
        if crate::memory::access_allowed(
            cr2,
            error.contains(PageFaultErrorCode::CAUSED_BY_WRITE),
            error.contains(PageFaultErrorCode::INSTRUCTION_FETCH),
        ) {
            return;
        }
        // It goes by what's there now, not by what the processor saw: that
        // may have changed since, while this core waited for the lock.
        let address = x86_64::VirtAddr::new_truncate(cr2);
        if error.contains(PageFaultErrorCode::CAUSED_BY_WRITE) && crate::memory::resolve_copy_on_write(address) {
            return;
        }
        // A page of BSS touched for the first time: give it its frame.
        // Below the stack's lowest page, within its limit: grow it.
        if crate::memory::populate_zero_fill(address) || crate::memory::populate_stack_page(address) {
            return;
        }
        // A page of a file, touched for the first time. That may take a read
        // from the disk, for which this goes on as a system call would, with
        // interrupts on: only a program can have come here for it. (Whether
        // there is one is asked with them off, together with all the rest:
        // else another thread could put it there after it was looked for, and
        // be done by the time it's asked if one is.)
        if frame.cs & 3 == 3 && crate::memory::file_page_at(address) {
            x86_64::instructions::interrupts::enable();
            let filled = crate::memory::populate_file_page(address);
            x86_64::instructions::interrupts::disable();
            match filled {
                Filled::Failed => unreadable = true,
                _ => return, // it tries again
            }
        }
    }
    if frame.cs & 3 != 3 {
        panic!(
            "EXCEPTION: {} (error code {:#x}) at rip {:#x}, cr2 {:#x}, rsp {:#x}",
            fault_name(frame.vector), frame.error_code, frame.rip, cr2, frame.rsp
        );
    }
    if frame.vector == 14 && crate::scheduler::being_mapped(cr2, 1) {
        crate::scheduler::yield_now();
        return; // it tries again
    }
    let (signal, info) = fault_signal(frame, cr2, unreadable);
    crate::serial_println!(
        "[proc]  {} at rip {:#x} (address {:#x}): signal {}",
        fault_name(frame.vector), frame.rip, info.addr, signal
    );
    crate::scheduler::force_fault_signal(signal, info);
    let mut trap = frame.to_trap();
    crate::process::signals_at_interrupt(&mut trap);
    frame.set_from_trap(&trap);
}

// Ring-3 code (src/userspace.rs) reaches src/personality/velora.rs via `int 0x80`.
// 0x80 sits well clear of both the CPU exception range (0-31) and the
// PIC's hardware IRQ range (32-47), so it can't collide with either.
const SYSCALL_VECTOR: u8 = 0x80;

// IPC Interrupts

use pic8259::ChainedPics;
use spin;

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

pub static PICS: spin::Mutex<ChainedPics> =
    spin::Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex {
    Timer = PIC_1_OFFSET,
    Keyboard,
}

impl InterruptIndex {
    fn as_u8(self) -> u8 {
        self as u8
    }

    fn as_usize(self) -> usize {
        usize::from(self.as_u8())
    }
}

/// Let a PCI device's interrupt line `irq` through the PICs (and the
/// cascade line, for the second one). PCI's interrupts are level-triggered,
/// as devices share them, and the PICs have to be told; a BIOS does that,
/// and UEFI firmware needn't.
pub fn unmask_irq(irq: u8) {
    unmask(irq, true);
}

/// The same for a line that isn't PCI's but one old device's alone, whose
/// interrupts are edges: the mouse's.
pub fn unmask_own_irq(irq: u8) {
    unmask(irq, false);
}

fn unmask(irq: u8, level: bool) {
    if irq >= 16 {
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut pics = PICS.lock();
        let [mut first, mut second] = unsafe { pics.read_masks() };
        if irq < 8 {
            first &= !(1 << irq);
        } else {
            second &= !(1 << (irq - 8));
            first &= !(1 << 2);
        }
        // The edge/level control registers: a bit for each line, which the
        // timer's, the keyboard's and a few others don't have.
        if !matches!(irq, 0 | 1 | 2 | 8 | 13) {
            let mut levels = x86_64::instructions::port::Port::<u8>::new(if irq < 8 { 0x4D0 } else { 0x4D1 });
            unsafe {
                let (set, bit) = (levels.read(), 1 << (irq % 8));
                levels.write(if level { set | bit } else { set & !bit });
            }
        }
        unsafe { pics.write_masks(first, second) };
    });
}

// The PIC lines with no driver of their own: the network card's and the
// SATA controller's, which PCI firmware routes to one of them (maybe the
// same), are checked for on each (that only reads and writes a few of
// their registers and wakes a thread: no locks but the scheduler's, no
// heap).
macro_rules! unhandled_pic_interrupt {
    ($name:ident, $vector:expr) => {
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame) {
            let _kernel = Interrupt::enter(stack_frame.code_segment);
            let irq = ($vector - PIC_1_OFFSET) as u8;
            if crate::net::card::interrupt(irq) {
                crate::net::wake();
            }
            crate::ahci::interrupt(irq);
            crate::usb::interrupt(irq);
            unsafe {
                PICS.lock().notify_end_of_interrupt($vector);
            }
        }
    };
}

unhandled_pic_interrupt!(irq2_handler, PIC_1_OFFSET + 2);
unhandled_pic_interrupt!(irq3_handler, PIC_1_OFFSET + 3);
unhandled_pic_interrupt!(irq4_handler, PIC_1_OFFSET + 4);
unhandled_pic_interrupt!(irq5_handler, PIC_1_OFFSET + 5);
unhandled_pic_interrupt!(irq6_handler, PIC_1_OFFSET + 6);
unhandled_pic_interrupt!(irq7_handler, PIC_1_OFFSET + 7);
unhandled_pic_interrupt!(irq8_handler, PIC_2_OFFSET);
unhandled_pic_interrupt!(irq9_handler, PIC_2_OFFSET + 1);
unhandled_pic_interrupt!(irq10_handler, PIC_2_OFFSET + 2);
unhandled_pic_interrupt!(irq11_handler, PIC_2_OFFSET + 3);

/// The mouse's. (A PCI device may have been given the line instead.)
extern "x86-interrupt" fn irq12_handler(stack_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;
    let _kernel = Interrupt::enter(stack_frame.code_segment);
    if unsafe { Port::<u8>::new(0x64).read() } & FROM_MOUSE == FROM_MOUSE {
        crate::mouse::add_byte(unsafe { Port::<u8>::new(0x60).read() });
    }
    if crate::net::card::interrupt(12) {
        crate::net::wake();
    }
    crate::ahci::interrupt(12);
    crate::usb::interrupt(12);
    unsafe {
        PICS.lock().notify_end_of_interrupt(PIC_2_OFFSET + 4);
    }
}

/// In the keyboard controller's status: there's a byte, and it's the mouse's.
const FROM_MOUSE: u8 = 1 | 1 << 5;

unhandled_pic_interrupt!(irq13_handler, PIC_2_OFFSET + 5);
unhandled_pic_interrupt!(irq14_handler, PIC_2_OFFSET + 6);
unhandled_pic_interrupt!(irq15_handler, PIC_2_OFFSET + 7);

/// The network card's interrupt when it comes as a message, not on a line
/// of the PICs. As a "line", for the drivers, it's the first after theirs.
pub const MESSAGE_LINE: u8 = 16;
pub const MESSAGE_VECTOR: u8 = PIC_1_OFFSET + MESSAGE_LINE;

extern "x86-interrupt" fn message_handler(stack_frame: InterruptStackFrame) {
    let _kernel = Interrupt::enter(stack_frame.code_segment);
    if crate::net::card::interrupt(MESSAGE_LINE) {
        crate::net::wake();
    }
    crate::apic::end_of_interrupt();
}

/// Likewise for the USB controllers.
pub const USB_LINE: u8 = MESSAGE_LINE + 1;
pub const USB_VECTOR: u8 = PIC_1_OFFSET + USB_LINE;

extern "x86-interrupt" fn usb_handler(stack_frame: InterruptStackFrame) {
    let _kernel = Interrupt::enter(stack_frame.code_segment);
    crate::usb::interrupt(USB_LINE);
    crate::apic::end_of_interrupt();
}

/// The timer of a core other than the first, from its own APIC.
pub const CORE_TIMER_VECTOR: u8 = USB_VECTOR + 1;

/// Whether what was interrupted, on a core that `frame` came to, was the wait
/// for something to do (`scheduler::idle`).
fn was_idle(frame: &TrapFrame) -> bool {
    frame.cs & 3 == 0 && !this_core::block().has_kernel.load(Ordering::Relaxed)
}

/// Like `timer_interrupt`, but what's done once for the whole computer is the
/// first core's to do. With nothing to do there's nothing to change, so it
/// leaves the lock to those who work: whoever has something calls.
extern "C" fn core_timer_interrupt(frame: &mut TrapFrame) {
    this_core::block().ticks.fetch_add(1, Ordering::Relaxed);
    crate::apic::end_of_interrupt();
    if was_idle(frame) {
        return;
    }
    let kernel = Interrupt::enter(frame.cs);
    crate::scheduler::take_turns();
    after_turn(&kernel, frame);
}

/// Another core's call (`kernel_lock::call`). One with nothing to do has
/// woken by it, and goes on to look; one in the kernel, which got there by
/// itself, has nothing left to do either.
pub const CALL_VECTOR: u8 = CORE_TIMER_VECTOR + 1;

extern "C" fn call_interrupt(frame: &mut TrapFrame) {
    crate::apic::end_of_interrupt();
    if frame.cs & 3 != 3 {
        return;
    }
    let _kernel = Interrupt::enter(frame.cs);
    crate::scheduler::leave_if_unwanted();
    crate::process::signals_at_interrupt(frame);
}

/// The interrupted thread has the core again, or still.
fn after_turn(kernel: &Interrupt, frame: &mut TrapFrame) {
    if kernel.of_kernel() {
        // Another core may have been waiting for this one's system call.
        kernel_lock::let_others();
    } else if frame.cs & 3 == 3 {
        // A program interrupted in ring 3 may have a signal to act on while
        // it never makes a syscall: ended by Ctrl+C, stopped by Ctrl+Z, or a
        // handler to run, which starts as this interrupt returns.
        crate::process::signals_at_interrupt(frame);
    }
}

/// The APIC's word for "never mind": it isn't to be acknowledged.
extern "x86-interrupt" fn spurious_handler(_stack_frame: InterruptStackFrame) {}

/// Every register of the code a timer interrupt interrupted: the
/// general-purpose ones `timer_entry` pushes (in the same order as
/// `entry::SyscallFrame`'s first fifteen), then what the CPU pushed. Rust
/// code can change any of them, and `timer_entry` returns with what's here.
#[repr(C)]
pub struct TrapFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub r9: u64,
    pub r8: u64,
    pub r10: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rax: u64,
    pub r11: u64,
    pub rcx: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

/// The entry of an interrupt after which a signal's handler may start: the
/// timers', and another core's call. An `x86-interrupt` function only saves
/// the registers it uses, and can change only RIP, RSP and RFLAGS of the
/// code it returns to; starting a signal handler in a program that's busy
/// in a loop needs all of them, both to save in the handler's frame (for
/// `rt_sigreturn` to restore exactly) and to set its arguments. So this
/// pushes every general-purpose register into a `TrapFrame` and returns
/// with whatever its body left there.
///
/// Stack alignment: from ring 3 or ring 0, the CPU aligns RSP to 16 before
/// pushing its five words; fifteen more make 160 bytes, so RSP is 16-byte
/// aligned at the `call`, as the C ABI wants.
macro_rules! full_entry {
    ($name:ident, $body:ident) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            core::arch::naked_asm!(
                "push rcx",
                "push r11",
                "push rax",
                "push rdi",
                "push rsi",
                "push rdx",
                "push r10",
                "push r8",
                "push r9",
                "push rbp",
                "push rbx",
                "push r12",
                "push r13",
                "push r14",
                "push r15",
                "mov rdi, rsp",
                "cld", // the interrupted code may have left the direction flag set
                "call {body}",
                "pop r15",
                "pop r14",
                "pop r13",
                "pop r12",
                "pop rbx",
                "pop rbp",
                "pop r9",
                "pop r8",
                "pop r10",
                "pop rdx",
                "pop rsi",
                "pop rdi",
                "pop rax",
                "pop r11",
                "pop rcx",
                "iretq",
                body = sym $body,
            );
        }
    };
}

full_entry!(timer_entry, timer_interrupt);
full_entry!(core_timer_entry, core_timer_interrupt);
full_entry!(call_entry, call_interrupt);

// The EOI must happen before scheduler::tick(): tick() may switch to a
// different thread's stack, in which case this specific call doesn't
// "return" here again until that thread is scheduled back in — possibly a
// long time from now. Acknowledging the interrupt has to happen right
// away regardless, or the PIC would never deliver another timer interrupt.
extern "C" fn timer_interrupt(frame: &mut TrapFrame) {
    let kernel = Interrupt::enter(frame.cs);
    crate::time::count_tick();
    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Timer.as_u8());
    }
    crate::scheduler::tick();
    after_turn(&kernel, frame);
}

// in/src/interrupts.rs

// Scancode decoding and printing used to happen right here, in interrupt
// context. It now happens in the `print_keypresses` async task
// (src/task/keyboard.rs); this handler just reads the raw scancode and
// hands it off, so keystrokes can't block or slow down other interrupts.
extern "x86-interrupt" fn keyboard_interrupt_handler(
    stack_frame: InterruptStackFrame)
{
    use x86_64::instructions::port::Port;
    use x86_64::registers::control::Cr3;
    let _kernel = Interrupt::enter(stack_frame.code_segment);

    // add_scancode() (and the task wakeup it can trigger) touches
    // heap-backed queues — but this handler can run with *any* thread's
    // address space active, since a hardware interrupt doesn't care what
    // it interrupted. If that happens to be a thread with its own
    // (isolated) address space, the heap isn't mapped there at all, and
    // touching it faults. Force the kernel's own table for the duration
    // of the heap-touching part, then put back whatever was active before
    // this handler ran — its "resume" (an iretq, possibly straight back
    // into ring 3) needs its own address space, not the kernel's. Plain
    // Cr3::write is fine here (not the atomic asm dance
    // scheduler::context::switch_to needs): RSP never changes in this
    // function, and wherever it currently points — RSP0, or a
    // spawn_isolated thread's own dual-mapped kernel stack — is reachable
    // under both the interrupted address space and the kernel's, by
    // design (see spawn_isolated).
    let (interrupted_page_table, page_table_flags) = Cr3::read();
    let kernel_page_table = crate::scheduler::kernel_page_table();
    if interrupted_page_table != kernel_page_table {
        unsafe { Cr3::write(kernel_page_table, page_table_flags) };
    }

    let from_mouse = unsafe { Port::<u8>::new(0x64).read() } & FROM_MOUSE == FROM_MOUSE;
    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };
    if from_mouse {
        crate::mouse::add_byte(scancode);
    } else {
        crate::task::keyboard::add_scancode(scancode);
    }

    if interrupted_page_table != kernel_page_table {
        unsafe { Cr3::write(interrupted_page_table, page_table_flags) };
    }

    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Keyboard.as_u8());
    }
}
