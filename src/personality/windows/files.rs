// ============================================================
// personality/windows/files.rs
// Files by name, for Windows programs: opening them, what's known about
// them, and what's in a directory.
//
// C: is the whole disk. kernel32 has made a path absolute and plain by the
// time it's here: `\??\C:\directory\file`. What's left is that names on
// Windows are the same in capitals or not. On Velora's disk they aren't, so
// the exact name is tried first, and then any that differs only in that.
//
// A read-only file is one that nobody has permission to write to. Unlike on
// Linux, that holds for root as well.
// ============================================================

use super::{threads, Failure, TO_1970, descriptor_of, handle_of, is_self, read, read_u64, stack_argument, status, wide, windows_path, write};
use crate::entry::SyscallFrame;
use crate::error::Error;
use crate::ext2::{S_IFDIR, S_IFREG, Time};
use crate::file::{self, Stat, Target};
use crate::scheduler::{self, with_kernel_page_table};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use crate::descriptor;
use crate::waitable::Kind;
use alloc::string::String;
use alloc::vec::Vec;

/// The longest path, in UTF-16.
const LONGEST: usize = 1024;

const READ_ONLY: u32 = 0x01;
const DIRECTORY: u32 = 0x10;
const ARCHIVE: u32 = 0x20;

/// A path as the program gave it.
pub struct Name {
    bytes: [u8; LONGEST * 2],
    length: usize,
}

impl Name {
    /// As it is, or None if it isn't UTF-16. Under the kernel's page table.
    pub fn text(&self) -> Option<String> {
        let units = self.bytes[..self.length].chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
        char::decode_utf16(units).collect::<Result<_, _>>().ok()
    }
}

/// The UNICODE_STRING at `address`.
pub fn name_at(address: u64) -> Result<Name, Failure> {
    let string: [u8; 16] = read(address)?;
    let length = u16::from_le_bytes([string[0], string[1]]) as usize;
    let buffer = u64::from_le_bytes(string[8..].try_into().unwrap());
    if length % 2 != 0 {
        return Err(Error::InvalidArgument.into());
    }
    if length > LONGEST * 2 {
        return Err(Error::NameTooLong.into());
    }
    if !user_range_ok(buffer, length, false) {
        return Err(Error::BadAddress.into());
    }
    let mut name = Name { bytes: [0; LONGEST * 2], length };
    copy_from_user(buffer, &mut name.bytes[..length]);
    Ok(name)
}

/// The name in the OBJECT_ATTRIBUTES at `address`, and its flags.
fn object_at(address: u64) -> Result<(Name, u32), Failure> {
    let object: [u8; 32] = read(address)?;
    if object[8..16] != [0; 8] {
        return Err(Error::NotSupported.into()); // relative to an open directory
    }
    Ok((name_at(u64::from_le_bytes(object[16..24].try_into().unwrap()))?, u32::from_le_bytes(object[24..28].try_into().unwrap())))
}

/// A path as Velora has it, and what's there.
struct Found {
    path: String,
    stat: Option<Stat>,
}

impl Found {
    fn existing(self) -> Result<(String, Stat), Failure> {
        let stat = self.stat.ok_or(Error::NotFound)?;
        Ok((self.path, stat))
    }
}

/// Velora's path for Windows' `\??\C:\a\b`, or the status that says what's
/// wrong with it.
pub fn velora_path(units: impl IntoIterator<Item = u16>) -> Result<String, u32> {
    let name: String = char::decode_utf16(units).collect::<Result<_, _>>().map_err(|_| status::OBJECT_NAME_INVALID)?;
    let name = name.strip_prefix("\\??\\").ok_or(status::OBJECT_PATH_SYNTAX_BAD)?;
    for (device, path) in [("NUL", "/dev/null"), ("CON", "/dev/tty"), ("CONIN$", "/dev/tty"), ("CONOUT$", "/dev/tty")] {
        if name.eq_ignore_ascii_case(device) {
            return Ok(String::from(path));
        }
    }
    let Some(path) = name.strip_prefix("C:").or(name.strip_prefix("c:")).filter(|path| path.starts_with('\\')) else {
        return Err(status::OBJECT_PATH_NOT_FOUND); // no such drive
    };
    if path.contains(|c| c < ' ' || "<>:\"|?*/".contains(c)) {
        return Err(status::OBJECT_NAME_INVALID);
    }
    Ok(path.replace('\\', "/"))
}

