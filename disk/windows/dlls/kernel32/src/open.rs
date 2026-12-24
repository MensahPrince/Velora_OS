// ============================================================
// open.rs
// Opening files, and what's known about them.
// ============================================================

use crate::ntdll::*;
use crate::path::{Object, both, close};
use crate::{Bool, INVALID_HANDLE_VALUE, SetLastError, file, worked};
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr::{null, null_mut};
use nt::{Handle, IoStatus, Status, error};

pub const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const READ_ATTRIBUTES: u32 = 0x80;
const WRITE_ATTRIBUTES: u32 = 0x100;
const SYNCHRONIZE: u32 = 0x10_0000;

// What NtCreateFile does.
const NT_OPEN: u32 = 1;
const NT_CREATE: u32 = 2;
const DIRECTORY_FILE: u32 = 0x01;
const NON_DIRECTORY_FILE: u32 = 0x40;
const DELETE_ON_CLOSE: u32 = 0x1000;

const READ_ONLY: u32 = 0x01;

/// SECURITY_ATTRIBUTES.
#[repr(C)]
pub struct Security {
    length: u32,
    descriptor: *const c_void,
    inherit: Bool,
}

impl Security {
    /// Whether programs that this one starts get the handle too. NULL is for no.
    ///
    /// SAFETY: the caller's.
    pub unsafe fn inherits(security: *const Security) -> bool {
        unsafe { security.as_ref() }.is_some_and(|security| security.inherit != 0)
    }
}

/// The new handle, and what had to be done for it: 1 opened, 2 made, 3
/// emptied.
fn create(path: &[u16], access: u32, attributes: u32, disposition: u32, options: u32, inherit: bool) -> Option<(Handle, u64)> {
    let mut object = Object::new(path)?;
    if inherit {
        object.attributes.attributes |= 0x2;
    }
    let mut handle = null_mut();
    let mut done = IoStatus { status: 0, information: 0 };
    let sharing = 7;
    // SAFETY: everything is where it says until the end.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &object.attributes,
            &mut done,
            null(),
            attributes,
            sharing,
            disposition,
            options,
            null(),
            0,
        )
    };
    worked(status).then_some((handle, done.information))
}

/// A directory, to list it.
pub fn open_directory(path: &[u16]) -> Option<Handle> {
    create(path, GENERIC_READ, 0, NT_OPEN, DIRECTORY_FILE, false).map(|(handle, _)| handle)
}

both!(
    /// `_template`'s extended attributes, which Velora has none of, would go to a
    /// new file.
    CreateFileW, CreateFileA(path; access: u32, _sharing: u32, security: *const Security, creation: u32, flags: u32, _template: Handle) -> Handle {
        const FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const CREATE_ALWAYS: u32 = 2;
        const OPEN_ALWAYS: u32 = 4;
        const TRUNCATE_EXISTING: u32 = 5;
        // CREATE_NEW, CREATE_ALWAYS, OPEN_EXISTING, OPEN_ALWAYS and
        // TRUNCATE_EXISTING, as the kernel has them.
        let disposition = match creation {
            1..=5 => [NT_CREATE, 5, NT_OPEN, 3, 4][creation as usize - 1],
            _ => 0,
        };
        if disposition == 0 || creation == TRUNCATE_EXISTING && access & (GENERIC_WRITE | 0x1000_0000) == 0 {
            SetLastError(error::INVALID_PARAMETER);
            return INVALID_HANDLE_VALUE;
        }
        // Only a program that says it can handle one gets a directory.
        let mut options = if flags & FLAG_BACKUP_SEMANTICS != 0 { 0 } else { NON_DIRECTORY_FILE };
        if flags & FLAG_DELETE_ON_CLOSE != 0 {
            options |= DELETE_ON_CLOSE;
        }
        // SAFETY: the caller's.
        let inherit = unsafe { security.as_ref() }.is_some_and(|security| security.inherit != 0);
        let Some((handle, done)) = create(path, access, flags & 0xFFFF, disposition, options, inherit) else {
            if crate::GetLastError() == error::ALREADY_EXISTS {
                SetLastError(error::FILE_EXISTS);
            }
            return INVALID_HANDLE_VALUE;
        };
        // It worked, but these two also say if there was one already.
        if matches!(creation, CREATE_ALWAYS | OPEN_ALWAYS) {
            SetLastError(if done == 2 { 0 } else { error::ALREADY_EXISTS });
        }
        handle
    }
);

