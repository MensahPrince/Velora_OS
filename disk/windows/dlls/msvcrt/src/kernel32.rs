// ============================================================
// kernel32.rs
// The functions of kernel32.dll that are used here.
// ============================================================

use core::ffi::{c_char, c_void};
use nt::{CriticalSection, Handle};

/// SECURITY_ATTRIBUTES.
#[repr(C)]
pub struct Security {
    pub length: u32,
    pub descriptor: *mut c_void,
    pub inherit: i32,
}

/// WIN32_FILE_ATTRIBUTE_DATA. Times are made, read and written, the lower
/// half first; sizes have the upper half first.
#[repr(C)]
#[derive(Default)]
pub struct AttributeData {
    pub attributes: u32,
    pub times: [[u32; 2]; 3],
    pub size: [u32; 2],
}

/// BY_HANDLE_FILE_INFORMATION.
#[repr(C)]
#[derive(Default)]
pub struct ByHandle {
    pub attributes: u32,
    pub times: [[u32; 2]; 3],
    pub volume: u32,
    pub size: [u32; 2],
    pub links: u32,
    pub index: [u32; 2],
}

/// WIN32_FIND_DATAA.
#[repr(C)]
pub struct FindData {
    pub attributes: u32,
    pub times: [[u32; 2]; 3],
    pub size: [u32; 2],
    reserved: [u32; 2],
    pub name: [u8; 260],
    short_name: [u8; 14],
}

impl Default for FindData {
    fn default() -> FindData {
        FindData { attributes: 0, times: [[0; 2]; 3], size: [0; 2], reserved: [0; 2], name: [0; 260], short_name: [0; 14] }
    }
}

#[link(name = "kernel32", kind = "raw-dylib")]
unsafe extern "system" {
    pub safe fn CloseHandle(handle: Handle) -> i32;
    pub fn CreateDirectoryA(path: *const c_char, security: *const Security) -> i32;
    pub fn CreateFileA(
        path: *const c_char,
        access: u32,
        sharing: u32,
        security: *const Security,
        creation: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    pub fn CreateThread(
        security: *const Security,
        stack: usize,
        function: *mut c_void,
        argument: *mut c_void,
        flags: u32,
        id: *mut u32,
    ) -> Handle;
    pub safe fn ExitThread(code: u32) -> !;
    pub safe fn ResumeThread(thread: Handle) -> u32;
    pub fn EnterCriticalSection(section: *mut CriticalSection);
    pub fn TryEnterCriticalSection(section: *mut CriticalSection) -> i32;
    pub fn LeaveCriticalSection(section: *mut CriticalSection);
    pub fn DeleteFileA(path: *const c_char) -> i32;
    pub fn DuplicateHandle(
        from: Handle,
        handle: Handle,
        to: Handle,
        new: *mut Handle,
        access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    pub fn FindClose(search: Handle) -> i32;
    pub fn FindFirstFileA(path: *const c_char, out: *mut FindData) -> Handle;
    pub fn FindNextFileA(search: Handle, out: *mut FindData) -> i32;
    pub safe fn FlushFileBuffers(file: Handle) -> i32;
    pub fn GetCurrentDirectoryA(room: u32, buffer: *mut c_char) -> u32;
    pub safe fn GetCurrentProcess() -> Handle;
    pub fn GetFileAttributesA(path: *const c_char) -> u32;
    pub fn GetFileAttributesExA(path: *const c_char, level: u32, out: *mut AttributeData) -> i32;
    pub fn GetFileInformationByHandle(file: Handle, out: *mut ByHandle) -> i32;
    pub fn GetFileSizeEx(file: Handle, size: *mut i64) -> i32;
    pub fn GetFullPathNameA(path: *const c_char, room: u32, buffer: *mut c_char, name: *mut *mut c_char) -> u32;
    pub fn GetTempPathA(room: u32, buffer: *mut c_char) -> u32;
    pub fn MoveFileA(from: *const c_char, to: *const c_char) -> i32;
    pub fn RemoveDirectoryA(path: *const c_char) -> i32;
    pub fn SetCurrentDirectoryA(path: *const c_char) -> i32;
    pub safe fn SetEndOfFile(file: Handle) -> i32;
    pub fn SetFileAttributesA(path: *const c_char, attributes: u32) -> i32;
    pub fn SetFilePointerEx(file: Handle, distance: i64, new: *mut i64, from: u32) -> i32;
    pub safe fn SetStdHandle(which: u32, handle: Handle) -> i32;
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
