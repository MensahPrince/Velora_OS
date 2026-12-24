// ============================================================
// calls.rs
// The system calls. The numbers are Velora's (src/personality/windows/mod.rs
// in the kernel): Windows' own change from version to version, so programs
// always come through here.
// ============================================================

use core::arch::naked_asm;
use core::ffi::c_void;
use nt::{Handle, IoStatus, ObjectAttributes, Status, UnicodeString};

/// `syscall` overwrites RCX, so the first argument goes in R10. The others
/// are where the caller put them.
macro_rules! system_call {
    ($(#[$about:meta])* $number:literal $name:ident($($argument:ident: $kind:ty),* $(,)?)) => {
        $(#[$about])*
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $name($($argument: $kind),*) -> Status {
            naked_asm!("mov r10, rcx", "mov eax, {}", "syscall", "ret", const $number)
        }
    };
}

system_call!(0 NtTerminateProcess(process: Handle, status: Status));
system_call!(1 NtWriteFile(
    file: Handle,
    event: Handle,
    apc: *mut c_void,
    apc_context: *mut c_void,
    status: *mut IoStatus,
    buffer: *const u8,
    length: u32,
    offset: *const u64,
    key: *const u32,
));
system_call!(2 NtProtectVirtualMemory(process: Handle, address: *mut *mut u8, size: *mut u64, protection: u32, old: *mut u32));
system_call!(
    /// Velora's own: find the DLL called `name`, and map it.
    3 NtVeloraMapDll(name: *const UnicodeString, base: *mut *mut u8)
);
system_call!(4 NtAllocateVirtualMemory(
    process: Handle,
    address: *mut *mut u8,
    zero_bits: u64,
    size: *mut u64,
    kind: u32,
    protection: u32,
));
system_call!(5 NtFreeVirtualMemory(process: Handle, address: *mut *mut u8, size: *mut u64, kind: u32));
system_call!(6 NtQueryVirtualMemory(
    process: Handle,
    address: *const c_void,
    what: u32,
    buffer: *mut c_void,
    length: u64,
    returned: *mut u64,
));
system_call!(7 NtReadFile(
    file: Handle,
    event: Handle,
    apc: *mut c_void,
    apc_context: *mut c_void,
    status: *mut IoStatus,
    buffer: *mut u8,
    length: u32,
    offset: *const u64,
    key: *const u32,
));
system_call!(8 NtQueryVolumeInformationFile(
    file: Handle,
    status: *mut IoStatus,
    buffer: *mut c_void,
    length: u32,
    what: u32,
));
system_call!(
    /// Velora's own: the console's settings (0 to get them, 1 to set them), and
    /// 2 to forget what's been typed.
    9 NtVeloraConsole(file: Handle, what: u32, value: *mut u32)
);
system_call!(10 NtDelayExecution(alertable: u8, time: *const i64));
system_call!(11 NtCreateFile(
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
));
system_call!(12 NtClose(handle: Handle));
system_call!(13 NtQueryInformationFile(file: Handle, status: *mut IoStatus, buffer: *mut c_void, length: u32, what: u32));
system_call!(14 NtSetInformationFile(file: Handle, status: *mut IoStatus, buffer: *const c_void, length: u32, what: u32));
system_call!(15 NtQueryDirectoryFile(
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
));
system_call!(16 NtFlushBuffersFile(file: Handle, status: *mut IoStatus));
system_call!(17 NtQueryFullAttributesFile(object: *const ObjectAttributes, information: *mut c_void));
system_call!(
    /// Velora's own: delete (0) or rename (2, or 3 to replace) a file, delete a
    /// directory (1), or make one the current one (4).
    18 NtVeloraName(what: u32, object: *const ObjectAttributes, new_name: *const UnicodeString)
);
system_call!(19 NtQuerySystemTime(time: *mut u64));
system_call!(20 NtDuplicateObject(
    from: Handle,
    handle: Handle,
    to: Handle,
    new: *mut Handle,
    access: u32,
    attributes: u32,
    options: u32,
));
