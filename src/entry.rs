// ============================================================
// entry.rs
// How programs get into the kernel to ask for something, and back out:
// the `syscall` instruction and `int 0x80`. What the numbers in the
// registers mean isn't known here. It depends on which system the program
// is for: see src/personality/mod.rs.
// ============================================================

use crate::kernel_lock;
use crate::this_core::{self, Block};
use crate::personality::Personality;
use crate::scheduler::{self, FORK_FRAME_WORDS};
use core::arch::naked_asm;
use x86_64::VirtAddr;
use x86_64::instructions::interrupts;
use x86_64::registers::model_specific::{Efer, EferFlags, KernelGsBase, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

/// Turn on the `syscall` instruction and point it at `syscall_entry`.
/// Called once on each core, after its GDT is loaded.
pub fn init() {
    let (user_code, user_data, kernel_code, kernel_data) = crate::gdt::syscall_selectors();
    Star::write(user_code, user_data, kernel_code, kernel_data)
        .expect("GDT layout doesn't satisfy syscall/sysret's ordering (see gdt.rs)");
    LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
    // Flags cleared on entry. Interrupts above all: the entry stub runs on
    // the user's stack for its first instructions (see below), and an
    // interrupt there would be handled on it.
    SFMask::write(
        RFlags::INTERRUPT_FLAG
            | RFlags::TRAP_FLAG
            | RFlags::DIRECTION_FLAG
            | RFlags::ALIGNMENT_CHECK
            | RFlags::NESTED_TASK,
    );
    // What `syscall_entry` finds with `swapgs`.
    KernelGsBase::write(VirtAddr::from_ptr(this_core::block()));
    unsafe { Efer::update(|flags| flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
}

/// Every register the entry stub saves, in memory order (the stub pushes
/// them in reverse). `dispatch` gets a pointer to this.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SyscallFrame {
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
    pub r11: u64, // user RFLAGS, saved there by `syscall`
    pub rcx: u64, // user RIP to return to, saved there by `syscall`
    pub user_rsp: u64,
}

impl SyscallFrame {
    // Positions in `to_words`' array.
    pub const RAX: usize = 12;
    pub const R11: usize = 13;
    pub const USER_RSP: usize = 15;

    /// The registers as an array, in memory order (`fork` keeps a copy).
    pub fn to_words(&self) -> [u64; FORK_FRAME_WORDS] {
        // SAFETY: SyscallFrame is repr(C) and exactly 16 u64s.
        unsafe { core::mem::transmute(*self) }
    }

    pub fn from_words(words: [u64; FORK_FRAME_WORDS]) -> SyscallFrame {
        unsafe { core::mem::transmute(words) }
    }
}

/// Return to ring 3 with `registers` (a `SyscallFrame`'s words) loaded, as
/// the end of `syscall_entry` does: where a `fork` child starts.
pub fn return_to_user(registers: &[u64; FORK_FRAME_WORDS]) -> ! {
    interrupts::disable();
    let frame = *registers; // onto this thread's own kernel stack
    kernel_lock::release(true);
    unsafe {
        core::arch::asm!(
            "mov rsp, {frame}",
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
            "pop rsp",
            "sysretq",
            frame = in(reg) frame.as_ptr(),
            options(noreturn),
        );
    }
}

/// Return to ring 3 with every register as in `context` (fifteen
/// general-purpose registers in `SyscallFrame` order, then RIP, RSP and
/// RFLAGS), by `iretq`, which unlike `sysretq` restores RCX and R11 too:
/// how `rt_sigreturn` goes back to code a signal interrupted anywhere. The
/// caller has checked RIP and RSP are user addresses and RFLAGS is safe.
/// Leaves whatever kernel stack frames led here behind: the next entry
/// into the kernel starts again from the top of this thread's stack.
pub fn return_to_user_context(context: &[u64; 18]) -> ! {
    interrupts::disable();
    let (user_code, user_data, _, _) = crate::gdt::syscall_selectors();
    // What `iretq` pops, after the registers: RIP, CS, RFLAGS, RSP, SS.
    let mut frame = [0u64; 20];
    frame[..15].copy_from_slice(&context[..15]);
    frame[15] = context[15];
    frame[16] = user_code.0 as u64;
    frame[17] = context[17];
    frame[18] = context[16];
    frame[19] = user_data.0 as u64;
    kernel_lock::release(true);
    unsafe {
        core::arch::asm!(
            "mov rsp, {frame}",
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
            frame = in(reg) frame.as_ptr(),
            options(noreturn),
        );
    }
}

/// Where `syscall` lands (LSTAR). `syscall` switches CS/SS and puts the
/// return address in RCX and RFLAGS in R11, but doesn't touch RSP, so the
/// first job is getting onto this thread's kernel stack (the same RSP0 the
/// CPU itself uses for interrupts from ring 3; see `gdt::set_rsp0`). Then
/// it saves every register (Linux preserves all but RAX/RCX/R11, so a C
/// library keeps values in RDI etc. across a syscall), calls
/// `dispatch` with a pointer to them, restores them, and returns to
/// ring 3 with `sysretq`.
#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    naked_asm!(
        // This core's block, by GS, until the registers are saved: interrupts
        // are off that long, and everywhere else GS is the program's.
        "swapgs",
        "mov qword ptr gs:[{user_rsp}], rsp",
        "mov rsp, qword ptr gs:[{kernel_rsp}]",
        "push qword ptr gs:[{user_rsp}]",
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
        "mov rsi, qword ptr gs:[{personality}]", // dispatch's 2nd argument
        "swapgs",
        // 16 pushes onto a 16-aligned stack top: still 16-aligned here, as
        // the call below requires.
        "mov rdi, rsp",
        // Interrupts are off when it returns, as they have to be: the last
        // pop puts RSP back on the user's stack, where none may land in
        // ring 0.
        "call {dispatch}",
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
        "add rsp, 8", // the saved RAX: the result in RAX replaces it
        "pop r11",
        "pop rcx",
        "pop rsp", // back on the user's stack, interrupts still off...
        "sysretq", // ...until here, which restores RFLAGS from R11
        user_rsp = const core::mem::offset_of!(Block, user_rsp),
        personality = const core::mem::offset_of!(Block, personality),
        kernel_rsp = const core::mem::offset_of!(Block, kernel_rsp),
        dispatch = sym dispatch,
    );
}