impl Name {
    /// The path, with none of its names looked at.
    fn path(&self) -> Result<String, Failure> {
        let units = self.bytes[..self.length].chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
        velora_path(units).map_err(Failure::Status)
    }

    fn find(&self) -> Result<Found, Failure> {
        let path = self.path()?;
        let found = find(path.trim_end_matches('/'))?;
        // `C:\file\` can't be meant.
        if path.ends_with('/') && found.stat.is_some_and(|stat| stat.kind() != S_IFDIR) {
            return Err(Failure::Status(status::OBJECT_NAME_INVALID));
        }
        Ok(found)
    }
}

/// Find `path`, whatever the capitals. If only its last part isn't there,
/// that's as it was given, to be made.
fn find(path: &str) -> Result<Found, Failure> {
    let no_directory = Failure::Status(status::OBJECT_PATH_NOT_FOUND);
    let whole = |path: &str| file::stat(if path.is_empty() { "/" } else { path }, true);
    let stat = match whole(path) {
        Err(Error::NotFound) => None,
        Err(Error::NotADirectory) => return Err(no_directory),
        stat => Some(stat?),
    };
    if stat.is_some() {
        return Ok(Found { path: String::from(if path.is_empty() { "/" } else { path }), stat });
    }
    let mut found = String::new();
    let mut parts = path.split('/').filter(|part| !part.is_empty()).peekable();
    while let Some(part) = parts.next() {
        let exact = alloc::format!("{found}/{part}");
        if file::stat(&exact, false).is_ok() {
            found = exact;
            continue;
        }
        match file::look_alike(if found.is_empty() { "/" } else { &found }, part) {
            Ok(Some(name)) => {
                found.push('/');
                found.push_str(&name);
            }
            Ok(None) if parts.peek().is_none() => return Ok(Found { path: exact, stat: None }),
            Ok(None) | Err(Error::NotFound | Error::NotADirectory) => return Err(no_directory),
            Err(error) => return Err(error.into()),
        }
    }
    let stat = whole(&found).ok(); // None for a link that leads nowhere
    Ok(Found { path: found, stat })
}

/// The file at `path`, a Velora path, whatever the capitals. For the loader.
pub fn look_for(path: &str) -> Option<String> {
    find(path).ok()?.existing().ok().map(|(path, _)| path)
}

fn is_read_only(stat: &Stat) -> bool {
    stat.kind() == S_IFREG && stat.mode & 0o222 == 0
}

fn attributes(stat: &Stat) -> u32 {
    match stat.kind() {
        S_IFDIR => DIRECTORY,
        _ if is_read_only(stat) => ARCHIVE | READ_ONLY,
        _ => ARCHIVE,
    }
}

/// In units of 100 ns since the start of 1601.
fn file_time(time: Time) -> u64 {
    let units = (time.seconds + TO_1970 as i64) * 10_000_000 + time.nanos as i64 / 100;
    units.max(0) as u64
}

/// The other way round. 0 and -1 are for leaving a time as it is.
fn time_of(units: u64) -> Option<Time> {
    if units == 0 || units as i64 == -1 {
        return None;
    }
    let seconds = (units / 10_000_000) as i64 - TO_1970 as i64;
    Some(Time { seconds, nanos: (units % 10_000_000) as u32 * 100 })
}

/// Made, last read, last written, and last changed in any way. The disk
/// doesn't keep the first, so that's the older of the last two.
fn times(stat: &Stat) -> [u64; 4] {
    let (modified, changed) = (file_time(stat.modified), file_time(stat.changed));
    [modified.min(changed), file_time(stat.accessed), modified, changed]
}

