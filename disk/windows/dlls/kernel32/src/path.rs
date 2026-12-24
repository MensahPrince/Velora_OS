// ============================================================
// path.rs
// Paths. A program can give one in many ways: `C:\a\b`, `C:/a/b`, `b`,
// `..\b`, `\a\b`. Here each becomes a whole one, `C:\a\b`, going by
// what the text says and not by what's on the disk.
//
// There's one drive, C:, which is Velora's whole disk.
//
// Functions whose names end in W take UTF-16, and those in A bytes. The
// bytes are UTF-8 on Velora.
// ============================================================

use crate::ntdll::*;
use crate::sync::Lock;
use crate::{Bool, SetLastError, worked};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::CStr;
use core::ptr::{null, null_mut};
use nt::{Handle, ObjectAttributes, Status, UnicodeString, error};

const BACKSLASH: u16 = b'\\' as u16;
const DOT: u16 = b'.' as u16;

pub fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// The caller's string, without its NUL. Empty if it's NULL.
pub unsafe fn wide(text: *const u16) -> Vec<u16> {
    if text.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller's, and it ends in a NUL.
    unsafe {
        let length = (0..).position(|i| *text.add(i) == 0).unwrap_or(0);
        core::slice::from_raw_parts(text, length).to_vec()
    }
}

/// The same from bytes.
pub unsafe fn narrow(text: *const u8) -> Vec<u16> {
    if text.is_null() {
        return Vec::new();
    }
    // SAFETY: as above.
    units(&String::from_utf8_lossy(unsafe { CStr::from_ptr(text.cast()) }.to_bytes()))
}

/// Put a text and its NUL in the caller's buffer. How long it is, or if it
/// doesn't fit, how much room it needs.
unsafe fn give<T: Copy + Default>(text: &[T], buffer: *mut T, room: u32) -> u32 {
    if room as usize <= text.len() || buffer.is_null() {
        return text.len() as u32 + 1;
    }
    // SAFETY: there's room, as the caller says.
    unsafe {
        buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
        buffer.add(text.len()).write(T::default());
    }
    text.len() as u32
}

fn bytes(text: &[u16]) -> Vec<u8> {
    String::from_utf16_lossy(text).into_bytes()
}

/// The current directory is every thread's.
static CURRENT: Lock = Lock::new();

fn current() -> Vec<u16> {
    // SAFETY: the kernel made it, or SetCurrentDirectoryW, which has to wait.
    CURRENT.with(|| unsafe {
        let directory = &(*nt::parameters()).current_directory;
        core::slice::from_raw_parts(directory.buffer, directory.length as usize / 2).to_vec()
    })
}

/// NUL and the console are files that are in every directory, so to say.
fn device(path: &[u16]) -> Option<Vec<u16>> {
    let text = String::from_utf16_lossy(path);
    let name = text.trim_end_matches([' ', ':']);
    ["NUL", "CON", "CONIN$", "CONOUT$"]
        .iter()
        .find(|device| name.eq_ignore_ascii_case(device))
        .map(|device| [units("\\\\.\\"), units(device)].concat())
}

fn starts_with(path: &[u16], start: &str) -> bool {
    start.encode_utf16().enumerate().all(|(i, unit)| path.get(i) == Some(&unit))
}

/// `path`, whole. None if it's empty.
pub fn full(path: &[u16]) -> Option<Vec<u16>> {
    if path.is_empty() {
        return None;
    }
    if starts_with(path, "\\\\?\\") {
        return Some(path.to_vec()); // to be taken as it is
    }
    if let Some(device) = device(path) {
        return Some(device);
    }
    let path: Vec<u16> = path.iter().map(|&unit| if unit == b'/' as u16 { BACKSLASH } else { unit }).collect();
    if starts_with(&path, "\\\\") {
        return Some(path); // `\\.\device`, or another computer's
    }
    let has_drive = path.get(1) == Some(&(b':' as u16));
    let drive = if has_drive { path[0] } else { b'C' as u16 };
    let rest = if has_drive { &path[2..] } else { &path[..] };
    let mut whole = Vec::from([drive, b':' as u16, BACKSLASH]);
    // From the current directory, if that's on the same drive.
    let from = match rest.first() == Some(&BACKSLASH) || drive | 0x20 != b'c' as u16 {
        true => Vec::new(),
        false => current()[3..].to_vec(),
    };
    let mut names: Vec<&[u16]> = Vec::new();
    for name in from.split(|&unit| unit == BACKSLASH).chain(rest.split(|&unit| unit == BACKSLASH)) {
        if name == [DOT, DOT] {
            names.pop();
        } else if !name.is_empty() && name != [DOT] {
            names.push(name);
        }
    }
    let last = names.len();
    for (i, name) in names.into_iter().enumerate() {
        // Dots and spaces at the end don't count.
        let end = name.iter().rposition(|&unit| unit != DOT && unit != b' ' as u16).map_or(0, |at| at + 1);
        let name = match name.split_last() {
            _ if i + 1 == last && path.last() != Some(&BACKSLASH) => &name[..end],
            Some((&DOT, before)) => before,
            _ => name,
        };
        if name.is_empty() {
            continue;
        }
        if whole.last() != Some(&BACKSLASH) {
            whole.push(BACKSLASH);
        }
        whole.extend_from_slice(name);
    }
    if path.last() == Some(&BACKSLASH) && whole.last() != Some(&BACKSLASH) {
        whole.push(BACKSLASH);
    }
    Some(whole)
}

