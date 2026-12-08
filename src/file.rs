// ============================================================
// file.rs
// Open files, as a process sees them: what a file descriptor refers to,
// and the operations on it (read, write, seek, list, stat, close). Both
// syscall interfaces use this — Velora's own (src/syscall.rs) and Linux's
// (src/linux.rs) — with the descriptor table itself living in each
// thread's entry in the scheduler (`scheduler::insert_open_file` and
// friends).
//
// A regular file's whole contents are held in memory while it's open:
// read in when it's opened, changed in place by writes, and written back
// to the disk (src/fs.rs) when it's closed, `fsync`ed, or its process
// exits. Simple, and fine for the small files this system deals with; a
// page cache would be the next step up.
//
// Every function here must run with the kernel's page table active (file
// contents live on the kernel heap); callers copy to and from user memory
// themselves, outside these calls.
// ============================================================

use crate::fs;
use crate::scheduler;
use alloc::string::String;
use alloc::vec::Vec;

// errno values (negated when returned to Linux programs).
pub const ENOENT: i64 = 2;
pub const EIO: i64 = 5;
pub const EBADF: i64 = 9;
pub const EEXIST: i64 = 17;
pub const ENOTDIR: i64 = 20;
pub const EISDIR: i64 = 21;
pub const EINVAL: i64 = 22;
pub const EMFILE: i64 = 24;
pub const ENOTEMPTY: i64 = 39;

// open() flags.
pub const O_ACCMODE: u64 = 3;
pub const O_WRONLY: u64 = 1;
pub const O_RDWR: u64 = 2;
pub const O_CREAT: u64 = 0o100;
pub const O_EXCL: u64 = 0o200;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_DIRECTORY: u64 = 0o200000;

pub enum OpenFile {
    File(RegularFile),
    Dir(Directory),
}

pub struct RegularFile {
    /// Absolute path, for writing the contents back. Empty for a file
    /// opened through Velora's own read-only `open`, which never writes.
    path: String,
    data: Vec<u8>,
    offset: usize,
    readable: bool,
    writable: bool,
    append: bool,
    /// Changed since it was read in or last written back.
    dirty: bool,
}

pub struct Directory {
    path: String,
    entries: Vec<fs::DirEntry>,
    /// Index of the next entry `getdents` hands out.
    next: usize,
}

/// What `stat` and friends report.
pub struct Stat {
    pub is_dir: bool,
    pub size: u64,
    /// A stable number per path (FAT has no inode numbers of its own).
    pub inode: u64,
    /// Whether to report it as executable. FAT has no permission bits, so
    /// this goes by name: see `looks_executable`.
    pub executable: bool,
}

/// FAT keeps no permission bits, so a file counts as executable if its
/// name looks like a program's: no extension (`busybox`, `hello`) or
/// `.elf`. Everything else (`.txt` and so on) is plain data.
pub fn looks_executable(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        None => true,
        Some((_, extension)) => extension.eq_ignore_ascii_case("elf"),
    }
}

/// A read-only file over `data`, for Velora's own `open` syscall.
pub fn read_only(data: Vec<u8>) -> OpenFile {
    OpenFile::File(RegularFile {
        path: String::new(),
        data,
        offset: 0,
        readable: true,
        writable: false,
        append: false,
        dirty: false,
    })
}

/// Turn `path` into an absolute path with no `.` or `..` parts, relative
/// to the running process's current directory if it isn't absolute
/// already. Going above the root stays at the root, as on Linux.
pub fn resolve(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let cwd = if path.starts_with('/') { String::new() } else { scheduler::current_cwd() };
    for part in cwd.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    let mut resolved = String::from("/");
    resolved.push_str(&parts.join("/"));
    resolved
}

