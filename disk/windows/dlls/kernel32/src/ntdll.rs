// ============================================================
// ntdll.rs
// The functions of ntdll.dll that are used here.
// ============================================================

use core::ffi::c_void;
use nt::{Handle, IoStatus, ObjectAttributes, Status, UnicodeString};

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    pub safe fn RtlGetLastWin32Error() -> u32;
    pub safe fn RtlSetLastWin32Error(error: u32);
    pub safe fn RtlNtStatusToDosError(status: Status) -> u32;
    pub safe fn RtlExitUserProcess(status: Status) -> !;
    pub fn RtlFlsAlloc(callback: *const c_void, index: *mut u32) -> Status;
    pub safe fn RtlFlsFree(index: u32) -> Status;
    pub fn RtlFlsGetValue(index: u32, value: *mut *mut c_void) -> Status;
    pub safe fn RtlFlsSetValue(index: u32, value: *mut c_void) -> Status;
    pub fn NtCreateFile(
        file: *mut Handle,
        access: u32,
        object: *const ObjectAttributes,
        status: *mut IoStatus,
        size: *const u64,
        attributes: u32,
        sharing: u32,
        disposition: u32,
        options: u32,
        extended: *const c_void,
        extended_length: u32,
    ) -> Status;
    pub fn NtClose(handle: Handle) -> Status;
    pub fn NtQueryInformationFile(file: Handle, status: *mut IoStatus, buffer: *mut c_void, length: u32, what: u32) -> Status;
    pub fn NtSetInformationFile(file: Handle, status: *mut IoStatus, buffer: *const c_void, length: u32, what: u32) -> Status;
    pub fn NtQueryDirectoryFile(
        directory: Handle,
        event: Handle,
        apc: *mut c_void,
        apc_context: *mut c_void,
        status: *mut IoStatus,
        buffer: *mut c_void,
        length: u32,
        what: u32,
        single: u8,
        mask: *const UnicodeString,
        restart: u8,
    ) -> Status;
    pub fn NtFlushBuffersFile(file: Handle, status: *mut IoStatus) -> Status;
    pub fn NtQueryFullAttributesFile(object: *const ObjectAttributes, information: *mut c_void) -> Status;
    pub fn NtVeloraName(what: u32, object: *const ObjectAttributes, new_name: *const UnicodeString) -> Status;
    pub fn NtQuerySystemTime(time: *mut u64) -> Status;
    pub fn NtDuplicateObject(
        from: Handle,
        handle: Handle,
        to: Handle,
        new: *mut Handle,
        access: u32,
        attributes: u32,
        options: u32,
    ) -> Status;
    pub fn NtDelayExecution(alertable: u8, time: *const i64) -> Status;
    pub fn NtTerminateProcess(process: Handle, status: Status) -> Status;
    pub fn NtWriteFile(
        file: Handle,
        event: Handle,
        apc: *mut c_void,
        apc_context: *mut c_void,
        status: *mut IoStatus,
        buffer: *const u8,
        length: u32,
        offset: *const u64,
        key: *const u32,
    ) -> Status;
    pub fn NtReadFile(
        file: Handle,
        event: Handle,
        apc: *mut c_void,
        apc_context: *mut c_void,
        status: *mut IoStatus,
        buffer: *mut u8,
        length: u32,
        offset: *const u64,
        key: *const u32,
    ) -> Status;
    pub fn NtQueryVolumeInformationFile(
        file: Handle,
        status: *mut IoStatus,
        buffer: *mut c_void,
        length: u32,
        what: u32,
    ) -> Status;
    pub fn NtVeloraConsole(file: Handle, what: u32, value: *mut u32) -> Status;
    pub fn NtAllocateVirtualMemory(
        process: Handle,
        address: *mut *mut u8,
        zero_bits: u64,
        size: *mut u64,
        kind: u32,
        protection: u32,
    ) -> Status;
    pub fn NtFreeVirtualMemory(process: Handle, address: *mut *mut u8, size: *mut u64, kind: u32) -> Status;
    pub fn NtProtectVirtualMemory(
        process: Handle,
        address: *mut *mut u8,
        size: *mut u64,
        protection: u32,
        old: *mut u32,
    ) -> Status;
    pub fn NtQueryVirtualMemory(
        process: Handle,
        address: *const c_void,
        what: u32,
        buffer: *mut c_void,
        length: u64,
        returned: *mut u64,
    ) -> Status;
    pub fn RtlAllocateHeap(heap: Handle, flags: u32, size: u64) -> *mut u8;
    pub fn RtlFreeHeap(heap: Handle, flags: u32, block: *mut u8) -> u8;
    pub fn RtlCreateHeap(
        flags: u32,
        address: *mut u8,
        most: u64,
        at_first: u64,
        lock: *mut u8,
        parameters: *mut u8,
    ) -> Handle;
    pub fn RtlDestroyHeap(heap: Handle) -> Handle;
}
