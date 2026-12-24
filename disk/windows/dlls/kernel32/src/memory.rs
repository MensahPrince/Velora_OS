// ============================================================
// memory.rs
// VirtualAlloc and the others, and making heaps. (HeapAlloc and the rest are
// ntdll.dll's: see build.rs.)
// ============================================================

use crate::ntdll::*;
use crate::threads::{every_processor, processors};
use crate::{Bool, SetLastError, worked};
use core::ffi::c_void;
use core::ptr::null_mut;
use nt::{Handle, THIS_PROCESS, error, mem};

#[unsafe(no_mangle)]
pub unsafe extern "system" fn VirtualAlloc(mut address: *mut u8, mut size: u64, kind: u32, protection: u32) -> *mut u8 {
    let status = unsafe { NtAllocateVirtualMemory(THIS_PROCESS, &mut address, 0, &mut size, kind, protection) };
    if worked(status) { address } else { null_mut() }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn VirtualFree(mut address: *mut u8, mut size: u64, kind: u32) -> Bool {
    if kind == mem::RELEASE && size != 0 {
        SetLastError(error::INVALID_PARAMETER); // always all of it
        return 0;
    }
    worked(unsafe { NtFreeVirtualMemory(THIS_PROCESS, &mut address, &mut size, kind) }) as Bool
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn VirtualProtect(mut address: *mut u8, mut size: u64, protection: u32, old: *mut u32) -> Bool {
    worked(unsafe { NtProtectVirtualMemory(THIS_PROCESS, &mut address, &mut size, protection, old) }) as Bool
}

/// How much it wrote to `information`, a MEMORY_BASIC_INFORMATION, or 0.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn VirtualQuery(address: *const c_void, information: *mut c_void, length: u64) -> u64 {
    let mut returned = 0;
    let status = unsafe { NtQueryVirtualMemory(THIS_PROCESS, address, 0, information, length, &mut returned) };
    if worked(status) { returned } else { 0 }
}

#[unsafe(no_mangle)]
pub extern "system" fn GetProcessHeap() -> Handle {
    // SAFETY: ntdll fills it in before anything else runs.
    unsafe { (*nt::peb()).process_heap }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn HeapCreate(flags: u32, at_first: u64, most: u64) -> Handle {
    unsafe { RtlCreateHeap(flags, null_mut(), most, at_first, null_mut(), null_mut()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn HeapDestroy(heap: Handle) -> Bool {
    let ended = unsafe { RtlDestroyHeap(heap) }.is_null();
    if !ended {
        SetLastError(error::INVALID_HANDLE);
    }
    ended as Bool
}

/// SYSTEM_INFO.
#[repr(C)]
pub struct SystemInfo {
    processor_architecture: u16,
    reserved: u16,
    page_size: u32,
    lowest_address: u64,
    highest_address: u64,
    processor_mask: u64,
    processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetSystemInfo(information: *mut SystemInfo) {
    let x86_64 = SystemInfo {
        processor_architecture: 9,
        reserved: 0,
        page_size: 0x1000,
        lowest_address: 0x1_0000,
        highest_address: 0x7FFF_FFFE_FFFF,
        processor_mask: every_processor(),
        processors: processors(),
        processor_type: 8664,
        allocation_granularity: 0x1_0000,
        processor_level: 6,
        processor_revision: 0,
    };
    unsafe { information.write(x86_64) };
}

// ------------------------------------------------------------
// Memory for the functions here
// ------------------------------------------------------------

struct ProcessHeap;

#[global_allocator]
static ALLOCATOR: ProcessHeap = ProcessHeap;

// SAFETY: that's what a heap is. Its blocks are at multiples of 16, and
// nothing in here needs more.
unsafe impl core::alloc::GlobalAlloc for ProcessHeap {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        if layout.align() > 16 {
            return core::ptr::null_mut();
        }
        unsafe { RtlAllocateHeap(GetProcessHeap(), 0, layout.size() as u64) }
    }

    unsafe fn dealloc(&self, block: *mut u8, _layout: core::alloc::Layout) {
        unsafe { RtlFreeHeap(GetProcessHeap(), 0, block) };
    }
}
