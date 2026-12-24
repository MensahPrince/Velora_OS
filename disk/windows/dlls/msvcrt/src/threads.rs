// ============================================================
// threads.rs
// Starting threads as C programs do, and jumping back to where a thread was.
// ============================================================

use crate::errors::{EACCES, EAGAIN, EINVAL, set_errno};
use crate::kernel32::*;
use alloc::boxed::Box;
use core::arch::naked_asm;
use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use nt::Handle;

const SUSPENDED: u32 = 0x4;

/// The slot for the handle that a thread closes itself as it ends.
static OWN_HANDLE: AtomicU32 = AtomicU32::new(u32::MAX);

pub fn set_up() {
    OWN_HANDLE.store(FlsAlloc(None), Relaxed);
}

/// Why there's no thread.
fn failed() {
    set_errno(if GetLastError() == 5 { EACCES } else { EAGAIN });
}

/// A thread's handle, which the caller closes, or 0 with errno. What the
/// library keeps for each thread, it makes when it's needed.
///
/// SAFETY, here and below: the caller's function and pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _beginthreadex(
    security: *const Security,
    stack: u32,
    function: *mut c_void,
    argument: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> usize {
    if function.is_null() {
        set_errno(EINVAL);
        return 0;
    }
    let thread = unsafe { CreateThread(security, stack as usize, function, argument, flags, id) };
    if thread.is_null() {
        failed();
    }
    thread as usize
}

#[unsafe(no_mangle)]
pub extern "C" fn _endthreadex(code: u32) -> ! {
    ExitThread(code)
}

struct Start {
    function: extern "C" fn(*mut c_void),
    argument: *mut c_void,
    handle: Handle,
}

unsafe extern "system" fn begin(start: *mut c_void) -> u32 {
    // SAFETY: `_beginthread` made it, for this.
    let start = unsafe { Box::from_raw(start.cast::<Start>()) };
    let (function, argument) = (start.function, start.argument);
    FlsSetValue(OWN_HANDLE.load(Relaxed), start.handle);
    drop(start);
    function(argument);
    _endthread()
}

/// The simpler one: the handle closes as the thread ends, so it's of little
/// use. -1 with errno if it fails.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _beginthread(function: Option<extern "C" fn(*mut c_void)>, stack: u32, argument: *mut c_void) -> isize {
    let Some(function) = function else {
        set_errno(EINVAL);
        return -1;
    };
    let start = Box::into_raw(Box::new(Start { function, argument, handle: null_mut() }));
    // It has to know its handle before it runs.
    unsafe {
        let thread = CreateThread(null_mut(), stack as usize, begin as *mut c_void, start.cast(), SUSPENDED, null_mut());
        if thread.is_null() {
            drop(Box::from_raw(start));
            failed();
            return -1;
        }
        (*start).handle = thread;
        ResumeThread(thread);
        thread as isize
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _endthread() -> ! {
    let handle = FlsGetValue(OWN_HANDLE.load(Relaxed));
    if !handle.is_null() {
        CloseHandle(handle);
    }
    ExitThread(0)
}

/// Keep where the program is, and the registers that a function has to leave as
/// they were, in the 256 bytes at `buffer` (RCX), laid out as Microsoft's are.
/// The second argument says how to undo what's in between, which takes
/// exceptions, so it's only kept.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _setjmp(_buffer: *mut c_void, _frame: *mut c_void) -> i32 {
    naked_asm!(
        "mov [rcx], rdx",
        "mov [rcx + 0x08], rbx",
        "lea rax, [rsp + 8]", // as it is after this returns
        "mov [rcx + 0x10], rax",
        "mov [rcx + 0x18], rbp",
        "mov [rcx + 0x20], rsi",
        "mov [rcx + 0x28], rdi",
        "mov [rcx + 0x30], r12",
        "mov [rcx + 0x38], r13",
        "mov [rcx + 0x40], r14",
        "mov [rcx + 0x48], r15",
        "mov rax, [rsp]",
        "mov [rcx + 0x50], rax",
        "stmxcsr [rcx + 0x58]",
        "fnstcw [rcx + 0x5C]",
        "movdqu [rcx + 0x60], xmm6",
        "movdqu [rcx + 0x70], xmm7",
        "movdqu [rcx + 0x80], xmm8",
        "movdqu [rcx + 0x90], xmm9",
        "movdqu [rcx + 0xA0], xmm10",
        "movdqu [rcx + 0xB0], xmm11",
        "movdqu [rcx + 0xC0], xmm12",
        "movdqu [rcx + 0xD0], xmm13",
        "movdqu [rcx + 0xE0], xmm14",
        "movdqu [rcx + 0xF0], xmm15",
        "xor eax, eax",
        "ret",
    )
}

/// The same.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _setjmpex(_buffer: *mut c_void, _frame: *mut c_void) -> i32 {
    naked_asm!("jmp {}", sym _setjmp)
}

/// Go back there, where `_setjmp` returns again: this time `value`, or 1 if
/// that's 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn longjmp(_buffer: *const c_void, _value: i32) -> ! {
    naked_asm!(
        "mov eax, 1",
        "test edx, edx",
        "cmovnz eax, edx",
        "mov rbx, [rcx + 0x08]",
        "mov rbp, [rcx + 0x18]",
        "mov rsi, [rcx + 0x20]",
        "mov rdi, [rcx + 0x28]",
        "mov r12, [rcx + 0x30]",
        "mov r13, [rcx + 0x38]",
        "mov r14, [rcx + 0x40]",
        "mov r15, [rcx + 0x48]",
        "ldmxcsr [rcx + 0x58]",
        "fnclex",
        "fldcw [rcx + 0x5C]",
        "movdqu xmm6, [rcx + 0x60]",
        "movdqu xmm7, [rcx + 0x70]",
        "movdqu xmm8, [rcx + 0x80]",
        "movdqu xmm9, [rcx + 0x90]",
        "movdqu xmm10, [rcx + 0xA0]",
        "movdqu xmm11, [rcx + 0xB0]",
        "movdqu xmm12, [rcx + 0xC0]",
        "movdqu xmm13, [rcx + 0xD0]",
        "movdqu xmm14, [rcx + 0xE0]",
        "movdqu xmm15, [rcx + 0xF0]",
        "mov rdx, [rcx + 0x50]",
        "mov rsp, [rcx + 0x10]",
        "jmp rdx",
    )
}
