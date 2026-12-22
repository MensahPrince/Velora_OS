// ============================================================
// file.rs
// Open files, as a process sees them: what a file descriptor refers to,
// and the operations on it (read, write, seek, list, stat, close). Both
// syscall interfaces use this — Velora's own (src/syscall.rs) and Linux's
// (src/linux.rs).
//
// As on Linux there are two layers. A *descriptor* is a small number in a
// process's own table (kept in its scheduler entry: `scheduler::fd_get`
// and friends). It refers to an *open file description* (`Description`
// here): the open thing itself, with its position and flags. `dup`,
// `dup2` and `fork` make more descriptors for the same description, so
// they share one position: a shell's child writing to its inherited stdout
// moves the same offset the shell sees. A description goes away when the
// last descriptor for it is closed, which for a pipe end is what tells the
// other side "no more data" (or "nobody's reading").
//
// A regular file on the disk is read and written through the page cache
// (src/cache.rs), which every description of the same file shares, so a
// write through one descriptor is seen at once through any other. Changes
// reach the disk when the file is fsync'ed or a descriptor for it closes.
// /proc files and Velora's own read-only opens hold their contents in
// memory instead.
//
// Every function here must run with the kernel's page table active (all
// of this lives on the kernel heap); callers copy to and from user memory
// themselves, outside these calls. Nothing here blocks: an operation that
// would have to wait (reading an empty pipe, or the keyboard before
// anything's typed) returns `WOULD_BLOCK`, and the caller waits, outside
// the kernel's page table, and tries again.
// ============================================================

use crate::cache;
use crate::fs;
use crate::procfs;
use crate::scheduler;
use crate::tty;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

// errno values (negated when returned to Linux programs).
pub const ENOENT: i64 = 2;
pub const EIO: i64 = 5;
pub const ENXIO: i64 = 6;
pub const EACCES: i64 = 13;
pub const EBADF: i64 = 9;
pub const EBUSY: i64 = 16;
pub const ENOMEM: i64 = 12;
pub const EAGAIN: i64 = 11;
pub const EEXIST: i64 = 17;
pub const ENODEV: i64 = 19;
pub const ENOTDIR: i64 = 20;
pub const EISDIR: i64 = 21;
pub const EINVAL: i64 = 22;
pub const EMFILE: i64 = 24;
pub const ESPIPE: i64 = 29;
pub const EPIPE: i64 = 32;
pub const ENOTEMPTY: i64 = 39;
pub const EFBIG: i64 = 27;
pub const ENOTTY: i64 = 25;

/// Not an errno: "nothing yet, wait and retry". Callers turn it into
/// waiting, or into EAGAIN for a non-blocking descriptor.
pub const WOULD_BLOCK: i64 = -1;

// open() flags.
pub const O_ACCMODE: u64 = 3;
pub const O_RDONLY: u64 = 0;
pub const O_WRONLY: u64 = 1;
pub const O_RDWR: u64 = 2;
pub const O_CREAT: u64 = 0o100;
pub const O_EXCL: u64 = 0o200;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_NONBLOCK: u64 = 0o4000;
pub const O_DIRECTORY: u64 = 0o200000;
pub const O_CLOEXEC: u64 = 0o2000000;

/// An open file description: one open file, directory, pipe end or the
/// console, shared by every descriptor that refers to it.
pub struct Description {
    object: Mutex<Object>,
    /// The flags `fcntl(F_GETFL)` reports: access mode, O_APPEND,
    /// O_NONBLOCK. Only O_APPEND and O_NONBLOCK can change (F_SETFL).
    flags: Mutex<u64>,
}

pub type Handle = Arc<Description>;

enum Object {
    Console,
    File(RegularFile),
    Dir(Directory),
    PipeRead(PipeEnd),
    PipeWrite(PipeEnd),
    /// An epoll instance (src/epoll.rs). Boxed so its address, the
    /// channel its waiters sleep on, stays put.
    Epoll(alloc::boxed::Box<crate::epoll::Epoll>),
    /// An eventfd: a 64-bit counter. Boxed for the same reason.
    EventFd(alloc::boxed::Box<EventFd>),
    /// A Unix-domain socket (src/socket.rs).
    Socket(Arc<crate::socket::Core>),
    /// An IPv4 socket (src/net/inet.rs).
    Inet(Arc<crate::net::inet::SockFile>),
}

/// An eventfd's state, as Linux's `eventfd_ctx`.
struct EventFd {
    count: u64,
    /// EFD_SEMAPHORE: a read takes 1, not the whole count.
    semaphore: bool,
    events: EventCounts,
}

impl EventFd {
    fn channel(&self) -> scheduler::Channel {
        self as *const EventFd as scheduler::Channel
    }
}

/// How many times something has become readable or writable: what
/// edge-triggered epoll compares to tell a new event from an old one (see
/// `PollStatus`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct EventCounts {
    /// Data (or end of file) arrived: Linux's wakeups with EPOLLIN.
    pub input: u64,
    /// Room appeared: Linux's wakeups with EPOLLOUT.
    pub output: u64,
}

struct RegularFile {
    /// Absolute path, for `stat`'s inode number and executable bit. Empty
    /// for a file opened through Velora's own read-only `open`.
    path: String,
    contents: Contents,
    offset: usize,
    readable: bool,
    writable: bool,
}

/// Where a regular file's bytes are.
enum Contents {
    /// A file on the disk, through the page cache.
    Cached(Arc<cache::Inode>),
    /// Made in memory when opened: a /proc file, or a file opened through
    /// Velora's own read-only `open`.
    Memory(Vec<u8>),
    /// /dev/null: reads see end-of-file, writes vanish.
    Null,
    /// /dev/zero: reads fill the buffer with zeros, writes vanish.
    Zero,
    /// /dev/random (`blocking`) or /dev/urandom: reads are random bytes
    /// (src/random.rs), writes are mixed into the generator. They differ
    /// only in `poll`: Velora's generator is ready from the start, so
    /// /dev/random never waits.
    Random { blocking: bool },
}

/// Device numbers (`st_rdev`) of the memory devices, as Linux numbers
/// them: major 1, and the minor for each.
const DEV_NULL: u64 = makedev(1, 3);
const DEV_ZERO: u64 = makedev(1, 5);
const DEV_RANDOM: u64 = makedev(1, 8);
const DEV_URANDOM: u64 = makedev(1, 9);

/// A device number from its major and minor, as glibc's and musl's
/// `makedev` make one.
pub const fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xfffff000) << 32) | ((major & 0xfff) << 8) | ((minor & 0xffffff00) << 12) | (minor & 0xff)
}

