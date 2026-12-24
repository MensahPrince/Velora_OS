// ============================================================
// directory.rs
// What's in a directory: FindFirstFile and the like.
// ============================================================

use crate::ntdll::*;
use crate::path::{close, full, narrow, units, wide};
use crate::{Bool, INVALID_HANDLE_VALUE, SetLastError, open, worked};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{null, null_mut};
use nt::{Handle, IoStatus, error};

/// What a "find handle" points at.
struct Search {
    directory: Handle,
    mask: Vec<char>,
    /// FILE_DIRECTORY_INFORMATIONs, one after the other.
    batch: Box<[u64; 512]>,
    /// Where the next is in there, in bytes, or None if there's to be a new
    /// batch.
    at: Option<usize>,
}

/// One of the files.
struct Entry {
    attributes: u32,
    times: [u64; 3],
    size: u64,
    name: Vec<u16>,
}

fn capital(c: char) -> char {
    let mut capitals = c.to_uppercase();
    match (capitals.next(), capitals.next()) {
        (Some(capital), None) => capital,
        _ => c,
    }
}

/// `*` is any characters, and `?` one, or none at the end of the name or just
/// before a dot.
fn matches(mask: &[char], name: &[char]) -> bool {
    // Where to go back to: the last `*`, and how much it has taken.
    let (mut m, mut n, mut star) = (0, 0, None);
    loop {
        match mask.get(m) {
            Some('*') => {
                star = Some((m, n));
                m += 1;
                continue;
            }
            Some('?') if n == name.len() || name[n] == '.' && mask.get(m + 1).is_none_or(|&c| c == '.' || c == '?') => {
                m += 1;
                continue;
            }
            Some('?') => {
                (m, n) = (m + 1, n + 1);
                continue;
            }
            Some(&c) if name.get(n) == Some(&c) => {
                (m, n) = (m + 1, n + 1);
                continue;
            }
            None if n == name.len() => return true,
            _ => {}
        }
        let Some((at, taken)) = star.filter(|&(_, taken)| taken < name.len()) else { return false };
        star = Some((at, taken + 1));
        (m, n) = (at + 1, taken + 1);
    }
}

impl Search {
    /// None at the end, or if something went wrong: that's the last error.
    fn next(&mut self) -> Option<Entry> {
        const HEAD: usize = 64;
        loop {
            let Some(at) = self.at else {
                let mut done = IoStatus { status: 0, information: 0 };
                let length = size_of_val(&*self.batch) as u32;
                // SAFETY: the batch is as long as that.
                let status = unsafe {
                    NtQueryDirectoryFile(
                        self.directory,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        &mut done,
                        self.batch.as_mut_ptr().cast(),
                        length,
                        1,
                        0,
                        null(),
                        0,
                    )
                };
                if !worked(status) {
                    return None;
                }
                self.at = Some(0);
                continue;
            };
            // SAFETY: the kernel put whole entries there, each at a multiple
            // of 8, and says where the next is.
            let (entry, next) = unsafe {
                let entry = self.batch.as_ptr().cast::<u8>().add(at);
                let number = |offset: usize| entry.add(offset).cast::<u64>().read();
                let half = |offset: usize| entry.add(offset).cast::<u32>().read();
                let name = core::slice::from_raw_parts(entry.add(HEAD).cast::<u16>(), half(60) as usize / 2);
                let times = [number(8), number(16), number(24)];
                (Entry { attributes: half(56), times, size: number(40), name: name.to_vec() }, half(0) as usize)
            };
            self.at = (next != 0).then_some(at + next);
            let name: Vec<char> = String::from_utf16_lossy(&entry.name).chars().map(capital).collect();
            if matches(&self.mask, &name) {
                return Some(entry);
            }
        }
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        close(self.directory);
    }
}

/// WIN32_FIND_DATA, whose names are in UTF-16 or bytes.
#[repr(C)]
pub struct FindData<T> {
    attributes: u32,
    times: [[u32; 2]; 3],
    size: [u32; 2],
    reserved: [u32; 2],
    name: [T; 260],
    /// The short name that files had for DOS. Velora's have none.
    short_name: [T; 14],
}

