// ============================================================
// files.rs
// Files by their names: deleting and renaming, what's known about them, and
// what's in a directory.
// ============================================================

use crate::descriptor::{handle_of, narrow};
use crate::errors::{EACCES, EINVAL, ENOENT, ERANGE, set_errno, set_from_last_error};
use crate::kernel32::*;
use crate::memory::malloc;
use core::ffi::{CStr, c_char};
use core::ptr::null_mut;
use nt::Handle;

const READ_ONLY: u32 = 0x01;
const DIRECTORY: u32 = 0x10;
const NORMAL: u32 = 0x80;

/// 0 if it worked, or -1 with errno.
fn result(worked: i32) -> i32 {
    if worked != 0 {
        return 0;
    }
    set_from_last_error();
    -1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn remove(path: *const c_char) -> i32 {
    result(unsafe { DeleteFileA(path) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _unlink(path: *const c_char) -> i32 {
    unsafe { remove(path) }
}

/// Unlike on Unix, it fails if there's a file called `to`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> i32 {
    result(unsafe { MoveFileA(from, to) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _mkdir(path: *const c_char) -> i32 {
    result(unsafe { CreateDirectoryA(path, null_mut()) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _rmdir(path: *const c_char) -> i32 {
    result(unsafe { RemoveDirectoryA(path) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _chdir(path: *const c_char) -> i32 {
    result(unsafe { SetCurrentDirectoryA(path) })
}

/// Whether it's there (0), or can be written to as well (2). What can be
/// read isn't told.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _access(path: *const c_char, mode: i32) -> i32 {
    let attributes = unsafe { GetFileAttributesA(path) };
    if attributes == u32::MAX {
        return result(0);
    }
    if mode & 2 != 0 && attributes & (READ_ONLY | DIRECTORY) == READ_ONLY {
        set_errno(EACCES);
        return -1;
    }
    0
}

/// Only whether it can be written to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _chmod(path: *const c_char, mode: i32) -> i32 {
    const WRITABLE: i32 = 0x80;
    unsafe {
        let attributes = GetFileAttributesA(path);
        if attributes == u32::MAX {
            return result(0);
        }
        let attributes = if mode & WRITABLE != 0 { attributes & !READ_ONLY } else { attributes | READ_ONLY };
        result(SetFileAttributesA(path, attributes))
    }
}

/// Put `text` (without a NUL) in the caller's buffer, or in one from malloc
/// if that's NULL.
unsafe fn give(buffer: *mut c_char, size: i32, get: impl Fn(u32, *mut c_char) -> u32) -> *mut c_char {
    let needed = get(0, null_mut());
    if needed == 0 {
        set_errno(EINVAL);
        return null_mut();
    }
    if buffer.is_null() {
        let size = needed.max(size.max(0) as u32);
        let block = unsafe { malloc(size as usize) }.cast::<c_char>();
        if !block.is_null() {
            get(size, block);
        }
        return block;
    }
    if size <= 0 || needed > size as u32 {
        set_errno(ERANGE);
        return null_mut();
    }
    get(size as u32, buffer);
    buffer
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _getcwd(buffer: *mut c_char, size: i32) -> *mut c_char {
    unsafe { give(buffer, size, |room, buffer| GetCurrentDirectoryA(room, buffer)) }
}

/// The whole path of a file, which doesn't have to be there.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fullpath(buffer: *mut c_char, path: *const c_char, size: usize) -> *mut c_char {
    unsafe {
        if path.is_null() || *path == 0 {
            return _getcwd(buffer, size as i32);
        }
        give(buffer, size.min(i32::MAX as usize) as i32, |room, buffer| GetFullPathNameA(path, room, buffer, null_mut()))
    }
}

// ------------------------------------------------------------
// stat
// ------------------------------------------------------------

/// struct _stat64, or with a size of 32 bits, struct _stat64i32. The rest is
/// at the same places: both numbers end up at a multiple of 8.
#[repr(C)]
#[derive(Default)]
pub struct Stat {
    device: u32,
    inode: u16,
    mode: u16,
    links: i16,
    uid: i16,
    gid: i16,
    represents: u32,
    size: i64,
    accessed: i64,
    modified: i64,
    changed: i64,
}

const _: () = assert!(size_of::<Stat>() == 56);

const IS_DIRECTORY: u16 = 0x4000;
const IS_FILE: u16 = 0x8000;
const IS_DEVICE: u16 = 0x2000;
const IS_PIPE: u16 = 0x1000;

/// In seconds since 1970, from units of 100 ns since 1601.
fn seconds(time: [u32; 2]) -> i64 {
    let time = (time[1] as u64) << 32 | time[0] as u64;
    (time / 10_000_000) as i64 - 11_644_473_600
}

impl Stat {
    fn new(attributes: u32, times: &[[u32; 2]; 3], size: [u32; 2]) -> Stat {
        let kind = if attributes & DIRECTORY != 0 { IS_DIRECTORY | 0o111 } else { IS_FILE };
        let write = if attributes & (READ_ONLY | DIRECTORY) == READ_ONLY { 0 } else { 0o222 };
        Stat {
            mode: kind | 0o444 | write,
            links: 1,
            size: ((size[0] as u64) << 32 | size[1] as u64) as i64,
            changed: seconds(times[0]),
            accessed: seconds(times[1]),
            modified: seconds(times[2]),
            ..Stat::default()
        }
    }
}

/// By its name: whether it's a program goes by that too.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _stat64(path: *const c_char, out: *mut Stat) -> i32 {
    unsafe {
        let mut data = AttributeData::default();
        let name = CStr::from_ptr(path).to_bytes();
        if GetFileAttributesExA(path, 0, &mut data) == 0 {
            set_from_last_error();
            if name.iter().any(|c| b"*?".contains(c)) {
                set_errno(ENOENT);
            }
            return -1;
        }
        let mut stat = Stat::new(data.attributes, &data.times, data.size);
        let ending = &name[name.len().saturating_sub(4)..];
        if [b".exe", b".com", b".bat", b".cmd"].iter().any(|program| ending.eq_ignore_ascii_case(&program[..])) {
            stat.mode |= 0o111;
        }
        stat.device = 2; // the drive: A is 0
        stat.represents = 2;
        out.write(stat);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fstat64(fd: i32, out: *mut Stat) -> i32 {
    let Some(handle) = handle_of(fd) else { return -1 };
    let mut information = ByHandle::default();
    let stat = match GetFileType(handle) {
        1 => {
            // SAFETY: it's where it says.
            if unsafe { GetFileInformationByHandle(handle, &mut information) } == 0 {
                return result(0);
            }
            let stat = Stat::new(information.attributes, &information.times, information.size);
            Stat { links: information.links as i16, ..stat }
        }
        kind => Stat { mode: if kind == 3 { IS_PIPE } else { IS_DEVICE }, links: 1, device: fd as u32, represents: fd as u32, ..Stat::default() },
    };
    // SAFETY: the caller's.
    unsafe { out.write(stat) };
    0
}

/// With a size of 32 bits, the times are still at the same places.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _stat(path: *const c_char, out: *mut ShortStat) -> i32 {
    unsafe { shorten(out, |stat| _stat64(path, stat)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _fstat(fd: i32, out: *mut ShortStat) -> i32 {
    unsafe { shorten(out, |stat| _fstat64(fd, stat)) }
}

#[repr(C)]
pub struct ShortStat {
    first: [u32; 5],
    size: i32,
    times: [i64; 3],
}

unsafe fn shorten(out: *mut ShortStat, get: impl Fn(*mut Stat) -> i32) -> i32 {
    const EOVERFLOW: i32 = 132;
    let mut stat = Stat::default();
    if get(&mut stat) != 0 {
        return -1;
    }
    let Ok(size) = i32::try_from(stat.size) else {
        set_errno(EOVERFLOW);
        return -1;
    };
    // SAFETY: the caller's, and both begin the same way.
    unsafe {
        let first = (&raw const stat).cast::<[u32; 5]>().read();
        out.write(ShortStat { first, size, times: [stat.accessed, stat.modified, stat.changed] });
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _wstat64(path: *const u16, out: *mut Stat) -> i32 {
    unsafe { _stat64(narrow(path).as_ptr().cast(), out) }
}

// ------------------------------------------------------------
// Directories
// ------------------------------------------------------------

/// struct __finddata64_t.
#[repr(C)]
pub struct Found {
    attributes: u32,
    times: [i64; 3],
    size: i64,
    name: [u8; 260],
}

/// struct _finddata64i32_t.
#[repr(C)]
pub struct ShortFound {
    attributes: u32,
    times: [i64; 3],
    size: u32,
    name: [u8; 260],
}

fn found(data: &FindData) -> Found {
    Found {
        attributes: if data.attributes == NORMAL { 0 } else { data.attributes },
        times: data.times.map(seconds),
        size: ((data.size[0] as u64) << 32 | data.size[1] as u64) as i64,
        name: data.name,
    }
}

fn short(found: Found) -> ShortFound {
    ShortFound { attributes: found.attributes, times: found.times, size: found.size as u32, name: found.name }
}

/// What to go on with, or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _findfirst64(path: *const c_char, out: *mut Found) -> isize {
    let mut data = FindData::default();
    // SAFETY: the caller's, as in all of these.
    unsafe {
        let search = FindFirstFileA(path, &mut data);
        if search as isize == -1 {
            set_from_last_error();
        } else {
            out.write(found(&data));
        }
        search as isize
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _findnext64(search: isize, out: *mut Found) -> i32 {
    let mut data = FindData::default();
    unsafe {
        if FindNextFileA(search as Handle, &mut data) == 0 {
            return result(0);
        }
        out.write(found(&data));
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _findfirst64i32(path: *const c_char, out: *mut ShortFound) -> isize {
    let mut whole = core::mem::MaybeUninit::uninit();
    unsafe {
        let search = _findfirst64(path, whole.as_mut_ptr());
        if search != -1 {
            out.write(short(whole.assume_init()));
        }
        search
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _findnext64i32(search: isize, out: *mut ShortFound) -> i32 {
    let mut whole = core::mem::MaybeUninit::uninit();
    unsafe {
        if _findnext64(search, whole.as_mut_ptr()) != 0 {
            return -1;
        }
        out.write(short(whole.assume_init()));
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _findclose(search: isize) -> i32 {
    result(unsafe { FindClose(search as Handle) })
}