both!(CreateDirectoryW, CreateDirectoryA(path; _security: *const Security) -> Bool {
    match create(path, GENERIC_READ, 0, NT_CREATE, DIRECTORY_FILE, false) {
        Some((handle, _)) => {
            close(handle);
            1
        }
        None => 0,
    }
});

#[unsafe(no_mangle)]
pub extern "system" fn CloseHandle(handle: Handle) -> Bool {
    // SAFETY: the kernel checks it.
    worked(unsafe { NtClose(handle) }) as Bool
}

/// Only within this process.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DuplicateHandle(
    from: Handle,
    handle: Handle,
    to: Handle,
    new: *mut Handle,
    access: u32,
    inherit: Bool,
    options: u32,
) -> Bool {
    let attributes = if inherit != 0 { 2 } else { 0 };
    // SAFETY: the kernel checks where it writes.
    worked(unsafe { NtDuplicateObject(from, handle, to, new, access, attributes, options) }) as Bool
}

/// Whether programs that this one starts get the handle too.
const FLAG_INHERIT: u32 = 1;
/// Whether it's kept from being closed.
const FLAG_PROTECT: u32 = 2;
/// OBJECT_HANDLE_FLAG_INFORMATION: a byte for each.
const HANDLE_FLAGS: u32 = 4;

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetHandleInformation(handle: Handle, flags: *mut u32) -> Bool {
    let mut has = [0u8; 2];
    // SAFETY: that's how large they are, and `flags` is the caller's.
    unsafe {
        if !worked(NtQueryObject(handle, HANDLE_FLAGS, has.as_mut_ptr().cast(), 2, null_mut())) {
            return 0;
        }
        *flags = has[0] as u32 * FLAG_INHERIT | has[1] as u32 * FLAG_PROTECT;
    }
    1
}

/// Only those in `which` change.
#[unsafe(no_mangle)]
pub extern "system" fn SetHandleInformation(handle: Handle, which: u32, flags: u32) -> Bool {
    let mut now = 0;
    // SAFETY: `now` is where it says.
    if unsafe { GetHandleInformation(handle, &mut now) } == 0 {
        return 0;
    }
    let new = now & !which | flags & which;
    let new = [(new & FLAG_INHERIT != 0) as u8, (new & FLAG_PROTECT != 0) as u8];
    // SAFETY: that's how large they are.
    worked(unsafe { NtSetInformationObject(handle, HANDLE_FLAGS, new.as_ptr().cast(), 2) }) as Bool
}

// ------------------------------------------------------------
// Open files
// ------------------------------------------------------------

/// FILE_BASIC_INFORMATION: when it was made, last read, last written to and
/// last changed.
#[repr(C)]
#[derive(Default)]
struct Basic {
    times: [u64; 4],
    attributes: u32,
    unused: u32,
}

/// FILE_STANDARD_INFORMATION.
#[repr(C)]
#[derive(Default)]
struct Standard {
    allocated: u64,
    size: u64,
    links: u32,
    being_deleted: u8,
    is_directory: u8,
    unused: u16,
}

const BASIC: u32 = 4;
const STANDARD: u32 = 5;
const INTERNAL: u32 = 6;
const POSITION: u32 = 14;
const END_OF_FILE: u32 = 20;

fn query<T: Default>(file: Handle, what: u32) -> Option<T> {
    let mut information = T::default();
    let mut done = IoStatus { status: 0, information: 0 };
    let length = size_of::<T>() as u32;
    // SAFETY: both are as large as that.
    let status = unsafe { NtQueryInformationFile(file, &mut done, (&raw mut information).cast(), length, what) };
    worked(status).then_some(information)
}

fn set<T>(file: Handle, what: u32, information: &T) -> Bool {
    let mut done = IoStatus { status: 0, information: 0 };
    let length = size_of::<T>() as u32;
    // SAFETY: as above.
    worked(unsafe { NtSetInformationFile(file, &mut done, (&raw const *information).cast(), length, what) }) as Bool
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFileSizeEx(file: Handle, size: *mut u64) -> Bool {
    let Some(standard) = query::<Standard>(file, STANDARD) else { return 0 };
    // SAFETY: the caller's.
    unsafe { *size = standard.size };
    1
}

/// The lower half; the upper goes to `high`, if that isn't NULL. 0xFFFFFFFF
/// can be an error or part of a size: the last error tells.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFileSize(file: Handle, high: *mut u32) -> u32 {
    let Some(standard) = query::<Standard>(file, STANDARD) else { return u32::MAX };
    if !high.is_null() {
        // SAFETY: the caller's.
        unsafe { *high = (standard.size >> 32) as u32 };
    }
    if standard.size as u32 == u32::MAX {
        SetLastError(0);
    }
    standard.size as u32
}