/// An IO_STATUS_BLOCK for something that worked.
fn done(status_block: u64, information: u64) -> Result<(), Failure> {
    let mut block = [0; 16];
    block[8..].copy_from_slice(&information.to_le_bytes());
    Ok(write(status_block, &block)?)
}

fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
    out[at..at + bytes.len()].copy_from_slice(bytes);
}

/// NtCreateFile(&file, access, &object, status_block, &size, attributes,
/// sharing, disposition, options, ...): open a file or directory, or make it.
/// Sharing isn't looked at: everything is shared, as on Linux.
pub fn create(frame: &SyscallFrame) -> Result<(), Failure> {
    // What to do if it's there, and if it isn't.
    const SUPERSEDE: u32 = 0;
    const OPEN: u32 = 1;
    const CREATE: u32 = 2;
    const OPEN_IF: u32 = 3;
    const OVERWRITE: u32 = 4;
    const OVERWRITE_IF: u32 = 5;
    // Options.
    const DIRECTORY_FILE: u32 = 0x01;
    const NON_DIRECTORY_FILE: u32 = 0x40;
    const DELETE_ON_CLOSE: u32 = 0x1000;
    /// In the object's flags: programs this one starts get it too.
    const INHERIT: u32 = 0x02;

    let (out, access, status_block) = (frame.r10, frame.rdx as u32, frame.r9);
    let new_attributes = stack_argument(frame, 1)? as u32;
    let disposition = stack_argument(frame, 3)? as u32;
    let options = stack_argument(frame, 4)? as u32;
    if !user_range_ok(out, 8, true) || !user_range_ok(status_block, 16, true) {
        return Err(Error::BadAddress.into());
    }
    if disposition > OVERWRITE_IF {
        return Err(Error::InvalidArgument.into());
    }
    let (name, object_flags) = object_at(frame.r8)?;

    // GENERIC_ALL, GENERIC_READ, FILE_READ_DATA; and for writing also
    // FILE_WRITE_DATA. FILE_APPEND_DATA without that is for the end only.
    let reads = access & 0x9000_0001 != 0;
    let writes_anywhere = access & 0x5000_0002 != 0;
    let writes = writes_anywhere || access & 0x4 != 0;
    let mut flags = match (reads, writes) {
        (true, true) => file::O_RDWR,
        (false, true) => file::O_WRONLY,
        _ => file::O_RDONLY,
    };
    flags |= file::O_NOCTTY;
    if writes && !writes_anywhere {
        flags |= file::O_APPEND;
    }
    if object_flags & INHERIT == 0 {
        flags |= file::O_CLOEXEC;
    }

    let (handle, information) = with_kernel_page_table(|| {
        let found = name.find()?;
        let denied = Failure::Status(status::ACCESS_DENIED);
        let Some(stat) = found.stat else {
            if matches!(disposition, OPEN | OVERWRITE) {
                return Err(Error::NotFound.into());
            }
            if options & DIRECTORY_FILE != 0 {
                file::mkdir(&found.path, 0o777)?;
                return Ok((file::open_handle(&found.path, flags & file::O_CLOEXEC | file::O_DIRECTORY, 0)?, 2));
            }
            // Windows has no permission to run a file, and Velora does.
            let is_program = found.path.len() > 4 && found.path.as_bytes()[found.path.len() - 4..].eq_ignore_ascii_case(b".exe");
            let mode = if is_program { 0o777 } else { 0o666 } & if new_attributes & READ_ONLY != 0 { !0o222 } else { !0 };
            let handle = file::open_handle(&found.path, flags | file::O_CREAT | file::O_EXCL, mode)?;
            if options & DELETE_ON_CLOSE != 0 {
                file::remove(&found.path, false)?;
            }
            return Ok((handle, 2)); // FILE_CREATED
        };
        if disposition == CREATE {
            return Err(Error::AlreadyExists.into());
        }
        if stat.kind() == S_IFDIR {
            if options & NON_DIRECTORY_FILE != 0 {
                return Err(Error::IsADirectory.into());
            }
            if !matches!(disposition, OPEN | OPEN_IF) {
                return Err(Error::InvalidArgument.into());
            }
            return Ok((file::open_handle(&found.path, flags & file::O_CLOEXEC | file::O_DIRECTORY, 0)?, 1));
        }
        if options & DIRECTORY_FILE != 0 {
            return Err(Failure::Status(status::NOT_A_DIRECTORY));
        }
        let cuts = matches!(disposition, SUPERSEDE | OVERWRITE | OVERWRITE_IF) && stat.kind() == S_IFREG;
        if is_read_only(&stat) && (writes || cuts || options & DELETE_ON_CLOSE != 0) {
            return Err(denied);
        }
        let handle = file::open_handle(&found.path, flags | if cuts && writes { file::O_TRUNC } else { 0 }, 0)?;
        if cuts && !writes {
            file::truncate_path(&found.path, 0)?;
        }
        // It goes at once, and what's open stays: that's how a file nobody
        // can find any more works on Linux.
        if options & DELETE_ON_CLOSE != 0 {
            file::remove(&found.path, false)?;
        }
        Ok((handle, match disposition {
            _ if !cuts => 1, // FILE_OPENED
            SUPERSEDE => 0,
            _ => 3, // FILE_OVERWRITTEN
        }))
    })?;
    let fd = descriptor::finish_open(handle, flags)?;
    write(out, &handle_of(fd).to_le_bytes())?;
    done(status_block, information)
}