/// A path as the kernel takes it: `\??\C:\a\b`. It holds on to what the
/// OBJECT_ATTRIBUTES point to.
pub struct Object {
    pub attributes: ObjectAttributes,
    name: Box<UnicodeString>,
    _text: Vec<u16>,
}

impl Object {
    /// None, with the last error, if the path is empty or too long.
    pub fn new(path: &[u16]) -> Option<Object> {
        let Some(whole) = full(path) else {
            SetLastError(error::PATH_NOT_FOUND);
            return None;
        };
        let device = starts_with(&whole, "\\\\.\\") || starts_with(&whole, "\\\\?\\");
        let mut text = units("\\??\\");
        text.extend_from_slice(if device { &whole[4..] } else { &whole });
        let Ok(length) = u16::try_from(text.len() * 2) else {
            worked(Status::NAME_TOO_LONG);
            return None;
        };
        let name = Box::new(UnicodeString { length, maximum_length: length, buffer: text.as_mut_ptr() });
        let attributes = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root: null_mut(),
            name: &*name,
            attributes: 0x40, // OBJ_CASE_INSENSITIVE
            security: null(),
            quality: null(),
        };
        Some(Object { attributes, name, _text: text })
    }

    pub fn name(&self) -> *const UnicodeString {
        &*self.name
    }
}

// What NtVeloraName does.
const DELETE: u32 = 0;
const DELETE_DIRECTORY: u32 = 1;
const RENAME: u32 = 2;
const REPLACE: u32 = 3;
const ENTER: u32 = 4;

fn change(what: u32, path: &[u16]) -> Bool {
    let Some(object) = Object::new(path) else { return 0 };
    // SAFETY: `object` is where its attributes say until the end.
    worked(unsafe { NtVeloraName(what, &object.attributes, null()) }) as Bool
}