/// From the start, from here or from the end.
fn seek(file: Handle, distance: i64, from: u32) -> Option<u64> {
    let base = match from {
        0 => 0,
        1 => query::<u64>(file, POSITION)?,
        2 => query::<Standard>(file, STANDARD)?.size,
        _ => {
            SetLastError(error::INVALID_PARAMETER);
            return None;
        }
    };
    let Some(position) = (base as i64).checked_add(distance).filter(|&position| position >= 0) else {
        SetLastError(error::NEGATIVE_SEEK);
        return None;
    };
    (set(file, POSITION, &position) != 0).then_some(position as u64)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn SetFilePointerEx(file: Handle, distance: i64, new: *mut u64, from: u32) -> Bool {
    let Some(position) = seek(file, distance, from) else { return 0 };
    if !new.is_null() {
        // SAFETY: the caller's.
        unsafe { *new = position };
    }
    1
}

/// As with GetFileSize, 0xFFFFFFFF can be either.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn SetFilePointer(file: Handle, distance: i32, high: *mut i32, from: u32) -> u32 {
    // SAFETY: the caller's.
    let high = unsafe { high.as_mut() };
    let distance = match &high {
        Some(high) => (**high as i64) << 32 | distance as u32 as i64,
        None => distance as i64,
    };
    let Some(position) = seek(file, distance, from) else { return u32::MAX };
    match high {
        Some(high) => *high = (position >> 32) as i32,
        None if position > u32::MAX as u64 => {
            SetLastError(error::INVALID_PARAMETER);
            return u32::MAX;
        }
        None => {}
    }
    if position as u32 == u32::MAX {
        SetLastError(0);
    }
    position as u32
}

/// The file ends where its position is.
#[unsafe(no_mangle)]
pub extern "system" fn SetEndOfFile(file: Handle) -> Bool {
    query::<u64>(file, POSITION).map_or(0, |position| set(file, END_OF_FILE, &position))
}

#[unsafe(no_mangle)]
pub extern "system" fn FlushFileBuffers(file: Handle) -> Bool {
    let mut done = IoStatus { status: 0, information: 0 };
    // SAFETY: `done` is where it says.
    worked(unsafe { NtFlushBuffersFile(file, &mut done) }) as Bool
}

/// When it was made, last read and last written to. Each may be NULL.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFileTime(file: Handle, made: *mut u64, read: *mut u64, written: *mut u64) -> Bool {
    let Some(basic) = query::<Basic>(file, BASIC) else { return 0 };
    for (out, time) in [made, read, written].into_iter().zip(basic.times) {
        if !out.is_null() {
            // SAFETY: the caller's. A FILETIME is at a multiple of 4.
            unsafe { out.write_unaligned(time) };
        }
    }
    1
}

/// Velora's disk doesn't keep when a file was made, so that changes nothing.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn SetFileTime(file: Handle, _made: *const u64, read: *const u64, written: *const u64) -> Bool {
    // SAFETY: as above.
    let time = |time: *const u64| if time.is_null() { 0 } else { unsafe { time.read_unaligned() } };
    set(file, BASIC, &Basic { times: [0, time(read), time(written), 0], ..Basic::default() })
}

/// BY_HANDLE_FILE_INFORMATION. Its times and 64-bit numbers are in halves.
#[repr(C)]
pub struct ByHandle {
    attributes: u32,
    times: [[u32; 2]; 3],
    volume: u32,
    size: [u32; 2],
    links: u32,
    index: [u32; 2],
}

/// The upper half first, as sizes are.
fn high_first(value: u64) -> [u32; 2] {
    [(value >> 32) as u32, value as u32]
}