/// NtClose(handle).
pub fn close(handle: u64) -> Result<(), Failure> {
    // The process and the thread themselves aren't really open.
    if is_self(handle) || handle == -2i64 as u64 {
        return Ok(());
    }
    let fd = descriptor_of(handle).ok_or(Error::NotOpen)?;
    with_kernel_page_table(|| {
        let thread = scheduler::fd_get(fd).and_then(|open| file::waitable_of(&open)).is_some_and(|object| object.kind == Kind::Thread);
        file::close(fd)?;
        if thread {
            threads::clear_up();
        }
        Ok(())
    })
}

/// NtDuplicateObject(process, handle, process, &new, access, flags, options):
/// another handle for the same open file.
pub fn duplicate(frame: &SyscallFrame) -> Result<(), Failure> {
    const CLOSE_SOURCE: u32 = 0x1;
    const INHERIT: u32 = 0x2;
    let flags = stack_argument(frame, 1)? as u32;
    let options = stack_argument(frame, 2)? as u32;
    if !is_self(frame.r10) || !is_self(frame.r8) {
        return Err(Error::NotSupported.into());
    }
    if !user_range_ok(frame.r9, 8, true) {
        return Err(Error::BadAddress.into());
    }
    let new = with_kernel_page_table(|| {
        let this_thread = threads::this_thread(frame.rdx);
        let options = if this_thread.is_some() { 0 } else { options };
        let fd = descriptor_of(frame.rdx).ok_or(Error::NotOpen)?;
        let handle = this_thread.or_else(|| scheduler::fd_get(fd)).ok_or(Error::NotOpen)?;
        let new = scheduler::fd_install(handle, flags & INHERIT == 0, 0).ok_or(Error::TooManyOpen)?;
        if options & CLOSE_SOURCE != 0 {
            file::close(fd)?;
        }
        Ok::<_, Error>(new)
    })?;
    Ok(write(frame.r9, &handle_of(new).to_le_bytes())?)
}

/// NtFlushBuffersFile(file, status_block): on to the disk with it.
pub fn flush(handle: u64, status_block: u64) -> Result<(), Failure> {
    let fd = descriptor_of(handle).ok_or(Error::NotOpen)?;
    match with_kernel_page_table(|| file::sync(fd)) {
        Err(Error::InvalidArgument) => {} // a pipe or the console, which have nothing to write
        result => result?,
    }
    done(status_block, 0)
}