/// The device a memory-device path names: its contents and number.
fn memory_device(path: &str) -> Option<(Contents, u64)> {
    Some(match path {
        "/dev/null" => (Contents::Null, DEV_NULL),
        "/dev/zero" => (Contents::Zero, DEV_ZERO),
        "/dev/random" => (Contents::Random { blocking: true }, DEV_RANDOM),
        "/dev/urandom" => (Contents::Random { blocking: false }, DEV_URANDOM),
        _ => return None,
    })
}

impl Contents {
    /// Its device number, if it's a device.
    fn device(&self) -> Option<u64> {
        match self {
            Contents::Null => Some(DEV_NULL),
            Contents::Zero => Some(DEV_ZERO),
            Contents::Random { blocking: true } => Some(DEV_RANDOM),
            Contents::Random { blocking: false } => Some(DEV_URANDOM),
            Contents::Cached(_) | Contents::Memory(_) => None,
        }
    }
}

impl Drop for RegularFile {
    /// The description is gone (its last descriptor closed, or its process
    /// exited): changes reach the disk now.
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl RegularFile {
    fn flush(&self) -> Result<(), i64> {
        match &self.contents {
            Contents::Cached(inode) if self.writable => inode.flush(),
            _ => Ok(()),
        }
    }

    fn size(&self) -> usize {
        match &self.contents {
            Contents::Cached(inode) => inode.size() as usize,
            Contents::Memory(data) => data.len(),
            Contents::Null | Contents::Zero | Contents::Random { .. } => 0,
        }
    }
}

struct Directory {
    path: String,
    entries: Vec<fs::DirEntry>,
    /// Index of the next entry `getdents` hands out.
    next: usize,
}

/// A pipe's buffer, shared by its two ends.
struct Pipe {
    buffer: Mutex<PipeBuffer>,
}

/// How many bytes a pipe holds: 16 pages, Linux's default
/// (`PIPE_DEF_BUFFERS`). F_GETPIPE_SZ reports it.
pub const PIPE_CAPACITY: usize = 16 * 4096;

/// Writes of up to this many bytes go into a pipe whole, never mixed with
/// another writer's (POSIX's PIPE_BUF, 4096 on Linux).
pub const PIPE_BUF: usize = 4096;

struct PipeBuffer {
    /// The bytes in the pipe, oldest first. It grows as they arrive, up to
    /// PIPE_CAPACITY, and gives its memory back once drained, so an idle
    /// pipe holds little, as Linux allocates a pipe's pages as needed.
    bytes: alloc::collections::VecDeque<u8>,
    /// How many read ends and write ends are still open.
    readers: usize,
    writers: usize,
    events: EventCounts,
}

/// One end of a pipe. Dropping it (when its description goes) counts it
/// as closed.
struct PipeEnd {
    pipe: Arc<Pipe>,
    reader: bool,
}

impl PipeEnd {
    /// What a process waiting on this pipe (either end) sleeps on.
    fn channel(&self) -> scheduler::Channel {
        Arc::as_ptr(&self.pipe) as scheduler::Channel
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        {
            let mut buffer = self.pipe.buffer.lock();
            if self.reader {
                buffer.readers -= 1;
            } else {
                buffer.writers -= 1;
            }
            // Linux wakes both sides on a close, with every event.
            buffer.events.input += 1;
            buffer.events.output += 1;
        }
        // A reader waiting for data now sees end of file, or a writer
        // waiting for room sees EPIPE.
        scheduler::wake(self.channel());
    }
}

/// What `stat` and friends report.
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    /// A stable number per path (FAT has no inode numbers of its own).
    pub inode: u64,
    /// Whether to report it as executable. FAT has no permission bits, so
    /// this goes by name: see `looks_executable`.
    pub executable: bool,
    /// When it last changed, in seconds since 1970; 0 if that isn't kept.
    pub modified: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Console,
    Pipe,
    /// An epoll instance or an eventfd: Linux's "anonymous inode", with
    /// no file type in its mode.
    Anonymous,
    /// A socket, or the file a socket is bound to.
    Socket,
    /// A character device other than the terminal (/dev/null, /dev/zero,
    /// /dev/random, /dev/urandom), and its device number.
    Device(u64),
}

/// FAT keeps no permission bits, so a file counts as executable if its
/// name looks like a program's: no extension (`busybox`, `hello`), `.elf`,
/// `.sh` or `.script` (udhcpc's `default.script`), or a shared object's (`libvt.so`, `ld-musl-x86_64.so.1`),
/// which Linux installs executable too. Everything else (`.txt` and so on)
/// is plain data. `execve` goes by it, as Linux goes by the mode.
pub fn looks_executable(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let shared_object = name.ends_with(".so") || name.contains(".so.");
    match name.rsplit_once('.') {
        None => true,
        Some((_, extension)) => {
            shared_object || ["elf", "sh", "script"].iter().any(|known| extension.eq_ignore_ascii_case(known))
        }
    }
}

fn new_handle(object: Object, flags: u64) -> Handle {
    Arc::new(Description { object: Mutex::new(object), flags: Mutex::new(flags) })
}

/// A description for the console, open for reading and writing: what a
/// new process gets as descriptors 0, 1 and 2.
pub fn console() -> Handle {
    new_handle(Object::Console, O_RDWR)
}

/// A new pipe: (read end, write end).
pub fn pipe(flags: u64) -> (Handle, Handle) {
    let pipe = Arc::new(Pipe {
        buffer: Mutex::new(PipeBuffer {
            bytes: alloc::collections::VecDeque::new(),
            readers: 1,
            writers: 1,
            events: EventCounts::default(),
        }),
    });
    let status = flags & O_NONBLOCK;
    (
        new_handle(Object::PipeRead(PipeEnd { pipe: pipe.clone(), reader: true }), O_RDONLY | status),
        new_handle(Object::PipeWrite(PipeEnd { pipe, reader: false }), O_WRONLY | status),
    )
}

/// A new epoll instance (`epoll_create1`), open for reading and writing as
/// on Linux, though neither works on it.
pub fn epoll() -> Handle {
    new_handle(Object::Epoll(alloc::boxed::Box::new(crate::epoll::Epoll::new())), O_RDWR)
}

/// A new eventfd holding `count`, with O_NONBLOCK from `flags` and
/// EFD_SEMAPHORE if `semaphore`.
pub fn eventfd(count: u64, flags: u64, semaphore: bool) -> Handle {
    let state = EventFd { count, semaphore, events: EventCounts::default() };
    new_handle(Object::EventFd(alloc::boxed::Box::new(state)), O_RDWR | (flags & O_NONBLOCK))
}

/// A description for a socket, open for reading and writing, with
/// O_NONBLOCK from `flags`.
pub fn socket(core: Arc<crate::socket::Core>, flags: u64) -> Handle {
    new_handle(Object::Socket(core), O_RDWR | (flags & O_NONBLOCK))
}

