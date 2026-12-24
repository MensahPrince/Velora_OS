// ============================================================
// kernel32.rs
// The functions of kernel32.dll that are used here.
// ============================================================

use core::ffi::c_void;
use nt::Handle;

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    pub safe fn ExitProcess(code: u32) -> !;
    pub safe fn FlsAlloc(callback: Option<unsafe extern "system" fn(*mut c_void)>) -> u32;
    pub safe fn FlsGetValue(index: u32) -> *mut c_void;
    pub safe fn FlsSetValue(index: u32, value: *mut c_void) -> i32;
    pub safe fn GetCommandLineW() -> *const u16;
    pub safe fn GetFileType(file: Handle) -> u32;
    pub safe fn GetLastError() -> u32;
    pub safe fn GetProcessHeap() -> Handle;
    pub safe fn GetStdHandle(which: u32) -> Handle;
    pub fn HeapAlloc(heap: Handle, flags: u32, size: usize) -> *mut u8;
    pub fn HeapFree(heap: Handle, flags: u32, block: *mut u8) -> i32;
    pub fn HeapReAlloc(heap: Handle, flags: u32, block: *mut u8, size: usize) -> *mut u8;
    pub fn ReadFile(file: Handle, buffer: *mut u8, length: u32, count: *mut u32, overlapped: *mut c_void) -> i32;
    pub safe fn SetLastError(error: u32);
    pub fn WriteFile(file: Handle, buffer: *const u8, length: u32, count: *mut u32, overlapped: *mut c_void) -> i32;
}