/// A path's inode number: an FNV-1a hash of its lower-cased absolute path
/// (FAT is case-insensitive), never 0.
fn inode_of(path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.bytes() {
        hash ^= byte.to_ascii_lowercase() as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

/// open(path, flags): returns the new descriptor.
pub fn open(path: &str, flags: u64) -> Result<u64, i64> {
    let path = resolve(path);
    let access = flags & O_ACCMODE;
    let writable = access == O_WRONLY || access == O_RDWR;

    let file = match fs::metadata(&path) {
        Some(meta) if meta.is_dir => {
            if writable {
                return Err(EISDIR);
            }
            let entries = fs::list_dir(&path).ok_or(EIO)?;
            OpenFile::Dir(Directory { path, entries, next: 0 })
        }
        Some(_) if flags & O_DIRECTORY != 0 => return Err(ENOTDIR),
        Some(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return Err(EEXIST),
        Some(_) => {
            let truncate = writable && flags & O_TRUNC != 0;
            let data = if truncate { Vec::new() } else { fs::read_file(&path).ok_or(EIO)? };
            OpenFile::File(RegularFile {
                path,
                data,
                offset: 0,
                readable: access != O_WRONLY,
                writable,
                append: flags & O_APPEND != 0,
                dirty: truncate,
            })
        }
        None if flags & O_CREAT != 0 => {
            // Create it now, so it exists (and shows up in listings) even
            // before the first write-back.
            fs::write_file(&path, &[]).ok_or(ENOENT)?;
            OpenFile::File(RegularFile {
                path,
                data: Vec::new(),
                offset: 0,
                readable: access != O_WRONLY,
                writable,
                append: flags & O_APPEND != 0,
                dirty: false,
            })
        }
        None => return Err(ENOENT),
    };
    scheduler::insert_open_file(file).ok_or(EMFILE)
}

/// read(fd, buf): fills `buf` from the current position.
pub fn read(fd: u64, buf: &mut [u8]) -> Result<usize, i64> {
    scheduler::with_open_file(fd, |file| match file {
        OpenFile::File(f) if f.readable => {
            let start = f.offset.min(f.data.len());
            let count = (f.data.len() - start).min(buf.len());
            buf[..count].copy_from_slice(&f.data[start..start + count]);
            f.offset = start + count;
            Ok(count)
        }
        OpenFile::File(_) => Err(EBADF),
        OpenFile::Dir(_) => Err(EISDIR),
    })
    .unwrap_or(Err(EBADF))
}

/// write(fd, data): writes at the current position (or the end, for a file
/// opened with O_APPEND), growing the file as needed.
pub fn write(fd: u64, data: &[u8]) -> Result<usize, i64> {
    scheduler::with_open_file(fd, |file| match file {
        OpenFile::File(f) if f.writable => {
            if f.append {
                f.offset = f.data.len();
            }
            let end = f.offset + data.len();
            if f.data.len() < end {
                f.data.resize(end, 0); // a gap left by seeking past the end reads as zeros
            }
            f.data[f.offset..end].copy_from_slice(data);
            f.offset = end;
            f.dirty = true;
            Ok(data.len())
        }
        _ => Err(EBADF),
    })
    .unwrap_or(Err(EBADF))
}

/// lseek(fd, offset, whence): SEEK_SET (0), SEEK_CUR (1) or SEEK_END (2).
pub fn lseek(fd: u64, offset: i64, whence: u64) -> Result<u64, i64> {
    scheduler::with_open_file(fd, |file| {
        let (position, length) = match file {
            OpenFile::File(f) => (&mut f.offset, f.data.len()),
            OpenFile::Dir(d) => (&mut d.next, d.entries.len()),
        };
        let base = match whence {
            0 => 0,
            1 => *position as i64,
            2 => length as i64,
            _ => return Err(EINVAL),
        };
        let target = base.checked_add(offset).filter(|t| *t >= 0).ok_or(EINVAL)?;
        *position = target as usize;
        Ok(target as u64)
    })
    .unwrap_or(Err(EBADF))
}

/// One directory entry, as `getdents` hands it out.
pub struct DirEntryOut {
    pub name: String,
    pub is_dir: bool,
    pub inode: u64,
}

/// The next entries of directory `fd`, as many as `fits` accepts (it's
/// called with each candidate and says whether there's room). Returns them
/// and advances past them; an empty result means the end.
pub fn read_dir(fd: u64, mut fits: impl FnMut(&str) -> bool) -> Result<Vec<DirEntryOut>, i64> {
    scheduler::with_open_file(fd, |file| match file {
        OpenFile::Dir(d) => {
            let mut out = Vec::new();
            while let Some(entry) = d.entries.get(d.next) {
                if !fits(&entry.name) {
                    break;
                }
                let mut full = d.path.clone();
                if !full.ends_with('/') {
                    full.push('/');
                }
                full.push_str(&entry.name);
                out.push(DirEntryOut { name: entry.name.clone(), is_dir: entry.is_dir, inode: inode_of(&full) });
                d.next += 1;
            }
            Ok(out)
        }
        OpenFile::File(_) => Err(ENOTDIR),
    })
    .unwrap_or(Err(EBADF))
}

/// stat for an open descriptor.
pub fn fstat(fd: u64) -> Result<Stat, i64> {
    scheduler::with_open_file(fd, |file| match file {
        OpenFile::File(f) => Stat {
            is_dir: false,
            size: f.data.len() as u64,
            inode: inode_of(&f.path),
            executable: looks_executable(&f.path),
        },
        OpenFile::Dir(d) => Stat { is_dir: true, size: 0, inode: inode_of(&d.path), executable: true },
    })
    .ok_or(EBADF)
}

/// stat for a path.
pub fn stat(path: &str) -> Result<Stat, i64> {
    let path = resolve(path);
    let meta = fs::metadata(&path).ok_or(ENOENT)?;
    Ok(Stat { is_dir: meta.is_dir, size: meta.size, inode: inode_of(&path), executable: looks_executable(&path) })
}

/// Write a regular file's contents back to the disk if they've changed.
fn write_back(file: &mut OpenFile) -> Result<(), i64> {
    if let OpenFile::File(f) = file {
        if f.dirty && !f.path.is_empty() {
            fs::write_file(&f.path, &f.data).ok_or(EIO)?;
            f.dirty = false;
        }
    }
    Ok(())
}

/// fsync(fd): write the file back now.
pub fn sync(fd: u64) -> Result<(), i64> {
    // Taken out of the table while it's written back, so the disk work
    // doesn't happen with the scheduler's lock held, then put back.
    let mut file = scheduler::take_open_file(fd).ok_or(EBADF)?;
    let result = write_back(&mut file);
    scheduler::put_open_file(fd, file);
    result
}

/// close(fd): write the file back if it changed, and free the descriptor.
pub fn close(fd: u64) -> Result<(), i64> {
    let mut file = scheduler::take_open_file(fd).ok_or(EBADF)?;
    write_back(&mut file)
}

/// Close every file the running process has open, writing back any that
/// changed, as Linux effectively does at exit (there, the data is already
/// in the page cache). Called on exit and when a process is killed.
pub fn close_all() {
    for mut file in scheduler::take_all_open_files() {
        let _ = write_back(&mut file);
    }
}

/// mkdir(path).
pub fn mkdir(path: &str) -> Result<(), i64> {
    let path = resolve(path);
    if fs::metadata(&path).is_some() {
        return Err(EEXIST);
    }
    fs::create_dir(&path).ok_or(ENOENT)
}

/// unlink(path) (`dir == false`) or rmdir(path) (`dir == true`).
pub fn remove(path: &str, dir: bool) -> Result<(), i64> {
    let path = resolve(path);
    let meta = fs::metadata(&path).ok_or(ENOENT)?;
    match (meta.is_dir, dir) {
        (true, false) => return Err(EISDIR),
        (false, true) => return Err(ENOTDIR),
        _ => {}
    }
    fs::remove(&path).ok_or(if dir { ENOTEMPTY } else { EIO })
}

/// rename(from, to). Replaces an existing file at `to`, as Linux does
/// (FAT itself can't, so it's removed first).
pub fn rename(from: &str, to: &str) -> Result<(), i64> {
    let (from, to) = (resolve(from), resolve(to));
    let source = fs::metadata(&from).ok_or(ENOENT)?;
    if let Some(target) = fs::metadata(&to) {
        if target.is_dir != source.is_dir {
            return Err(if target.is_dir { EISDIR } else { ENOTDIR });
        }
        fs::remove(&to).ok_or(ENOTEMPTY)?;
    }
    fs::rename(&from, &to).ok_or(EIO)
}

/// chdir(path).
pub fn chdir(path: &str) -> Result<(), i64> {
    let path = resolve(path);
    match fs::metadata(&path) {
        Some(meta) if meta.is_dir => {
            scheduler::set_current_cwd(path);
            Ok(())
        }
        Some(_) => Err(ENOTDIR),
        None => Err(ENOENT),
    }
}
