use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

use crate::println;
use lazy_static::lazy_static;

// in src/interrupts.rs

use crate::gdt;

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        unsafe {
            idt.double_fault.set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
        }
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.general_protection_fault.set_handler_fn(general_protection_fault_handler);

        // The rest of the CPU exceptions a buggy program can trigger. Before
        // these existed, each one hit an empty IDT slot and escalated to a
        // double fault, taking the whole kernel down. Now each goes through
        // `user_fault_or_panic`, which kills just the offending process if
        // it came from ring 3.
        idt.divide_error.set_handler_fn(divide_error_handler);
        idt.overflow.set_handler_fn(overflow_handler);
        idt.bound_range_exceeded.set_handler_fn(bound_range_exceeded_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.device_not_available.set_handler_fn(device_not_available_handler);
        idt.segment_not_present.set_handler_fn(segment_not_present_handler);
        idt.stack_segment_fault.set_handler_fn(stack_segment_fault_handler);
        idt.x87_floating_point.set_handler_fn(x87_floating_point_handler);
        idt.alignment_check.set_handler_fn(alignment_check_handler);
        idt.simd_floating_point.set_handler_fn(simd_floating_point_handler);
        // A hand-written entry stub rather than an `x86-interrupt`
        // function: it saves every register, so a signal handler can be
        // started from here (see `timer_entry`).
        unsafe {
            idt[InterruptIndex::Timer.as_usize()]
                .set_handler_addr(x86_64::VirtAddr::new(timer_entry as *const () as u64));
        }
        idt[InterruptIndex::Keyboard.as_usize()].set_handler_fn(keyboard_interrupt_handler);

        // Every other PIC line (spurious IRQ7/IRQ15, RTC, a second serial
        // port, ...) is left unmasked by PICS.initialize(). Without a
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

        // The syscall gate (src/syscall.rs). DPL 3 so ring-3 code is
        // actually allowed to reach it with `int 0x80` — every other gate
        // above defaults to DPL 0, meaning only the kernel itself could
        // ever trigger them with a software `int`, which is what we want
        // for those.
        //
        // `set_handler_addr`, not `set_handler_fn`: syscall::entry is a
        // naked function with no parameters, not an `extern "x86-interrupt"
        // fn` — see its doc comment for why. `set_handler_fn` only accepts
        // the latter (it's the only thing implementing `HandlerFuncType`);
        // `set_handler_addr` is the lower-level escape hatch that just
        // takes a raw address instead.
        unsafe {
            idt[SYSCALL_VECTOR as usize]
                .set_handler_addr(x86_64::VirtAddr::new(crate::syscall::entry as *const () as u64))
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

/// Decide what a CPU exception means, based on where it happened.
///
/// From ring 3 (the low two bits of the saved CS, its privilege level, are
/// 3): it's a bug in that one program — a bad pointer, an illegal
/// instruction, a divide by zero. Kill just that process
/// (`scheduler::kill_current_thread`, the same path a bad syscall pointer
/// already takes) and let everything else, the shell included, carry on.
/// That's safe from inside an exception handler for the same reason it's
/// safe from inside a syscall: entering from ring 3 always lands on the
/// faulting thread's own kernel stack (RSP0), and ring-3 code can't be
/// holding any kernel lock.
///
/// From ring 0: the kernel itself is broken, and there's no sensible way to
/// carry on, so this still panics with the full details.
fn user_fault_or_panic(stack_frame: &InterruptStackFrame, what: core::fmt::Arguments) {
    if stack_frame.code_segment & 3 == 3 {
        crate::scheduler::kill_current_thread(format_args!(
            "{} at rip {:#x}",
            what,
            stack_frame.instruction_pointer.as_u64()
        ));
    }
    panic!("EXCEPTION: {}\n{:#?}", what, stack_frame);
}

// CR2 holds the address that was actually accessed when the fault happened.
extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    use x86_64::registers::control::Cr2;

    // A write to a page shared copy-on-write after a fork, by the program
    // or by the kernel on its behalf: give the writer its own copy and
    // carry on, as if nothing had happened.
    let write_to_present_page =
        error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE | PageFaultErrorCode::PROTECTION_VIOLATION);
    if write_to_present_page && crate::memory::resolve_copy_on_write(Cr2::read()) {
        return;
    }

    user_fault_or_panic(
        &stack_frame,
        format_args!("page fault accessing {:#x} ({:?})", Cr2::read().as_u64(), error_code),
    );
}

extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    user_fault_or_panic(
        &stack_frame,
        format_args!("general protection fault (error code {:#x})", error_code),
    );
}

extern "x86-interrupt" fn divide_error_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("divide error"));
}

extern "x86-interrupt" fn overflow_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("overflow"));
}

extern "x86-interrupt" fn bound_range_exceeded_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("bound range exceeded"));
}

extern "x86-interrupt" fn invalid_opcode_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("invalid opcode"));
}

extern "x86-interrupt" fn device_not_available_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("device not available (FPU/SSE)"));
}

extern "x86-interrupt" fn segment_not_present_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    user_fault_or_panic(
        &stack_frame,
        format_args!("segment not present (error code {:#x})", error_code),
    );
}

extern "x86-interrupt" fn stack_segment_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    user_fault_or_panic(
        &stack_frame,
        format_args!("stack segment fault (error code {:#x})", error_code),
    );
}

extern "x86-interrupt" fn x87_floating_point_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("x87 floating-point error"));
}

extern "x86-interrupt" fn alignment_check_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    user_fault_or_panic(
        &stack_frame,
        format_args!("alignment check (error code {:#x})", error_code),
    );
}

extern "x86-interrupt" fn simd_floating_point_handler(stack_frame: InterruptStackFrame) {
    user_fault_or_panic(&stack_frame, format_args!("SIMD floating-point error"));
}

// Ring-3 code (src/userspace.rs) reaches src/syscall.rs via `int 0x80`.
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

macro_rules! unhandled_pic_interrupt {
    ($name:ident, $vector:expr) => {
        extern "x86-interrupt" fn $name(_stack_frame: InterruptStackFrame) {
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
unhandled_pic_interrupt!(irq12_handler, PIC_2_OFFSET + 4);
unhandled_pic_interrupt!(irq13_handler, PIC_2_OFFSET + 5);
unhandled_pic_interrupt!(irq14_handler, PIC_2_OFFSET + 6);
unhandled_pic_interrupt!(irq15_handler, PIC_2_OFFSET + 7);

/// Every register of the code a timer interrupt interrupted: the
/// general-purpose ones `timer_entry` pushes (in the same order as
/// `linux::SyscallFrame`'s first fifteen), then what the CPU pushed. Rust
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

/// The timer interrupt's entry. An `x86-interrupt` function only saves
/// the registers it uses, and can change only RIP, RSP and RFLAGS of the
/// code it returns to; starting a signal handler in a program that's busy
/// in a loop needs all of them, both to save in the handler's frame (for
/// `rt_sigreturn` to restore exactly) and to set its arguments. So this
/// pushes every general-purpose register into a `TrapFrame` and returns
/// with whatever `timer_interrupt` left there.
///
/// Stack alignment: from ring 3 or ring 0, the CPU aligns RSP to 16 before
/// pushing its five words; fifteen more make 160 bytes, so RSP is 16-byte
/// aligned at the `call`, as the C ABI wants.
#[unsafe(naked)]
unsafe extern "C" fn timer_entry() {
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
        body = sym timer_interrupt,
    );
}

// The EOI must happen before scheduler::tick(): tick() may switch to a
// different thread's stack, in which case this specific call doesn't
// "return" here again until that thread is scheduled back in — possibly a
// long time from now. Acknowledging the interrupt has to happen right
// away regardless, or the PIC would never deliver another timer interrupt.
extern "C" fn timer_interrupt(frame: &mut TrapFrame) {
    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Timer.as_u8());
    }
    // A program interrupted in ring 3 may have a signal to act on while it
    // never makes a syscall: ended by Ctrl+C, stopped by Ctrl+Z, or a
    // handler to run, which starts as this interrupt returns.
    if frame.cs & 3 == 3 {
        crate::process::signals_at_interrupt(frame);
    }
    crate::scheduler::tick();
}

// in/src/interrupts.rs

// Scancode decoding and printing used to happen right here, in interrupt
// context. It now happens in the `print_keypresses` async task
// (src/task/keyboard.rs); this handler just reads the raw scancode and
// hands it off, so keystrokes can't block or slow down other interrupts.
extern "x86-interrupt" fn keyboard_interrupt_handler(
    _stack_frame: InterruptStackFrame)
{
    use x86_64::instructions::port::Port;
    use x86_64::registers::control::Cr3;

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

    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };
    crate::task::keyboard::add_scancode(scancode);

    if interrupted_page_table != kernel_page_table {
        unsafe { Cr3::write(interrupted_page_table, page_table_flags) };
    }

    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Keyboard.as_u8());
    }
}
