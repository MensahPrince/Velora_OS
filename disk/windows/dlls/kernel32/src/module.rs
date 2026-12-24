// ============================================================
// module.rs
// The program and its DLLs, as they're in memory. ntdll's loader.rs has the
// list. Only what was loaded with the program is there: nothing loads another
// DLL later yet.
// ============================================================

use crate::ntdll::*;
use crate::path::both;
use crate::{Bool, SetLastError, worked};
use core::ffi::CStr;
use core::ptr::{null, null_mut};
use nt::{AnsiString, Handle, Status, UnicodeString};

/// ERROR_MOD_NOT_FOUND and ERROR_PROC_NOT_FOUND.
const NO_MODULE: u32 = 126;
const NO_FUNCTION: u32 = 127;

fn find(name: &[u16]) -> Handle {
    let mut base = null_mut();
    let length = name.len().min(0x7FFF) as u16 * 2;
    let string = UnicodeString { length, maximum_length: length, buffer: name.as_ptr().cast_mut() };
    // SAFETY: both are where they say.
    if unsafe { LdrGetDllHandle(null(), null(), &string, &mut base) }.worked() {
        return base.cast();
    }
    SetLastError(NO_MODULE);
    null_mut()
}

both!(
    /// With no name, it's the program.
    GetModuleHandleW, GetModuleHandleA(name) -> Handle {
        // SAFETY: the kernel made the process's block.
        if name.is_empty() { unsafe { (*nt::peb()).image_base_address.cast() } } else { find(name) }
    }
);

/// `name` may be a number instead, below 65536.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetProcAddress(module: Handle, name: *const u8) -> *mut u8 {
    let mut address = null_mut();
    // SAFETY: the caller's string, and the rest is where it says.
    let status = unsafe {
        let base = if module.is_null() { (*nt::peb()).image_base_address } else { module.cast() };
        if name as usize <= 0xFFFF {
            LdrGetProcedureAddress(base, null(), name as u32, &mut address)
        } else {
            let length = CStr::from_ptr(name.cast()).count_bytes().min(0xFFFF) as u16;
            let string = AnsiString { length, maximum_length: length, buffer: name };
            LdrGetProcedureAddress(base, &string, 0, &mut address)
        }
    };
    if !status.worked() {
        SetLastError(if status == Status::DLL_NOT_FOUND { NO_MODULE } else { NO_FUNCTION });
    }
    address
}

#[unsafe(no_mangle)]
pub extern "system" fn DisableThreadLibraryCalls(module: Handle) -> Bool {
    worked(LdrDisableThreadCalloutsForDll(module.cast())) as Bool
}