extern "C" fn dispatch(frame: &mut SyscallFrame, personality: &'static Personality) -> u64 {
    kernel_lock::acquire();
    // Let interrupts in for the syscall itself, as Linux does. With them off,
    // a long one (execve reading a 1 MB program off the disk) made the
    // keyboard drop keys.
    interrupts::enable();
    // They must come back on in ring 3, whatever was in R11.
    frame.r11 |= RFlags::INTERRUPT_FLAG.bits();
    let result = (personality.syscall)(frame);

    // `sysret` to a non-canonical RIP faults in ring 0 on Intel CPUs, with
    // the user's RSP already loaded. RCX holds the address after the
    // `syscall` instruction, so this only happens if that instruction was
    // the very last one before the canonical hole; refuse rather than risk
    // it.
    if VirtAddr::try_new(frame.rcx).is_err() {
        scheduler::kill_current_thread("syscall returning to a non-canonical address");
    }
    frame.r11 |= RFlags::INTERRUPT_FLAG.bits();
    interrupts::disable();
    kernel_lock::release(true);
    result
}

/// The IDT entry (src/interrupts.rs) points directly at this, via
/// `Entry::set_handler_addr` rather than `set_handler_fn` — it can't be a
/// normal `extern "x86-interrupt" fn`, because that calling convention
/// specifically hides the general-purpose registers from us (the compiler
/// relocates them as part of its own generated prologue before our
/// function body ever runs), and reading the syscall number and arguments
/// out of RAX/RDI/RSI/RDX is the entire point here.
///
/// # Safety
/// Must only ever be installed as an interrupt gate for a vector that's
/// reached via `int` from ring 3 (or ring 0) — the body assumes the CPU
/// has already pushed a standard interrupt frame (and, for a ring-3
/// caller, switched to RSP0) before it starts.
#[unsafe(naked)]
pub unsafe extern "C" fn interrupt_entry() {
    naked_asm!(
        // Save the *entire* general-purpose register set. Not just the
        // ones the calling convention below actually uses: whatever
        // called us gets every register back exactly as it left them
        // (except RAX, deliberately overwritten with the return value) —
        // otherwise a real program using registers this ABI doesn't touch
        // would see them silently corrupted across every syscall.
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        // Offsets below are all relative to RSP right here, after these
        // 15 pushes (r15 is the most recent push, so it's at [rsp+0]; rax
        // was pushed first, so it's the furthest away).
        "mov rdi, [rsp + 112]", // rax (syscall number) -> dispatch's 1st arg
        "mov rsi, [rsp + 72]",  // rdi (arg1) -> dispatch's 2nd arg
        "mov rdx, [rsp + 80]",  // rsi (arg2) -> dispatch's 3rd arg
        "mov rcx, [rsp + 88]",  // rdx (arg3) -> dispatch's 4th arg
        "mov r8, [rsp + 96]",   // rcx (arg4) -> dispatch's 5th arg
        // SysV requires RSP 16-aligned immediately before `call`, and
        // nothing here guarantees RSP0's own top was 16-aligned to begin
        // with — so rather than assume it, save RSP in a register whose
        // true original value is already safely on the stack (so
        // clobbering the register itself here is harmless), force-align,
        // call, then restore it exactly before touching the stack again.
        "mov r15, rsp",
        "and rsp, -16",
        "call {dispatch}",
        "mov rsp, r15",
        // Overwrite the saved RAX slot with the return value — this is
        // what ends up back in the caller's RAX after the pops below.
        "mov [rsp + 112], rax",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",
        "iretq",
        dispatch = sym dispatch_interrupt,
    );
}

extern "C" fn dispatch_interrupt(number: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64) -> u64 {
    let _kernel = kernel_lock::Interrupt::enter(3);
    (scheduler::current_personality().interrupt)(number, [arg1, arg2, arg3, arg4])
}