/// A description for an IPv4 socket, open for reading and writing.
pub fn inet_socket(sock: Arc<crate::net::inet::Sock>, flags: u64) -> Handle {
    new_handle(Object::Inet(Arc::new(crate::net::inet::SockFile::new(sock))), O_RDWR | (flags & O_NONBLOCK))
}

/// Whether `fd` is a Unix-domain socket.
pub fn is_unix_socket(fd: u64) -> bool {
    handle(fd).is_ok_and(|handle| matches!(&*handle.object.lock(), Object::Socket(_)))
}

/// The IPv4 (or packet) socket `fd` refers to, if it is one.
pub fn inet_of(fd: u64) -> Option<Arc<crate::net::inet::SockFile>> {
    let handle = handle(fd).ok()?;
    let object = handle.object.lock();
    match &*object {
        Object::Inet(sock) => Some(sock.clone()),
        _ => None,
    }
}

/// The socket descriptor `fd` refers to: EBADF if it isn't open, ENOTSOCK
/// if it isn't a socket.
pub fn socket_of(fd: u64) -> Result<Arc<crate::socket::Core>, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Socket(core) => Ok(core.clone()),
        _ => Err(88), // ENOTSOCK
    }
}

/// The canonical path (each part's 8.3 name) of what's at `path`, as the
/// page cache keys files: FAT names ignore case.
pub fn canonical(path: &str) -> Option<String> {
    fs::metadata(&resolve(path)).map(|meta| meta.canonical)
}

/// Run `f` on the epoll instance `handle` is, under its lock. `None` if
/// it isn't one.
pub fn with_epoll<R>(handle: &Description, f: impl FnOnce(&mut crate::epoll::Epoll) -> R) -> Option<R> {
    match &mut *handle.object.lock() {
        Object::Epoll(epoll) => Some(f(epoll)),
        _ => None,
    }
}