/// The lower half first, as times are.
fn low_first(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFileInformationByHandle(file: Handle, out: *mut ByHandle) -> Bool {
    let (Some(basic), Some(standard)) = (query::<Basic>(file, BASIC), query::<Standard>(file, STANDARD)) else { return 0 };
    let Some(index) = query::<u64>(file, INTERNAL) else { return 0 };
    let information = ByHandle {
        attributes: basic.attributes,
        times: [0, 1, 2].map(|i| low_first(basic.times[i])),
        volume: 1, // there's only one
        size: high_first(standard.size),
        links: standard.links,
        index: high_first(index),
    };
    // SAFETY: the caller's.
    unsafe { out.write(information) };
    1
}

// ------------------------------------------------------------
// By name
// ------------------------------------------------------------

/// FILE_NETWORK_OPEN_INFORMATION.
#[repr(C)]
#[derive(Default)]
struct Full {
    times: [u64; 4],
    allocated: u64,
    size: u64,
    attributes: u32,
    unused: u32,
}

fn query_name(path: &[u16]) -> Option<Full> {
    let object = Object::new(path)?;
    let mut information = Full::default();
    // SAFETY: both are where they say.
    let status = unsafe { NtQueryFullAttributesFile(&object.attributes, (&raw mut information).cast()) };
    worked(status).then_some(information)
}

both!(
    /// FILE_ATTRIBUTE_DIRECTORY and the like, or 0xFFFFFFFF if it isn't there.
    GetFileAttributesW, GetFileAttributesA(path) -> u32 {
        query_name(path).map_or(u32::MAX, |information| information.attributes)
    }
);

/// WIN32_FILE_ATTRIBUTE_DATA.
#[repr(C)]
pub struct AttributeData {
    attributes: u32,
    times: [[u32; 2]; 3],
    size: [u32; 2],
}

both!(GetFileAttributesExW, GetFileAttributesExA(path; level: u32, out: *mut AttributeData) -> Bool {
    if level != 0 {
        SetLastError(error::INVALID_PARAMETER);
        return 0;
    }
    let Some(information) = query_name(path) else { return 0 };
    let data = AttributeData {
        attributes: information.attributes,
        times: [0, 1, 2].map(|i| low_first(information.times[i])),
        size: high_first(information.size),
    };
    // SAFETY: the caller's.
    unsafe { out.write(data) };
    1
});

fn set_attributes(path: &[u16], attributes: u32) -> Bool {
    let Some((file, _)) = create(path, READ_ATTRIBUTES | WRITE_ATTRIBUTES, 0, NT_OPEN, 0, false) else { return 0 };
    // 0 would leave them as they are; FILE_ATTRIBUTE_NORMAL says the same.
    let attributes = if attributes == 0 { 0x80 } else { attributes };
    let set = set(file, BASIC, &Basic { attributes, ..Basic::default() });
    close(file);
    set
}

both!(
    /// Of these only FILE_ATTRIBUTE_READONLY is kept.
    SetFileAttributesW, SetFileAttributesA(path; attributes: u32) -> Bool { set_attributes(path, attributes) }
);

both!(
    /// What's in it, when it was written, and whether it's read-only.
    CopyFileW, CopyFileA(from, to; fail_if_there: Bool) -> Bool {
        const OVERWRITE_IF: u32 = 5;
        let Some((source, _)) = create(from, GENERIC_READ, 0, NT_OPEN, NON_DIRECTORY_FILE, false) else { return 0 };
        let disposition = if fail_if_there != 0 { NT_CREATE } else { OVERWRITE_IF };
        // Emptying a file that's copied to itself would lose it.
        let same = |other: Handle| query::<u64>(source, INTERNAL) == query::<u64>(other, INTERNAL);
        if let Some((target, _)) = create(to, READ_ATTRIBUTES, 0, NT_OPEN, NON_DIRECTORY_FILE, false) {
            let itself = same(target);
            close(target);
            if itself && fail_if_there == 0 {
                close(source);
                worked(Status::SHARING_VIOLATION);
                return 0;
            }
        }
        let Some((target, _)) = create(to, GENERIC_WRITE, 0, disposition, NON_DIRECTORY_FILE, false) else {
            if crate::GetLastError() == error::ALREADY_EXISTS {
                SetLastError(error::FILE_EXISTS);
            }
            close(source);
            return 0;
        };
        let copied = copy(source, target);
        if copied && let Some(basic) = query::<Basic>(source, BASIC) {
            set(target, BASIC, &Basic { times: [0, 0, basic.times[2], 0], attributes: basic.attributes & READ_ONLY, unused: 0 });
        }
        close(source);
        close(target);
        if !copied {
            let why = crate::GetLastError();
            crate::path::delete(to);
            SetLastError(why);
        }
        copied as Bool
    }
);

fn copy(from: Handle, to: Handle) -> bool {
    let mut buffer = Vec::from([0u8; 65536]);
    loop {
        // SAFETY: the buffer is as long as that.
        unsafe {
            let length = match file::read(from, buffer.as_mut_ptr(), buffer.len() as u32) {
                Ok(0) => return true,
                Ok(length) => length,
                Err(status) => return worked(status),
            };
            if file::WriteFile(to, buffer.as_ptr(), length, null_mut(), null_mut()) == 0 {
                return false;
            }
        }
    }
}
