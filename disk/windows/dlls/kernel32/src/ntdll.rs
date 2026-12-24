// ============================================================
// ntdll.rs
// The functions of ntdll.dll that are used here.
// ============================================================

use core::ffi::c_void;
use nt::{AnsiString, CriticalSection, Handle, IoStatus, ObjectAttributes, Status, UnicodeString};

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
    pub fn NtCreateEvent(event: *mut Handle, access: u32, object: *const ObjectAttributes, kind: u32, set: u8) -> Status;
    pub fn NtSetEvent(event: Handle, before: *mut i32) -> Status;
    pub fn NtResetEvent(event: Handle, before: *mut i32) -> Status;
    pub fn NtPulseEvent(event: Handle, before: *mut i32) -> Status;
    pub fn NtCreateMutant(mutex: *mut Handle, access: u32, object: *const ObjectAttributes, taken: u8) -> Status;
    pub fn NtReleaseMutant(mutex: Handle, before: *mut i32) -> Status;
    pub fn NtCreateSemaphore(
        semaphore: *mut Handle,
        access: u32,
        object: *const ObjectAttributes,
        count: i32,
        most: i32,
    ) -> Status;
    pub fn NtReleaseSemaphore(semaphore: Handle, count: i32, before: *mut i32) -> Status;
    pub fn NtOpenEvent(event: *mut Handle, access: u32, object: *const ObjectAttributes) -> Status;
    pub fn NtOpenMutant(mutex: *mut Handle, access: u32, object: *const ObjectAttributes) -> Status;
    pub fn NtOpenSemaphore(semaphore: *mut Handle, access: u32, object: *const ObjectAttributes) -> Status;
    pub fn NtWaitForSingleObject(object: Handle, alertable: u8, time: *const i64) -> Status;
    pub fn NtWaitForMultipleObjects(
        count: u32,
        objects: *const Handle,
        any: u32,
        alertable: u8,
        time: *const i64,
    ) -> Status;
    pub fn NtTerminateThread(thread: Handle, status: Status) -> Status;
    pub fn NtSuspendThread(thread: Handle, before: *mut u32) -> Status;
    pub fn NtResumeThread(thread: Handle, before: *mut u32) -> Status;
    pub fn NtOpenThread(thread: *mut Handle, access: u32, object: *const ObjectAttributes, id: *const [u64; 2]) -> Status;
    pub fn NtQueryInformationThread(
        thread: Handle,
        what: u32,
        buffer: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> Status;
    pub fn NtSetInformationThread(thread: Handle, what: u32, buffer: *const c_void, length: u32) -> Status;
    pub fn NtQueryInformationProcess(
        process: Handle,
        what: u32,
        buffer: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> Status;
    pub fn NtSetInformationProcess(process: Handle, what: u32, buffer: *const c_void, length: u32) -> Status;
    pub fn NtQueryObject(object: Handle, what: u32, buffer: *mut c_void, length: u32, returned: *mut u32) -> Status;
    pub fn NtSetInformationObject(object: Handle, what: u32, buffer: *const c_void, length: u32) -> Status;
    pub fn NtYieldExecution() -> Status;
    pub fn NtGetCurrentProcessorNumber() -> u32;
    pub fn NtQueryPerformanceCounter(counter: *mut i64, frequency: *mut i64) -> Status;
    pub fn RtlVeloraCreateThread(
        thread: *mut Handle,
        function: *mut c_void,
        argument: *mut c_void,
        flags: u32,
        stack: u64,
        is_size: u8,
        id: *mut u32,
    ) -> Status;
    pub safe fn RtlExitUserThread(status: Status) -> !;
    pub safe fn RtlVeloraClearTls(index: u32);
    pub fn RtlInitializeCriticalSectionAndSpinCount(section: *mut CriticalSection, spins: u32) -> Status;
    pub fn RtlSleepConditionVariableCS(
        variable: *mut *mut c_void,
        section: *mut CriticalSection,
        time: *const i64,
    ) -> Status;
    pub fn RtlSleepConditionVariableSRW(
        variable: *mut *mut c_void,
        lock: *mut *mut c_void,
        time: *const i64,
        flags: u32,
    ) -> Status;
    pub fn RtlAcquireSRWLockExclusive(lock: *mut *mut c_void);
    pub fn RtlReleaseSRWLockExclusive(lock: *mut *mut c_void);
    pub fn RtlRunOnceExecuteOnce(
        once: *mut u64,
        function: *const c_void,
        argument: *mut c_void,
        context: *mut *mut c_void,
    ) -> Status;
    pub fn RtlRunOnceBeginInitialize(once: *mut u64, flags: u32, context: *mut *mut c_void) -> Status;
    pub fn RtlRunOnceComplete(once: *mut u64, flags: u32, context: *mut c_void) -> Status;
    pub fn LdrGetDllHandle(
        path: *const u16,
        characteristics: *const u32,
        name: *const UnicodeString,
        base: *mut *mut u8,
    ) -> Status;
    pub fn LdrGetProcedureAddress(base: *mut u8, name: *const AnsiString, number: u32, address: *mut *mut u8) -> Status;
    pub safe fn LdrDisableThreadCalloutsForDll(base: *mut u8) -> Status;
}