// Classes of information about an open file.
const BASIC: u32 = 4;
const STANDARD: u32 = 5;
const INTERNAL: u32 = 6;
const POSITION: u32 = 14;
const END_OF_FILE: u32 = 20;

/// NtQueryInformationFile(file, status_block, buffer, length, class).
pub fn query(frame: &SyscallFrame) -> Result<(), Failure> {
    let (status_block, buffer, length) = (frame.rdx, frame.r8, frame.r9 as u32 as usize);
    let class = stack_argument(frame, 0)? as u32;
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let mut out = [0; 40];
    let size = with_kernel_page_table(|| {
        let stat = file::fstat(fd)?;
        let on_disk = matches!(stat.kind(), S_IFREG | S_IFDIR);
        Ok::<_, Failure>(match class {
            BASIC => {
                for (i, time) in times(&stat).iter().enumerate() {
                    put(&mut out, i * 8, &time.to_le_bytes());
                }
                put(&mut out, 32, &attributes(&stat).to_le_bytes());
                40
            }
            STANDARD if on_disk => {
                put(&mut out, 0, &(stat.sectors * 512).to_le_bytes());
                put(&mut out, 8, &size_of(&stat).to_le_bytes());
                put(&mut out, 16, &(stat.links as u32).to_le_bytes());
                out[21] = (stat.kind() == S_IFDIR) as u8;
                24
            }
            INTERNAL => {
                put(&mut out, 0, &stat.inode.to_le_bytes());
                8
            }
            POSITION => {
                put(&mut out, 0, &file::lseek(fd, 0, 1)?.to_le_bytes());
                8
            }
            STANDARD => return Err(Error::NoPosition.into()),
            _ => return Err(Failure::Status(status::INVALID_INFO_CLASS)),
        })
    })?;
    if length < size {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    write(buffer, &out[..size])?;
    done(status_block, size as u64)
}

/// A directory has no size on Windows.
fn size_of(stat: &Stat) -> u64 {
    if stat.kind() == S_IFDIR { 0 } else { stat.size }
}

/// NtSetInformationFile(file, status_block, buffer, length, class).
pub fn set(frame: &SyscallFrame) -> Result<(), Failure> {
    let (status_block, buffer, length) = (frame.rdx, frame.r8, frame.r9 as u32);
    let class = stack_argument(frame, 0)? as u32;
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let size = match class {
        BASIC => 40,
        POSITION | END_OF_FILE => 8,
        _ => return Err(Failure::Status(status::INVALID_INFO_CLASS)),
    };
    if length < size {
        return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
    }
    if class == BASIC {
        let basic: [u8; 40] = read(buffer)?;
        let time = |at: usize| time_of(u64::from_le_bytes(basic[at..at + 8].try_into().unwrap()));
        let attributes = u32::from_le_bytes(basic[32..36].try_into().unwrap());
        with_kernel_page_table(|| set_basic(Target::Descriptor(fd), file::fstat(fd)?, time(8), time(16), attributes))?;
    } else {
        let value = read_u64(buffer)?;
        if (value as i64) < 0 {
            return Err(Error::InvalidArgument.into());
        }
        with_kernel_page_table(|| {
            if class == POSITION {
                return file::lseek(fd, value as i64, 0).map(drop);
            }
            if file::get_flags(fd)? & file::O_ACCMODE == file::O_RDONLY {
                return Err(Error::AccessDenied);
            }
            file::truncate(fd, value)
        })?;
    }
    done(status_block, 0)
}

/// Set when `target` was last used and written to, if given, and its
/// attributes unless they're 0. Of those only "read-only" is kept.
fn set_basic(target: Target, stat: Stat, accessed: Option<Time>, modified: Option<Time>, attributes: u32) -> Result<(), Error> {
    if accessed.is_some() || modified.is_some() {
        file::set_times(target, accessed, modified, false)?;
    }
    let read_only = attributes & READ_ONLY != 0;
    if attributes != 0 && stat.kind() == S_IFREG && read_only != is_read_only(&stat) {
        let mode = stat.mode as u64 & 0o7777;
        // Whoever may read it may write to it, as far as the umask goes.
        let write = (mode >> 1 & 0o222 & !(scheduler::current_umask() as u64)) | 0o200;
        file::set_mode(target, if read_only { mode & !0o222 } else { mode | write })?;
    }
    Ok(())
}

/// NtQueryFullAttributesFile(&object, &information): about a file by its
/// name.
pub fn query_name(object: u64, out: u64) -> Result<(), Failure> {
    let (name, _) = object_at(object)?;
    let stat = with_kernel_page_table(|| Ok::<_, Failure>(name.find()?.existing()?.1))?;
    let mut information = [0; 56];
    for (i, time) in times(&stat).iter().enumerate() {
        put(&mut information, i * 8, &time.to_le_bytes());
    }
    put(&mut information, 32, &(stat.sectors * 512).to_le_bytes());
    put(&mut information, 40, &size_of(&stat).to_le_bytes());
    put(&mut information, 48, &attributes(&stat).to_le_bytes());
    Ok(write(out, &information)?)
}

/// NtQueryDirectoryFile(directory, event, apc, apc_context, status_block,
/// buffer, length, class, single, &mask, restart): the next files in a
/// directory, as many as fit, as FILE_DIRECTORY_INFORMATION. The mask is
/// kernel32's to apply.
pub fn query_directory(frame: &SyscallFrame) -> Result<(), Failure> {
    /// Up to the name.
    const HEAD: usize = 64;
    let status_block = stack_argument(frame, 0)?;
    let buffer = stack_argument(frame, 1)?;
    let length = stack_argument(frame, 2)? as u32 as usize;
    let class = stack_argument(frame, 3)? as u32;
    let mask = stack_argument(frame, 5)?;
    let mut restart = stack_argument(frame, 6)? as u8 != 0;
    if class != 1 || mask != 0 {
        return Err(Error::NotSupported.into());
    }
    let mut out = [0; 4096];
    let capacity = length.min(out.len());
    if !user_range_ok(buffer, capacity, true) || !user_range_ok(status_block, 16, true) {
        return Err(Error::BadAddress.into());
    }
    let fd = descriptor_of(frame.r10).ok_or(Error::NotOpen)?;
    let mut more = || with_kernel_page_table(|| {
        let directory = file::directory_path(fd)?;
        if restart {
            file::lseek(fd, 0, 0)?;
            restart = false;
        }
        let room = |name: &str| (HEAD + name.encode_utf16().count() * 2).next_multiple_of(8);
        let mut planned = 0;
        let mut too_small = false;
        let entries = file::read_dir(fd, |name| {
            let fits = planned + room(name) <= capacity;
            too_small |= !fits && planned == 0;
            planned += if fits { room(name) } else { 0 };
            fits
        })?;
        if too_small {
            return Err(Failure::Status(status::INFO_LENGTH_MISMATCH));
        }
        let (mut at, mut last) = (0, None);
        for entry in entries {
            let name = entry.entry.name;
            // The top of a disk isn't in anything.
            if directory == "/" && (name == "." || name == "..") {
                continue;
            }
            let path = alloc::format!("{}/{name}", directory.trim_end_matches('/'));
            // A link that leads nowhere is shown as itself. What has gone
            // since isn't shown.
            let Ok(stat) = file::stat(&path, true).or_else(|_| file::stat(&path, false)) else { continue };
            if let Some(last) = last {
                put(&mut out, last, &((at - last) as u32).to_le_bytes());
            }
            let record = &mut out[at..];
            for (i, time) in times(&stat).iter().enumerate() {
                put(record, 8 + i * 8, &time.to_le_bytes());
            }
            put(record, 40, &size_of(&stat).to_le_bytes());
            put(record, 48, &(stat.sectors * 512).to_le_bytes());
            put(record, 56, &attributes(&stat).to_le_bytes());
            let units = wide(name.as_bytes());
            put(record, 60, &(units.len() as u32 * 2).to_le_bytes());
            for (i, unit) in units.iter().enumerate() {
                put(record, HEAD + i * 2, &unit.to_le_bytes());
            }
            last = Some(at);
            at += room(&name);
        }
        // Nothing worth showing, but there may be more after it: None.
        Ok((at > 0 || planned == 0).then_some(at))
    });
    let used = loop {
        if let Some(used) = more()? {
            break used;
        }
    };
    if used == 0 {
        return Err(Failure::Status(status::NO_MORE_FILES));
    }
    copy_to_user(buffer, &out[..used]);
    done(status_block, used as u64)
}

/// NtVeloraName(what, &object, &new_name): what's done to a file by its name.
/// (Windows opens it first, and then says it of what it opened.)
pub fn change_name(what: u32, object: u64, new_name: u64) -> Result<(), Failure> {
    const DELETE: u32 = 0;
    const DELETE_DIRECTORY: u32 = 1;
    const RENAME: u32 = 2;
    const REPLACE: u32 = 3;
    const ENTER: u32 = 4;
    let (name, _) = object_at(object)?;
    if matches!(what, RENAME | REPLACE) {
        let to = name_at(new_name)?;
        return with_kernel_page_table(|| rename(&name, &to, what == REPLACE));
    }
    with_kernel_page_table(|| {
        let (path, stat) = name.find()?.existing()?;
        let is_directory = stat.kind() == S_IFDIR;
        Ok(match what {
            DELETE if is_directory || is_read_only(&stat) => return Err(Error::AccessDenied.into()),
            DELETE => file::remove(&path, false)?,
            DELETE_DIRECTORY | ENTER if !is_directory => return Err(Failure::Status(status::NOT_A_DIRECTORY)),
            DELETE_DIRECTORY => file::remove(&path, true)?,
            ENTER => file::chdir(&path)?,
            _ => return Err(Error::InvalidArgument.into()),
        })
    })
}

fn rename(from: &Name, to: &Name, replace: bool) -> Result<(), Failure> {
    let (from, stat) = from.find()?.existing()?;
    let given = to.path()?;
    let mut target = to.find()?;
    if target.path == from {
        // The same file: its name in other capitals.
        let (_, name) = given.trim_end_matches('/').rsplit_once('/').ok_or(Error::InvalidArgument)?;
        let (directory, _) = from.rsplit_once('/').ok_or(Error::InvalidArgument)?;
        target.path = alloc::format!("{directory}/{name}");
        return if target.path == from { Ok(()) } else { Ok(file::rename(&from, &target.path, file::RENAME_NOREPLACE)?) };
    }
    if let Some(existing) = target.stat {
        if !replace {
            return Err(Error::AlreadyExists.into());
        }
        if existing.kind() == S_IFDIR || stat.kind() == S_IFDIR || is_read_only(&existing) {
            return Err(Error::AccessDenied.into());
        }
    }
    Ok(file::rename(&from, &target.path, if replace { 0 } else { file::RENAME_NOREPLACE })?)
}

/// The current directory as a Windows program has it, with a backslash at
/// the end.
pub fn current_directory() -> Vec<u16> {
    let directory = crate::fs::as_seen(&scheduler::current_cwd()).unwrap_or(String::from("/"));
    let mut path = windows_path(directory.as_bytes());
    if path.last() != Some(&(b'\\' as u16)) {
        path.push(b'\\' as u16);
    }
    path
}

#[test_case]
fn turns_file_times_there_and_back() {
    let time = Time { seconds: 1_766_534_400, nanos: 123_456_700 };
    assert_eq!(file_time(time), 134_110_080_001_234_567);
    assert!(time_of(file_time(time)).is_some_and(|back| back.seconds == time.seconds && back.nanos == time.nanos));
    assert!(time_of(0).is_none() && time_of(u64::MAX).is_none());
}