/// A read-only file over `data`, for Velora's own `open` syscall.
pub fn read_only(data: Vec<u8>) -> Handle {
    new_handle(
        Object::File(RegularFile {
            path: String::new(),
            contents: Contents::Memory(data),
            offset: 0,
            readable: true,
            writable: false,
        }),
        O_RDONLY,
    )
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

/// The last part of `path` as written, before `resolve` drops `.` and
/// `..`: "" for the root.
fn last_part(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Whether `path`, as written, can only name a directory: it ends in a
/// slash, `.` or `..`. On a file that's ENOTDIR, as on Linux, and a file
/// can't be created by such a name.
fn names_dir(path: &str) -> bool {
    path.ends_with('/') || matches!(last_part(path), "." | "..")
}

/// For a call that adds, removes or renames the entry `path` names: EBUSY
/// (`rename`), or `dot` (`rmdir`, `unlink`), if it ends in `.`, `..` or is
/// the root, as on Linux, where those don't name an entry of a directory.
/// rmdir of `.` is EINVAL, of `..` ENOTEMPTY (its parent holds the
/// directory you're in), of `/` EBUSY; unlink of any of them is EISDIR.
fn check_entry_name(path: &str, rmdir: Option<bool>) -> Result<(), i64> {
    let root = path.trim_end_matches('/').is_empty() && path.starts_with('/');
    let errno = match (last_part(path), rmdir) {
        _ if !root && !matches!(last_part(path), "." | "..") => return Ok(()),
        (_, None) => EBUSY,
        (_, Some(false)) => EISDIR,
        _ if root => EBUSY,
        (".", Some(true)) => EINVAL,
        _ => ENOTEMPTY,
    };
    Err(errno)
}

/// The directory resolved path `path` would be in: ENOENT if it isn't
/// there, ENOTDIR if it's a file.
fn check_parent(path: &str) -> Result<(), i64> {
    let parent = &path[..path.rfind('/').unwrap_or(0)];
    match fs::metadata(if parent.is_empty() { "/" } else { parent }) {
        Some(meta) if meta.is_dir => Ok(()),
        Some(_) => Err(ENOTDIR),
        None => Err(ENOENT),
    }
}

/// `entries` with `.` and `..` in front, as every Linux directory lists.
fn with_dots(entries: Vec<fs::DirEntry>) -> Vec<fs::DirEntry> {
    let dot = |name: &str| fs::DirEntry { name: String::from(name), is_dir: true, size: 0 };
    let mut all = alloc::vec![dot("."), dot("..")];
    all.extend(entries);
    all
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

/// The few paths that aren't on the disk.
fn is_console_path(path: &str) -> bool {
    matches!(path, "/dev/tty" | "/dev/console" | "/dev/tty0" | "/dev/tty1")
}

/// open(path, flags): returns the new descriptor.
pub fn open(path: &str, flags: u64) -> Result<u64, i64> {
    let handle = open_handle(path, flags)?;
    scheduler::fd_install(handle, flags & O_CLOEXEC != 0, 0).ok_or(EMFILE)
}

/// Open `path` as a description, without giving it a descriptor yet.
pub fn open_handle(path: &str, flags: u64) -> Result<Handle, i64> {
    let written = path;
    let path = resolve(path);
    let access = flags & O_ACCMODE;
    let writable = access == O_WRONLY || access == O_RDWR;
    let kept_flags = access | (flags & (O_APPEND | O_NONBLOCK));

    if is_console_path(&path) {
        return Ok(new_handle(Object::Console, kept_flags));
    }
    if procfs::is_proc_path(&path) {
        if writable {
            return Err(EACCES);
        }
        return match procfs::lookup(&path).ok_or(ENOENT)? {
            procfs::Node::Dir(entries) => {
                Ok(new_handle(Object::Dir(Directory { path, entries: with_dots(entries), next: 0 }), kept_flags))
            }
            procfs::Node::File(_) if flags & O_DIRECTORY != 0 => Err(ENOTDIR),
            procfs::Node::File(data) => Ok(new_handle(
                Object::File(RegularFile { path, contents: Contents::Memory(data), offset: 0, readable: true, writable: false }),
                kept_flags,
            )),
        };
    }
    if let Some((contents, _)) = memory_device(&path) {
        // /dev/null is an empty file nobody saves: reads see end-of-file,
        // writes vanish.
        let device = RegularFile { path: String::new(), contents, offset: 0, readable: true, writable };
        return Ok(new_handle(Object::File(device), kept_flags));
    }

    let object = match fs::metadata(&path) {
        Some(meta) if meta.is_dir => {
            if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
                return Err(EEXIST);
            }
            if writable || flags & O_CREAT != 0 {
                return Err(EISDIR);
            }
            let mut entries = fs::list_dir(&path).ok_or(EIO)?;
            if path == "/" {
                entries.push(fs::DirEntry { name: String::from("proc"), is_dir: true, size: 0 });
            }
            Object::Dir(Directory { path, entries: with_dots(entries), next: 0 })
        }
        Some(_) if flags & O_DIRECTORY != 0 || names_dir(written) => return Err(ENOTDIR),
        Some(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return Err(EEXIST),
        Some(meta) => {
            let inode = cache::open(&meta);
            if writable && flags & O_TRUNC != 0 {
                inode.set_size(0)?;
            }
            Object::File(RegularFile { path, contents: Contents::Cached(inode), offset: 0, readable: access != O_WRONLY, writable })
        }
        None if flags & O_CREAT != 0 && names_dir(written) => return Err(EISDIR),
        None if flags & O_CREAT != 0 => {
            // Create it now, so it exists (and shows up in listings) even
            // before the first write-back.
            fs::write_file(&path, &[]).ok_or(ENOENT)?;
            let meta = fs::metadata(&path).ok_or(EIO)?;
            let inode = cache::open(&meta);
            Object::File(RegularFile { path, contents: Contents::Cached(inode), offset: 0, readable: access != O_WRONLY, writable })
        }
        None => return Err(ENOENT),
    };
    Ok(new_handle(object, kept_flags))
}

fn handle(fd: u64) -> Result<Handle, i64> {
    scheduler::fd_get(fd).ok_or(EBADF)
}

/// Whether descriptor `fd` is non-blocking (O_NONBLOCK).
pub fn nonblocking(fd: u64) -> bool {
    scheduler::fd_get(fd).is_some_and(|h| *h.flags.lock() & O_NONBLOCK != 0)
}

/// read(fd, buf): fills `buf` from the current position. `WOULD_BLOCK` if
/// nothing's available yet (an empty pipe, or the keyboard).
pub fn read(fd: u64, buf: &mut [u8]) -> Result<usize, i64> {
    let handle = handle(fd)?;
    let access = *handle.flags.lock() & O_ACCMODE;
    let mut object = handle.object.lock();
    match &mut *object {
        _ if access == O_WRONLY => Err(EBADF),
        // Just what's ready: `read` itself goes to the terminal directly,
        // to apply VTIME's timer from when it began.
        Object::Console => match tty::read(buf, crate::time::uptime_nanos(), false) {
            tty::Read::Done(count) => Ok(count),
            tty::Read::Wait(_) => Err(WOULD_BLOCK),
        },
        Object::File(f) if f.readable => {
            let count = match &f.contents {
                Contents::Cached(inode) => inode.read(f.offset as u64, buf)?,
                Contents::Memory(data) => {
                    let start = f.offset.min(data.len());
                    let count = (data.len() - start).min(buf.len());
                    buf[..count].copy_from_slice(&data[start..start + count]);
                    count
                }
                // A device has no position: reading doesn't move it.
                Contents::Null => return Ok(0),
                Contents::Zero => {
                    buf.fill(0);
                    return Ok(buf.len());
                }
                Contents::Random { .. } => {
                    crate::random::fill(buf);
                    return Ok(buf.len());
                }
            };
            f.offset += count;
            Ok(count)
        }
        Object::File(_) | Object::PipeWrite(_) => Err(EBADF),
        Object::Dir(_) => Err(EISDIR),
        // No read operation: EINVAL, as Linux's `vfs_read`. Sockets are
        // read through src/socket.rs.
        Object::Epoll(_) | Object::Socket(_) | Object::Inet(_) => Err(EINVAL),
        // As Linux's `eventfd_read`: 8 bytes, the count (or 1 for a
        // semaphore), taken from it; nothing to take waits.
        Object::EventFd(event) => {
            if buf.len() < 8 {
                return Err(EINVAL);
            }
            if event.count == 0 {
                return Err(WOULD_BLOCK);
            }
            let value = if event.semaphore { 1 } else { event.count };
            event.count -= value;
            event.events.output += 1;
            buf[..8].copy_from_slice(&value.to_le_bytes());
            scheduler::wake(event.channel()); // room for a waiting writer
            Ok(8)
        }
        Object::PipeRead(end) => {
            let count = {
                let mut pipe = end.pipe.buffer.lock();
                if pipe.bytes.is_empty() {
                    // Empty: end of data once every writer has gone.
                    return if pipe.writers == 0 { Ok(0) } else { Err(WOULD_BLOCK) };
                }
                // Linux wakes writers only when a read frees room in a
                // full pipe (all its pages in use: past 15 of the 16).
                let was_full = pipe.bytes.len() > PIPE_CAPACITY - PIPE_BUF;
                let count = pipe.bytes.len().min(buf.len());
                for (byte, from) in buf.iter_mut().zip(pipe.bytes.drain(..count)) {
                    *byte = from;
                }
                if pipe.bytes.is_empty() {
                    pipe.bytes = alloc::collections::VecDeque::new();
                }
                if was_full {
                    pipe.events.output += 1;
                }
                count
            };
            scheduler::wake(end.channel()); // room for a waiting writer
            Ok(count)
        }
    }
}

/// What `write` did with the bytes for the console: the caller prints them
/// (printing from under a description's lock isn't wanted).
pub enum Written {
    Count(usize),
    ToConsole,
}

/// write(fd, data): writes at the current position (or the end, for a file
/// opened with O_APPEND), growing the file as needed. EPIPE if nobody's
/// left to read a pipe. `WOULD_BLOCK` if a pipe is full, or if `data` is
/// at most PIPE_BUF bytes and doesn't all fit: those go in whole or not
/// at all, as on Linux. A longer write puts in what fits.
pub fn write(fd: u64, data: &[u8]) -> Result<Written, i64> {
    let handle = handle(fd)?;
    let flags = *handle.flags.lock();
    if flags & O_ACCMODE == O_RDONLY {
        return Err(EBADF);
    }
    let mut object = handle.object.lock();
    match &mut *object {
        Object::Console => Ok(Written::ToConsole),
        Object::File(f) if f.writable => {
            let Contents::Cached(inode) = &f.contents else {
                if let Contents::Random { .. } = f.contents {
                    crate::random::mix(data);
                }
                return Ok(Written::Count(data.len())); // a device
            };
            if flags & O_APPEND != 0 {
                f.offset = inode.size() as usize;
            }
            // FAT holds files of up to 4 GiB - 1: a write that would go
            // past that writes what fits, and one starting there is EFBIG,
            // as Linux does at a filesystem's size limit.
            let offset = f.offset as u64;
            if offset >= MAX_FILE_SIZE && !data.is_empty() {
                return Err(EFBIG);
            }
            let data = &data[..data.len().min((MAX_FILE_SIZE - offset.min(MAX_FILE_SIZE)) as usize)];
            inode.write(offset, data)?;
            f.offset += data.len();
            Ok(Written::Count(data.len()))
        }
        Object::PipeWrite(end) => {
            let mut pipe = end.pipe.buffer.lock();
            if pipe.readers == 0 {
                return Err(EPIPE);
            }
            let room = PIPE_CAPACITY - pipe.bytes.len();
            if room == 0 || (data.len() <= PIPE_BUF && room < data.len()) {
                return Err(WOULD_BLOCK);
            }
            let count = room.min(data.len());
            pipe.bytes.extend(&data[..count]);
            pipe.events.input += 1;
            drop(pipe);
            scheduler::wake(end.channel()); // data for a waiting reader
            Ok(Written::Count(count))
        }
        Object::Epoll(_) => Err(EINVAL),
        // Only TCP: what sendfile is used with.
        Object::Inet(sock) if sock.sock().is_stream() => match crate::net::tcp::write(sock.sock(), data)? {
            Some(count) => Ok(Written::Count(count)),
            None => Err(WOULD_BLOCK),
        },
        // As Linux's `eventfd_write`: exactly 8 bytes, a value added to
        // the count, waiting while it would reach u64::MAX, which can't be
        // added.
        Object::EventFd(event) => {
            let Ok(bytes) = <[u8; 8]>::try_from(data) else { return Err(EINVAL) };
            let value = u64::from_le_bytes(bytes);
            if value == u64::MAX {
                return Err(EINVAL);
            }
            if u64::MAX - event.count <= value {
                return Err(WOULD_BLOCK);
            }
            event.count += value;
            event.events.input += 1;
            scheduler::wake(event.channel()); // a waiting reader
            Ok(Written::Count(8))
        }
        _ => Err(EBADF),
    }
}

/// lseek(fd, offset, whence): SEEK_SET (0), SEEK_CUR (1) or SEEK_END (2).
pub fn lseek(fd: u64, offset: i64, whence: u64) -> Result<u64, i64> {
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    let (position, length) = match &mut *object {
        // A device has no position: seeking gives 0, as Linux's
        // `null_lseek` and `noop_llseek`.
        Object::File(f) if f.contents.device().is_some() => return Ok(0),
        Object::File(f) => {
            let size = f.size();
            (&mut f.offset, size)
        }
        Object::Dir(d) => (&mut d.next, d.entries.len()),
        // Seeking does nothing and gives the position, always 0, as
        // Linux's `noop_llseek`.
        Object::Epoll(_) | Object::EventFd(_) => return Ok(0),
        _ => return Err(ESPIPE),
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
}

/// One directory entry, as `getdents` hands it out.
pub struct DirEntryOut {
    pub name: String,
    pub is_dir: bool,
    pub inode: u64,
    /// Where the entry after it is (its index), for `d_off`: what `lseek`
    /// takes to go on from there.
    pub next: u64,
}

/// The next entries of directory `fd`, as many as `fits` accepts (it's
/// called with each candidate and says whether there's room). Returns them
/// and advances past them; an empty result means the end.
pub fn read_dir(fd: u64, mut fits: impl FnMut(&str) -> bool) -> Result<Vec<DirEntryOut>, i64> {
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    let Object::Dir(d) = &mut *object else { return Err(ENOTDIR) };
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
        d.next += 1;
        // `resolve` makes `.` and `..` the paths they name.
        let inode = inode_of(&resolve(&full));
        out.push(DirEntryOut { name: entry.name.clone(), is_dir: entry.is_dir, inode, next: d.next as u64 });
    }
    Ok(out)
}

/// stat for an open descriptor.
/// The absolute path of the directory open as `fd`, for the `*at` calls
/// and `fchdir`. ENOTDIR for any other kind of descriptor. It's the path
/// the directory was opened by: renaming the directory while it's open
/// leaves this pointing at the old name.
pub fn directory_path(fd: u64) -> Result<String, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Dir(d) => Ok(d.path.clone()),
        _ => Err(ENOTDIR),
    }
}

pub fn fstat(fd: u64) -> Result<Stat, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(match &*object {
        // As `stat` reports them: devices, not files.
        Object::File(RegularFile { contents, .. }) if contents.device().is_some() => {
            let device = contents.device().unwrap_or(0);
            Stat { kind: Kind::Device(device), size: 0, inode: device, executable: false, modified: 0 }
        }
        Object::File(f) => Stat {
            kind: Kind::File,
            size: f.size() as u64,
            inode: inode_of(&f.path),
            executable: looks_executable(&f.path),
            modified: match &f.contents {
                Contents::Cached(inode) => inode.modified(),
                _ => crate::time::now().0, // /proc: made when read
            },
        },
        Object::Dir(d) => Stat { kind: Kind::Dir, size: 0, inode: inode_of(&d.path), executable: true, modified: fs::metadata(&d.path).map_or(0, |m| m.modified) },
        Object::Console => Stat { kind: Kind::Console, size: 0, inode: 2, executable: false, modified: 0 },
        Object::PipeRead(end) | Object::PipeWrite(end) => Stat {
            kind: Kind::Pipe,
            size: 0,
            inode: Arc::as_ptr(&end.pipe) as u64,
            executable: false,
            modified: 0,
        },
        // Every anonymous inode is the same one on Linux.
        Object::Epoll(_) | Object::EventFd(_) => Stat { kind: Kind::Anonymous, size: 0, inode: 3, executable: false, modified: 0 },
        Object::Socket(core) => Stat { kind: Kind::Socket, size: 0, inode: Arc::as_ptr(core) as u64, executable: false, modified: 0 },
        Object::Inet(sock) => Stat { kind: Kind::Socket, size: 0, inode: Arc::as_ptr(sock.sock()) as u64, executable: false, modified: 0 },
    })
}

