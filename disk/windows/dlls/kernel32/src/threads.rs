// ============================================================
// threads.rs
// Threads: starting, ending, stopping and asking about them. ntdll's
// threads.rs does what a thread needs before and after its function.
//
// SAFETY, for all of these: pointers are the caller's. The kernel checks those
// it's given.
// ============================================================

use crate::ntdll::*;
use crate::open::Security;
use crate::sync::{at, length};
use crate::{Bool, GetStdHandle, SetLastError, file, worked};
use core::ffi::c_void;
use core::ptr::null_mut;
use nt::{Handle, Status, THIS_PROCESS, THIS_THREAD, error};

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateThread(
    security: *const Security,
    stack: usize,
    function: *mut c_void,
    argument: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> Handle {
    const SUSPENDED: u32 = 0x4;
    const STACK_IS_SIZE: u32 = 0x1_0000;
    if flags & !(SUSPENDED | STACK_IS_SIZE) != 0 {
        SetLastError(error::INVALID_PARAMETER);
        return null_mut();
    }
    let mut thread = null_mut();
    let is_size = (flags & STACK_IS_SIZE != 0) as u8;
    unsafe {
        let how = (flags & SUSPENDED != 0) as u32 | (Security::inherits(security) as u32) << 1;
        let status = RtlVeloraCreateThread(&mut thread, function, argument, how, stack as u64, is_size, id);
        if worked(status) { thread } else { null_mut() }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn ExitThread(code: u32) -> ! {
    RtlExitUserThread(Status(code))
}

#[unsafe(no_mangle)]
pub extern "system" fn TerminateThread(thread: Handle, code: u32) -> Bool {
    if thread.is_null() {
        SetLastError(error::INVALID_HANDLE);
        return 0;
    }
    worked(unsafe { NtTerminateThread(thread, Status(code)) }) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCurrentThread() -> Handle {
    THIS_THREAD
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCurrentThreadId() -> u32 {
    // SAFETY: the kernel made the thread's block.
    unsafe { (*nt::teb()).thread_id as u32 }
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCurrentProcessId() -> u32 {
    // SAFETY: as above.
    unsafe { (*nt::teb()).process_id as u32 }
}

/// THREAD_BASIC_INFORMATION: how it ended (or 259), its block, its process, its
/// number, the processors it may run on, and its priority in the upper half of
/// the last.
fn about(thread: Handle) -> Option<[u64; 6]> {
    let mut basic = [0u64; 6];
    worked(unsafe { NtQueryInformationThread(thread, 0, basic.as_mut_ptr().cast(), 48, null_mut()) }).then_some(basic)
}

/// PROCESS_BASIC_INFORMATION, which only has it of this one. The third is the
/// processors.
fn about_process(process: Handle) -> Option<[u64; 6]> {
    let mut basic = [0u64; 6];
    worked(unsafe { NtQueryInformationProcess(process, 0, basic.as_mut_ptr().cast(), 48, null_mut()) }).then_some(basic)
}

#[unsafe(no_mangle)]
pub extern "system" fn GetThreadId(thread: Handle) -> u32 {
    about(thread).map_or(0, |basic| basic[3] as u32)
}

#[unsafe(no_mangle)]
pub extern "system" fn GetProcessId(process: Handle) -> u32 {
    about_process(process).map_or(0, |basic| basic[4] as u32)
}

/// 259 while it runs.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetExitCodeThread(thread: Handle, code: *mut u32) -> Bool {
    let Some(basic) = about(thread) else { return 0 };
    unsafe { *code = basic[0] as u32 };
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetExitCodeProcess(process: Handle, code: *mut u32) -> Bool {
    let Some(basic) = about_process(process) else { return 0 };
    unsafe { *code = basic[0] as u32 };
    1
}

/// When it started and ended, and how long it ran, in units of 100 ns. Velora
/// doesn't tell time in the kernel apart: all of it is the program's.
unsafe fn give_times(times: [u64; 4], out: [*mut u64; 4]) -> Bool {
    for (time, out) in times.into_iter().zip(out) {
        // At a multiple of 4.
        unsafe { out.write_unaligned(time) };
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetThreadTimes(thread: Handle, start: *mut u64, end: *mut u64, kernel: *mut u64, user: *mut u64) -> Bool {
    let mut times = [0u64; 4];
    if !worked(unsafe { NtQueryInformationThread(thread, 1, times.as_mut_ptr().cast(), 32, null_mut()) }) {
        return 0;
    }
    unsafe { give_times(times, [start, end, kernel, user]) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetProcessTimes(process: Handle, start: *mut u64, end: *mut u64, kernel: *mut u64, user: *mut u64) -> Bool {
    let mut times = [0u64; 4];
    if !worked(unsafe { NtQueryInformationProcess(process, 4, times.as_mut_ptr().cast(), 32, null_mut()) }) {
        return 0;
    }
    unsafe { give_times(times, [start, end, kernel, user]) }
}

/// Only a thread of this process.
#[unsafe(no_mangle)]
pub extern "system" fn OpenThread(_access: u32, inherit: Bool, id: u32) -> Handle {
    let mut thread = null_mut();
    let object = nt::ObjectAttributes {
        length: size_of::<nt::ObjectAttributes>() as u32,
        root: null_mut(),
        name: core::ptr::null(),
        attributes: if inherit != 0 { 2 } else { 0 },
        security: core::ptr::null(),
        quality: core::ptr::null(),
    };
    let status = unsafe { NtOpenThread(&mut thread, 0x1F_FFFF, &object, &[0, id as u64]) };
    if worked(status) { thread } else { null_mut() }
}

/// Only this process.
#[unsafe(no_mangle)]
pub extern "system" fn OpenProcess(_access: u32, _inherit: Bool, id: u32) -> Handle {
    if id == GetCurrentProcessId() {
        return THIS_PROCESS;
    }
    SetLastError(error::INVALID_PARAMETER);
    null_mut()
}

/// How often it was suspended before, or -1.
#[unsafe(no_mangle)]
pub extern "system" fn SuspendThread(thread: Handle) -> u32 {
    let mut before = 0;
    if worked(unsafe { NtSuspendThread(thread, &mut before) }) { before } else { u32::MAX }
}

#[unsafe(no_mangle)]
pub extern "system" fn ResumeThread(thread: Handle) -> u32 {
    let mut before = 0;
    if worked(unsafe { NtResumeThread(thread, &mut before) }) { before } else { u32::MAX }
}

/// It's only kept: Velora gives every thread the same.
#[unsafe(no_mangle)]
pub extern "system" fn SetThreadPriority(thread: Handle, priority: i32) -> Bool {
    worked(unsafe { NtSetInformationThread(thread, 3, (&raw const priority).cast(), 4) }) as Bool
}

#[unsafe(no_mangle)]
pub extern "system" fn GetThreadPriority(thread: Handle) -> i32 {
    about(thread).map_or(i32::MAX, |basic| (basic[5] >> 32) as i32)
}

/// Which it could run on before, or 0.
#[unsafe(no_mangle)]
pub extern "system" fn SetThreadAffinityMask(thread: Handle, processors: u64) -> u64 {
    let Some(basic) = about(thread) else { return 0 };
    if worked(unsafe { NtSetInformationThread(thread, 4, (&raw const processors).cast(), 8) }) { basic[4] } else { 0 }
}

/// `of_process` gets those the process may run on, and `all` those there are.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetProcessAffinityMask(process: Handle, of_process: *mut u64, all: *mut u64) -> Bool {
    let Some(basic) = about_process(process) else { return 0 };
    unsafe {
        *of_process = basic[2];
        *all = every_processor();
    }
    1
}

#[unsafe(no_mangle)]
pub extern "system" fn SetProcessAffinityMask(process: Handle, processors: u64) -> Bool {
    worked(unsafe { NtSetInformationProcess(process, 21, (&raw const processors).cast(), 8) }) as Bool
}

/// How many processors there are.
pub fn processors() -> u32 {
    // SAFETY: the kernel made the process's block.
    unsafe { (*nt::peb()).number_of_processors.max(1) }
}

/// A bit for each.
pub fn every_processor() -> u64 {
    u64::MAX >> (64 - processors().min(64))
}

#[unsafe(no_mangle)]
pub extern "system" fn GetCurrentProcessorNumber() -> u32 {
    unsafe { NtGetCurrentProcessorNumber() }
}

/// Let another thread run. It doesn't say whether there was one.
#[unsafe(no_mangle)]
pub extern "system" fn SwitchToThread() -> Bool {
    unsafe { NtYieldExecution() }.worked() as Bool
}

/// Sleep for so many milliseconds, or for ever if it's INFINITE. With 0 it only
/// lets others run.
#[unsafe(no_mangle)]
pub extern "system" fn Sleep(milliseconds: u32) {
    if milliseconds == 0 {
        SwitchToThread();
        return;
    }
    let time = length(milliseconds).or(Some(i64::MIN));
    // SAFETY: `time` is where it says.
    unsafe { NtDelayExecution(0, at(&time)) };
}

/// Nothing calls functions in a thread that sleeps, so it's never woken early.
#[unsafe(no_mangle)]
pub extern "system" fn SleepEx(milliseconds: u32, _alertable: Bool) -> u32 {
    Sleep(milliseconds);
    0
}

/// A thread's registers can't be looked at or set yet.
#[unsafe(no_mangle)]
pub extern "system" fn GetThreadContext(_thread: Handle, _context: *mut c_void) -> Bool {
    SetLastError(error::NOT_SUPPORTED);
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn SetThreadContext(_thread: Handle, _context: *const c_void) -> Bool {
    SetLastError(error::NOT_SUPPORTED);
    0
}

// ------------------------------------------------------------
// Debuggers, of which there are none
// ------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "system" fn IsDebuggerPresent() -> Bool {
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn OutputDebugStringA(_text: *const u8) {}

#[unsafe(no_mangle)]
pub extern "system" fn OutputDebugStringW(_text: *const u16) {}

/// Nothing can handle an exception yet, so it ends the program, and says so.
#[unsafe(no_mangle)]
pub extern "system" fn RaiseException(code: u32, _flags: u32, _count: u32, _arguments: *const u64) {
    /// Only tells a debugger a thread's name.
    const NAME: u32 = 0x406D_1388;
    if code == NAME {
        return;
    }
    let text = alloc::format!("exception {code:#010x}: Velora can't handle exceptions yet\n");
    // SAFETY: the text is as long as that, and nothing is used after the end.
    unsafe {
        file::WriteFile(GetStdHandle(-12i32 as u32), text.as_ptr(), text.len() as u32, null_mut(), null_mut());
        NtTerminateProcess(THIS_PROCESS, Status(code));
    }
}