/// Make a function twice: the one that takes UTF-16, and the one that takes
/// bytes. `$path` is a path as a list of units in both.
macro_rules! both {
    ($(#[$about:meta])* $wide:ident, $narrow:ident ($($path:ident),+ $(; $($argument:ident: $kind:ty),*)?) -> $result:ty $body:block) => {
        $(#[$about])*
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $wide($($path: *const u16,)+ $($($argument: $kind),*)?) -> $result {
            // SAFETY: the caller's strings.
            $(let $path = &unsafe { $crate::path::wide($path) }[..];)+
            $body
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $narrow($($path: *const u8,)+ $($($argument: $kind),*)?) -> $result {
            // SAFETY: the caller's strings.
            $(let $path = &unsafe { $crate::path::narrow($path) }[..];)+
            $body
        }
    };
}
pub(crate) use both;

pub fn delete(path: &[u16]) -> Bool {
    change(DELETE, path)
}

both!(DeleteFileW, DeleteFileA(path) -> Bool { delete(path) });
both!(RemoveDirectoryW, RemoveDirectoryA(path) -> Bool { change(DELETE_DIRECTORY, path) });

both!(MoveFileW, MoveFileA(from, to) -> Bool { rename(from, to, 0) });
both!(MoveFileExW, MoveFileExA(from, to; flags: u32) -> Bool { rename(from, to, flags) });

fn rename(from: &[u16], to: &[u16], flags: u32) -> Bool {
    const REPLACE_EXISTING: u32 = 0x1;
    const DELAY_UNTIL_REBOOT: u32 = 0x4;
    if flags & DELAY_UNTIL_REBOOT != 0 {
        SetLastError(error::NOT_SUPPORTED);
        return 0;
    }
    let (Some(from), Some(to)) = (Object::new(from), Object::new(to)) else { return 0 };
    let what = if flags & REPLACE_EXISTING != 0 { REPLACE } else { RENAME };
    // SAFETY: as in `change`.
    worked(unsafe { NtVeloraName(what, &from.attributes, to.name()) }) as Bool
}

both!(SetCurrentDirectoryW, SetCurrentDirectoryA(path) -> Bool {
    let Some(mut whole) = full(path) else {
        SetLastError(error::PATH_NOT_FOUND);
        return 0;
    };
    let Some(object) = Object::new(path) else { return 0 };
    if starts_with(&whole, "\\\\?\\") {
        whole.drain(..4);
    }
    if whole.last() != Some(&BACKSLASH) {
        whole.push(BACKSLASH);
    }
    let length = whole.len() as u16 * 2;
    // SAFETY: `object` is where its attributes say, and the kernel made the
    // parameters.
    CURRENT.with(|| unsafe {
        if !worked(NtVeloraName(ENTER, &object.attributes, null())) {
            return 0;
        }
        // The one before stays where it is: the kernel's isn't from the heap.
        let buffer = Box::leak(whole.into_boxed_slice()).as_mut_ptr();
        (*nt::parameters()).current_directory = UnicodeString { length, maximum_length: length, buffer };
        1
    })
});

/// Without the backslash at the end, unless it's the top.
fn current_shown() -> Vec<u16> {
    let mut directory = current();
    if directory.len() > 3 {
        directory.pop();
    }
    directory
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetCurrentDirectoryW(room: u32, buffer: *mut u16) -> u32 {
    // SAFETY: the caller's buffer.
    unsafe { give(&current_shown(), buffer, room) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetCurrentDirectoryA(room: u32, buffer: *mut u8) -> u32 {
    // SAFETY: the caller's buffer.
    unsafe { give(&bytes(&current_shown()), buffer, room) }
}

/// `name` gets where in the buffer the last part is, or NULL if there's none.
unsafe fn give_full<T: Copy + Default + PartialEq>(whole: &[T], backslash: T, room: u32, buffer: *mut T, name: *mut *mut T) -> u32 {
    // SAFETY: the caller's buffers.
    unsafe {
        let length = give(whole, buffer, room);
        if !name.is_null() && length < room {
            let at = whole.iter().rposition(|&unit| unit == backslash).map_or(0, |at| at + 1);
            *name = if at < whole.len() { buffer.add(at) } else { null_mut() };
        }
        length
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFullPathNameW(path: *const u16, room: u32, buffer: *mut u16, name: *mut *mut u16) -> u32 {
    // SAFETY: the caller's.
    unsafe {
        match full(&wide(path)) {
            Some(whole) => give_full(&whole, BACKSLASH, room, buffer, name),
            None => 0,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetFullPathNameA(path: *const u8, room: u32, buffer: *mut u8, name: *mut *mut u8) -> u32 {
    // SAFETY: the caller's.
    unsafe {
        match full(&narrow(path)) {
            Some(whole) => give_full(&bytes(&whole), b'\\', room, buffer, name),
            None => 0,
        }
    }
}

/// The directory for temporary files: what TMP or TEMP says, or C:\tmp.
fn temporary() -> Vec<u16> {
    let named = ["TMP=", "TEMP="].iter().find_map(|name| {
        // SAFETY: the kernel made the environment, with an empty string at
        // the end.
        let mut at = unsafe { (*nt::parameters()).environment } as *const u16;
        loop {
            let variable = unsafe { wide(at) };
            if variable.is_empty() {
                return None;
            }
            if starts_with(&variable, name) {
                return full(&variable[name.len()..]);
            }
            at = unsafe { at.add(variable.len() + 1) };
        }
    });
    let mut path = named.unwrap_or_else(|| units("C:\\tmp"));
    if path.last() != Some(&BACKSLASH) {
        path.push(BACKSLASH);
    }
    path
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetTempPathW(room: u32, buffer: *mut u16) -> u32 {
    // SAFETY: the caller's buffer.
    unsafe { give(&temporary(), buffer, room) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn GetTempPathA(room: u32, buffer: *mut u8) -> u32 {
    // SAFETY: the caller's buffer.
    unsafe { give(&bytes(&temporary()), buffer, room) }
}

pub fn close(handle: Handle) {
    // SAFETY: it's ours, and isn't used after this.
    unsafe { NtClose(handle) };
}