/// What `poll` reports for `fd`. `None` if `fd` isn't open.
#[derive(Clone, Copy, Default)]
pub struct PollStatus {
    /// A read would return data at once.
    pub readable: bool,
    /// A write would put something in at once.
    pub writable: bool,
    /// POLLHUP: a pipe's read end whose writers have all gone. A read
    /// then returns what's left, then end of file.
    pub hung_up: bool,
    /// POLLERR: a pipe's write end whose readers have all gone. A write
    /// then fails with EPIPE.
    pub error: bool,
    /// POLLRDHUP: a socket whose reading is shut (by its peer's writing
    /// side, or itself).
    pub read_hung_up: bool,
    /// How many times it has had new data or room, for edge-triggered
    /// epoll. Zero for files, which are always ready.
    pub events: EventCounts,
}

/// For `poll`: as Linux's `pipe_poll`, an empty read end with no writers
/// is hung up but not readable, and a write end with no readers is an
/// error, writable only while there's room.
pub fn poll_status(fd: u64) -> Option<PollStatus> {
    let handle = scheduler::fd_get(fd)?;
    Some(status_of(&handle, 0))
}

/// `poll_status` of a description. `depth` is how many epoll instances
/// it's being looked at through (see `epoll::Epoll::status`).
pub fn status_of(handle: &Description, depth: usize) -> PollStatus {
    let mut object = handle.object.lock();
    let status = PollStatus::default();
    match &mut *object {
        Object::Console => PollStatus {
            readable: tty::readable(),
            writable: true,
            events: EventCounts { input: tty::input_events(), output: 0 },
            ..status
        },
        // /dev/random polls readable once the generator is ready (it
        // always is) and never writable; everything else has no poll of
        // its own, and is both.
        Object::File(RegularFile { contents: Contents::Random { blocking: true }, .. }) => {
            PollStatus { readable: true, ..status }
        }
        Object::File(_) | Object::Dir(_) => PollStatus { readable: true, writable: true, ..status },
        Object::PipeRead(end) => {
            let pipe = end.pipe.buffer.lock();
            PollStatus { readable: !pipe.bytes.is_empty(), hung_up: pipe.writers == 0, events: pipe.events, ..status }
        }
        Object::PipeWrite(end) => {
            let pipe = end.pipe.buffer.lock();
            PollStatus {
                writable: pipe.bytes.len() < PIPE_CAPACITY,
                error: pipe.readers == 0,
                events: pipe.events,
                ..status
            }
        }
        // As Linux's `eventfd_poll`.
        Object::EventFd(event) => PollStatus {
            readable: event.count > 0,
            writable: u64::MAX - 1 > event.count,
            error: event.count == u64::MAX,
            events: event.events,
            ..status
        },
        Object::Epoll(epoll) => epoll.status(depth),
        Object::Socket(core) => crate::socket::poll_status(core),
        Object::Inet(sock) => crate::net::inet::poll_status(sock.sock()),
    }
}