impl<T: Copy + Default> FindData<T> {
    unsafe fn give(out: *mut FindData<T>, entry: &Entry, name: &[T]) {
        let mut data = FindData {
            attributes: entry.attributes,
            times: entry.times.map(|time| [time as u32, (time >> 32) as u32]),
            size: [(entry.size >> 32) as u32, entry.size as u32],
            reserved: [0; 2],
            name: [T::default(); 260],
            short_name: [T::default(); 14],
        };
        // Names are at most 255 bytes on Velora's disk.
        let length = name.len().min(259);
        data.name[..length].copy_from_slice(&name[..length]);
        // SAFETY: the caller's.
        unsafe { out.write(data) };
    }
}

fn start(path: &[u16]) -> Option<(Box<Search>, Entry)> {
    let whole = full(path).filter(|whole| whole.last() != Some(&(b'\\' as u16)));
    let Some((directory, mask)) = whole.as_ref().and_then(|whole| {
        let at = whole.iter().rposition(|&unit| unit == b'\\' as u16)?;
        Some((&whole[..=at], &whole[at + 1..]))
    }) else {
        SetLastError(error::FILE_NOT_FOUND);
        return None;
    };
    // `*.*` is every file, though not every name has a dot.
    let mask = if *mask == units("*.*")[..] { Vec::from(['*']) } else { String::from_utf16_lossy(mask).chars().map(capital).collect() };
    let directory = open::open_directory(directory).or_else(|| {
        if crate::GetLastError() == error::FILE_NOT_FOUND {
            SetLastError(error::PATH_NOT_FOUND);
        }
        None
    })?;
    let mut search = Box::new(Search { directory, mask, batch: Box::new([0; 512]), at: None });
    match search.next() {
        Some(entry) => Some((search, entry)),
        None => {
            drop(search);
            SetLastError(error::FILE_NOT_FOUND);
            None
        }
    }
}

/// SAFETY: `search` has to be from FindFirstFile, and still open.
unsafe fn go_on(search: Handle) -> Option<Entry> {
    if search.is_null() || search == INVALID_HANDLE_VALUE {
        SetLastError(error::INVALID_HANDLE);
        return None;
    }
    unsafe { (*search.cast::<Search>()).next() }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FindFirstFileW(path: *const u16, out: *mut FindData<u16>) -> Handle {
    // SAFETY: the caller's string and buffer.
    unsafe {
        let Some((search, entry)) = start(&wide(path)) else { return INVALID_HANDLE_VALUE };
        FindData::give(out, &entry, &entry.name);
        Box::into_raw(search).cast()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FindFirstFileA(path: *const u8, out: *mut FindData<u8>) -> Handle {
    // SAFETY: the caller's string and buffer.
    unsafe {
        let Some((search, entry)) = start(&narrow(path)) else { return INVALID_HANDLE_VALUE };
        FindData::give(out, &entry, String::from_utf16_lossy(&entry.name).as_bytes());
        Box::into_raw(search).cast()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FindNextFileW(search: Handle, out: *mut FindData<u16>) -> Bool {
    // SAFETY: the caller's.
    unsafe {
        let Some(entry) = go_on(search) else { return 0 };
        FindData::give(out, &entry, &entry.name);
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FindNextFileA(search: Handle, out: *mut FindData<u8>) -> Bool {
    // SAFETY: the caller's.
    unsafe {
        let Some(entry) = go_on(search) else { return 0 };
        FindData::give(out, &entry, String::from_utf16_lossy(&entry.name).as_bytes());
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FindClose(search: Handle) -> Bool {
    if search.is_null() || search == INVALID_HANDLE_VALUE {
        SetLastError(error::INVALID_HANDLE);
        return 0;
    }
    // SAFETY: the caller's, from FindFirstFile, and not used after this.
    drop(unsafe { Box::from_raw(search.cast::<Search>()) });
    1
}
