// ============================================================
// calls.rs
// The system calls. The numbers are Velora's (src/personality/windows/mod.rs
// in the kernel): Windows' own change from version to version, so programs
// always come through here.
// ============================================================

use core::arch::naked_asm;
use core::ffi::c_void;
use nt::{Handle, IoStatus, Status, UnicodeString};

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