/// Whether epoll can watch `handle`: as on Linux, not a regular file, a
/// directory or a device file here (none of them has a poll operation).
pub fn can_poll(handle: &Description) -> bool {
    !matches!(&*handle.object.lock(), Object::File(_) | Object::Dir(_))
}

/// Whether `handle` is an epoll instance.
pub fn is_epoll(handle: &Description) -> bool {
    matches!(&*handle.object.lock(), Object::Epoll(_))
}

/// FIONREAD: how many bytes a read could have at once, as Linux answers
/// it: on a pipe, what's in it; on the terminal, what's ready; on a
/// regular file, what's left after the position. ENOTTY for a directory
/// or a device (/dev/null, /dev/zero).
pub fn bytes_ready(fd: u64) -> Result<usize, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Console => Ok(tty::bytes_ready()),
        Object::PipeRead(end) | Object::PipeWrite(end) => Ok(end.pipe.buffer.lock().bytes.len()),
        Object::File(f) => Ok(match &f.contents {
            Contents::Cached(inode) => (inode.size() as usize).saturating_sub(f.offset),
            Contents::Memory(data) => data.len().saturating_sub(f.offset),
            // Linux's FIONREAD only answers for regular files, leaving the
            // rest to the device: /dev/null and /dev/zero have no ioctl
            // (ENOTTY), and the random devices' say EINVAL.
            Contents::Null | Contents::Zero => return Err(ENOTTY),
            Contents::Random { .. } => return Err(EINVAL),
        }),
        Object::Socket(core) => Ok(crate::socket::bytes_ready(core)),
        Object::Inet(sock) => crate::net::inet::bytes_ready(sock.sock()),
        Object::Dir(_) | Object::Epoll(_) | Object::EventFd(_) => Err(ENOTTY),
    }
}

/// SIOCOUTQ: how much a socket has sent that isn't acknowledged. None if
/// `fd` isn't an IPv4 socket.
pub fn bytes_unsent(fd: u64) -> Option<Result<usize, i64>> {
    inet_of(fd).map(|sock| crate::net::inet::bytes_unsent(sock.sock()))
}

/// Whether `fd` is a pipe (either end), for F_GETPIPE_SZ.
pub fn is_pipe(fd: u64) -> Result<bool, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::PipeRead(_) | Object::PipeWrite(_)))
}

/// What a process waiting to read or write `fd` sleeps on: the terminal's
/// input, the pipe, the eventfd, or for an epoll instance everything it
/// watches. Nothing for files and directories, which never make anyone
/// wait, nor for a descriptor that isn't open.
pub fn wait_channels(fd: u64, push: &mut dyn FnMut(scheduler::Channel)) {
    if let Some(handle) = scheduler::fd_get(fd) {
        channels_of(&handle, push);
    }
}

/// `wait_channels` for a description.
pub fn channels_of(handle: &Description, push: &mut dyn FnMut(scheduler::Channel)) {
    match &*handle.object.lock() {
        Object::Console => push(scheduler::tty_channel()),
        Object::PipeRead(end) | Object::PipeWrite(end) => push(end.channel()),
        Object::EventFd(event) => push(event.channel()),
        Object::Epoll(epoll) => epoll.channels(push),
        Object::Socket(core) => crate::socket::channels(core, push),
        Object::Inet(sock) => push(crate::net::inet::channel_of(sock.sock())),
        Object::File(_) | Object::Dir(_) => {}
    }
}

/// The one channel a read or write of `fd` waits on (a pipe, the
/// terminal or an eventfd: an epoll instance can't be read or written).
pub fn wait_channel(fd: u64) -> Option<scheduler::Channel> {
    let mut channel = None;
    wait_channels(fd, &mut |c| channel = channel.or(Some(c)));
    channel
}

/// Whether `fd` is a regular file (one whose reads never wait, and are
/// never short before the end).
pub fn is_regular_file(fd: u64) -> bool {
    scheduler::fd_get(fd).is_some_and(|h| matches!(&*h.object.lock(), Object::File(_)))
}

/// Whether `fd` is /dev/random or /dev/urandom, for their ioctls.
pub fn is_random_device(fd: u64) -> Result<bool, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::File(RegularFile { contents: Contents::Random { .. }, .. })))
}

/// Whether `fd` is the console (for `isatty`, i.e. the terminal ioctls).
pub fn is_console(fd: u64) -> Result<bool, i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::Console))
}

/// stat for a path.
pub fn stat(path: &str) -> Result<Stat, i64> {
    let written = path;
    let path = resolve(path);
    if is_console_path(&path) {
        return Ok(Stat { kind: Kind::Console, size: 0, inode: inode_of(&path), executable: false, modified: 0 });
    }
    if let Some((_, device)) = memory_device(&path) {
        return Ok(Stat { kind: Kind::Device(device), size: 0, inode: device, executable: false, modified: 0 });
    }
    if procfs::is_proc_path(&path) {
        // Sizes are 0, as on Linux: the contents are made when read.
        let is_dir = matches!(procfs::lookup(&path).ok_or(ENOENT)?, procfs::Node::Dir(_));
        return Ok(Stat { kind: if is_dir { Kind::Dir } else { Kind::File }, size: 0, inode: inode_of(&path), executable: is_dir, modified: crate::time::now().0 });
    }
    let meta = fs::metadata(&path).ok_or(ENOENT)?;
    if !meta.is_dir && names_dir(written) {
        return Err(ENOTDIR);
    }
    let (size, modified) = match meta.is_dir {
        true => (0, meta.modified),
        false => cache::size_and_time(&meta.canonical).unwrap_or((meta.size, meta.modified)),
    };
    if !meta.is_dir && crate::socket::is_socket_path(&meta.canonical) {
        return Ok(Stat { kind: Kind::Socket, size: 0, inode: inode_of(&path), executable: false, modified: 0 });
    }
    Ok(Stat {
        kind: if meta.is_dir { Kind::Dir } else { Kind::File },
        size,
        inode: inode_of(&path),
        executable: looks_executable(&path),
        modified,
    })
}

/// The largest file FAT can hold: its size field is 32 bits.
pub const MAX_FILE_SIZE: u64 = 0xFFFF_FFFF;

/// A length for `truncate`/`ftruncate` (an `off_t`, so negative if its top
/// bit is set): EINVAL if negative, EFBIG past what FAT can hold.
fn check_length(length: u64) -> Result<(), i64> {
    if (length as i64) < 0 {
        Err(EINVAL)
    } else if length > MAX_FILE_SIZE {
        Err(EFBIG)
    } else {
        Ok(())
    }
}

/// ftruncate(fd, length): cut the file down (or extend it with zeros) to
/// `length` bytes. The position stays where it was.
pub fn truncate(fd: u64, length: u64) -> Result<(), i64> {
    check_length(length)?;
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    match &mut *object {
        Object::File(f) if f.writable => match &f.contents {
            Contents::Cached(inode) => inode.set_size(length),
            // Not a regular file: EINVAL, as Linux's `do_ftruncate`.
            Contents::Memory(_) => Ok(()),
            _ => Err(EINVAL),
        },
        Object::Dir(_) => Err(EISDIR),
        _ => Err(EINVAL),
    }
}

/// truncate(path, length): `ftruncate` on a file by name.
pub fn truncate_path(path: &str, length: u64) -> Result<(), i64> {
    check_length(length)?;
    let handle = open_handle(path, O_WRONLY)?;
    let mut object = handle.object.lock();
    match &mut *object {
        Object::File(RegularFile { contents: Contents::Cached(inode), .. }) => {
            inode.set_size(length)?;
            inode.flush()
        }
        Object::File(_) => Ok(()),
        _ => Err(EISDIR),
    }
}

/// utimensat(path): say the file last changed at `seconds` since 1970.
/// Other things only have to exist: their times aren't kept.
pub fn set_modified_path(path: &str, seconds: u64) -> Result<(), i64> {
    if stat(path)?.kind != Kind::File {
        return Ok(());
    }
    match fs::metadata(&resolve(path)) {
        Some(meta) => cache::open(&meta).set_modified(seconds),
        None => Ok(()), // in /proc
    }
}

/// futimens(fd): `set_modified_path` for an open file.
pub fn set_modified(fd: u64, seconds: u64) -> Result<(), i64> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::File(RegularFile { contents: Contents::Cached(inode), .. }) => inode.set_modified(seconds),
        _ => Ok(()),
    }
}

/// link and symlink, which FAT has neither of: ENOENT without the file to
/// link to (`from`), EEXIST if there's something at `to`, else EPERM, as
/// on Linux's FAT.
pub fn refuse_link(from: Option<&str>, to: &str) -> Result<i64, i64> {
    if let Some(from) = from {
        stat(from)?;
    }
    check_parent(&resolve(to))?;
    Err(if stat(to).is_ok() { EEXIST } else { crate::linux::EPERM })
}

/// fsync(fd): write the file back now.
pub fn sync(fd: u64) -> Result<(), i64> {
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    if let Object::File(f) = &mut *object {
        f.flush()?;
        fs::flush();
    }
    Ok(())
}

/// F_GETFL.
pub fn get_flags(fd: u64) -> Result<u64, i64> {
    Ok(*handle(fd)?.flags.lock())
}

/// F_SETFL: only O_APPEND and O_NONBLOCK can change.
pub fn set_flags(fd: u64, new: u64) -> Result<(), i64> {
    let handle = handle(fd)?;
    let mut flags = handle.flags.lock();
    let changeable = O_APPEND | O_NONBLOCK;
    *flags = (*flags & !changeable) | (new & changeable);
    Ok(())
}

/// close(fd): free the descriptor. If it was the last one for its
/// description, that closes too (writing a changed file back).
pub fn close(fd: u64) -> Result<(), i64> {
    drop(scheduler::fd_take(fd).ok_or(EBADF)?);
    Ok(())
}

/// Close every descriptor the running process has open, and write back
/// what its shared mappings changed. Called on exit and when a process is
/// killed.
pub fn close_all() {
    drop(scheduler::fd_take_all());
    cache::sync_shared();
}

/// What `mmap` can map from descriptor `fd`.
pub enum MmapSource {
    /// A file on the disk, through the page cache, and whether the
    /// descriptor is open for writing (a shared, writable mapping needs it).
    File(Arc<cache::Inode>, bool),
    /// /dev/zero: the same as anonymous memory.
    Zero,
}

/// The file behind `fd`, for `mmap`. EACCES if it isn't open for reading,
/// ENODEV for things that can't be mapped (pipes, the terminal,
/// directories, /proc files).
pub fn mmap_source(fd: u64) -> Result<MmapSource, i64> {
    let handle = handle(fd)?;
    let access = *handle.flags.lock() & O_ACCMODE;
    let object = handle.object.lock();
    match &*object {
        Object::File(f) => match &f.contents {
            _ if access == O_WRONLY => Err(EACCES),
            Contents::Cached(inode) => Ok(MmapSource::File(inode.clone(), access == O_RDWR)),
            Contents::Zero => Ok(MmapSource::Zero),
            _ => Err(ENODEV),
        },
        _ => Err(ENODEV),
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

/// unlink(path) (`dir == false`) or rmdir(path) (`dir == true`). A file's
/// cached pages leave the cache first (`cache::unlink`, keeping them for
/// whoever has it open) and go back if the disk won't remove it.
pub fn remove(path: &str, dir: bool) -> Result<(), i64> {
    check_entry_name(path, Some(dir))?;
    let written = path;
    let path = resolve(path);
    let meta = fs::metadata(&path).ok_or(ENOENT)?;
    match (meta.is_dir, dir) {
        (true, false) => return Err(EISDIR),
        (false, _) if dir || names_dir(written) => return Err(ENOTDIR),
        _ => {}
    }
    if dir && !fs::list_dir(&path).ok_or(EIO)?.is_empty() {
        return Err(ENOTEMPTY);
    }
    let unlinked = if dir { cache::Unlinked::NONE } else { cache::unlink(&meta.canonical)? };
    if fs::remove(&path).is_none() {
        cache::relink(unlinked);
        return Err(EIO);
    }
    // A socket bound there can't be found by it any more.
    crate::socket::forget_path(&meta.canonical);
    Ok(())
}

/// renameat2's flags: fail rather than replace, and swap the two.
pub const RENAME_NOREPLACE: u64 = 1;
pub const RENAME_EXCHANGE: u64 = 2;

/// Rename what's at canonical path `canonical`, named `from`, to `to` on
/// the disk, keeping the cache in step (`cache::rename`).
fn move_entry(canonical: &str, from: &str, to: &str) -> Option<()> {
    cache::rename(canonical, || {
        fs::rename(from, to)?;
        fs::metadata(to).map(|meta| meta.canonical)
    })
}

/// RENAME_EXCHANGE: swap what `from` and `to` (resolved) name, both of
/// which must exist; a file and a directory may swap. FAT has no
/// exchange of its own, so it's three renames through a temporary name
/// beside `from`, each undone if a later one fails. Neither may be inside
/// the other (EINVAL).
fn exchange(from: &str, to: &str, source: &fs::Metadata) -> Result<(), i64> {
    let target = fs::metadata(to).ok_or(ENOENT)?;
    if target.canonical == source.canonical {
        return Ok(());
    }
    let inside = |outer: &fs::Metadata, inner: &fs::Metadata| inner.canonical.starts_with(&(outer.canonical.clone() + "/"));
    if inside(source, &target) || inside(&target, source) {
        return Err(EINVAL);
    }
    let temporary = (0..100)
        .map(|n| alloc::format!("{from}.~x{n}"))
        .find(|candidate| fs::metadata(candidate).is_none())
        .ok_or(EEXIST)?;
    move_entry(&source.canonical, from, &temporary).ok_or(EIO)?;
    let parked = fs::metadata(&temporary).ok_or(EIO)?.canonical;
    if move_entry(&target.canonical, to, from).is_none() {
        let _ = move_entry(&parked, &temporary, from);
        return Err(EIO);
    }
    if move_entry(&parked, &temporary, to).is_none() {
        if let Some(moved) = fs::metadata(from) {
            let _ = move_entry(&moved.canonical, from, to);
        }
        let _ = move_entry(&parked, &temporary, from);
        return Err(EIO);
    }
    Ok(())
}

/// rename(from, to). Replaces an existing file at `to`, as Linux does
/// (FAT itself can't, so it's removed first).
///
/// FAT names are case-insensitive, and a long name has a short alias, so
/// `from` and `to` can name the same file (`mv notes NOTES`, or
/// `mv LONGFI~1.TXT longfilename.txt`): their canonical paths match. Then
/// nothing may be removed, since that would delete the file itself. As on
/// Linux, renaming a file to another name for itself does nothing, except
/// that a change of case only is made, through a temporary name, since FAT
/// sees the new name as already taken.
///
/// `flags` are renameat2's: RENAME_NOREPLACE fails with EEXIST if `to`
/// exists, RENAME_EXCHANGE swaps the two (`exchange`); anything else, or
/// both, is EINVAL, as on Linux's FAT (RENAME_WHITEOUT included). Checked
/// in Linux's order: the names, then both parent directories (ENOENT,
/// ENOTDIR), then what's there.
pub fn rename(from: &str, to: &str, flags: u64) -> Result<(), i64> {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0 || flags == RENAME_NOREPLACE | RENAME_EXCHANGE {
        return Err(EINVAL);
    }
    check_entry_name(from, None)?;
    check_entry_name(to, None)?;
    let (written_from, written_to) = (from, to);
    let (from, to) = (resolve(from), resolve(to));
    check_parent(&from)?;
    check_parent(&to)?;
    let source = fs::metadata(&from).ok_or(ENOENT)?;
    if !source.is_dir && (names_dir(written_from) || names_dir(written_to)) {
        return Err(ENOTDIR);
    }
    if flags & RENAME_EXCHANGE != 0 {
        return exchange(&from, &to, &source);
    }
    // A directory can't go inside itself: FAT would let it, and it would
    // be cut off from the root, contents and all.
    if source.is_dir {
        let parent = &to[..to.rfind('/').unwrap_or(0)];
        let parent = fs::metadata(if parent.is_empty() { "/" } else { parent }).ok_or(ENOENT)?; // there: `check_parent`
        let inside = parent.canonical == source.canonical
            || parent.canonical.starts_with(&(source.canonical.clone() + "/"));
        if inside {
            return Err(EINVAL);
        }
    }
    let new_canonical = || fs::metadata(&to).map(|m| m.canonical);
    match fs::metadata(&to) {
        Some(target) if target.canonical == source.canonical => {
            if from == to || !from.eq_ignore_ascii_case(&to) {
                return Ok(());
            }
            let temporary = (0..100)
                .map(|n| alloc::format!("{to}.~mv{n}"))
                .find(|candidate| fs::metadata(candidate).is_none())
                .ok_or(EEXIST)?;
            cache::rename(&source.canonical, || {
                fs::rename(&from, &temporary)?;
                if fs::rename(&temporary, &to).is_none() {
                    let _ = fs::rename(&temporary, &from); // put it back
                    return None;
                }
                new_canonical()
            })
            .ok_or(EIO)
        }
        Some(_) if flags & RENAME_NOREPLACE != 0 => Err(EEXIST),
        Some(target) => {
            if target.is_dir != source.is_dir {
                return Err(if target.is_dir { EISDIR } else { ENOTDIR });
            }
            if target.is_dir && !fs::list_dir(&to).ok_or(EIO)?.is_empty() {
                return Err(ENOTEMPTY);
            }
            // Its cached pages leave the cache only once it's off the
            // disk; if it won't go, its descriptors keep writing to it.
            let unlinked = if target.is_dir { cache::Unlinked::NONE } else { cache::unlink(&target.canonical)? };
            if fs::remove(&to).is_none() {
                cache::relink(unlinked);
                return Err(EIO);
            }
            cache::rename(&source.canonical, || fs::rename(&from, &to).and_then(|_| new_canonical())).ok_or(EIO)
        }
        None => cache::rename(&source.canonical, || fs::rename(&from, &to).and_then(|_| new_canonical())).ok_or(EIO),
    }
}

/// chdir(path).
pub fn chdir(path: &str) -> Result<(), i64> {
    let path = resolve(path);
    if procfs::is_proc_path(&path) {
        return match procfs::lookup(&path).ok_or(ENOENT)? {
            procfs::Node::Dir(_) => {
                scheduler::set_current_cwd(path);
                Ok(())
            }
            procfs::Node::File(_) => Err(ENOTDIR),
        };
    }
    match fs::metadata(&path) {
        Some(meta) if meta.is_dir => {
            scheduler::set_current_cwd(path);
            Ok(())
        }
        Some(_) => Err(ENOTDIR),
        None => Err(ENOENT),
    }
}
