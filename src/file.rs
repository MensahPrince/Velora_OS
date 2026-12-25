// ============================================================
// file.rs
// Open files, as a process sees them: what a file descriptor refers to,
// and the operations on it (read, write, seek, list, stat, close). Both
// syscall interfaces use this — Velora's own (src/personality/velora.rs) and Linux's
// (src/personality/linux/mod.rs).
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
// reach the disk within a couple of seconds, or at once with fsync.
// /proc files and Velora's own read-only opens hold their contents in
// memory instead.
//
// Every function here must run with the kernel's page table active (all
// of this lives on the kernel heap); callers copy to and from user memory
// themselves, outside these calls. Nothing here blocks: an operation that
// would have to wait (reading an empty pipe, or the keyboard before
// anything's typed) returns `Error::MustWait`, and the caller waits, outside
// the kernel's page table, and tries again.
// ============================================================

use crate::error::Error;
use crate::locks;
use crate::cred::{self, Credentials};
use crate::cache;
use crate::ext2::{self, Inode, Time};
use crate::inotify;
use crate::input;
use crate::memfile::MemoryFile;
use crate::fs::{self, Last, Locked, Walk};
use crate::procfs;
use crate::pty;
use crate::scheduler;
use crate::timerfd::{self, Timer};
use crate::tty;
use crate::usb::files;
use crate::usb::storage::Place;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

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
/// Opening a terminal doesn't make it the controlling one.
pub const O_NOCTTY: u64 = 0o400;
pub const O_DIRECTORY: u64 = 0o200000;
pub const O_NOFOLLOW: u64 = 0o400000;
pub const O_CLOEXEC: u64 = 0o2000000;

/// An open file description: one open file, directory, pipe end or the
/// console, shared by every descriptor that refers to it.
pub struct Description {
    object: Mutex<Object>,
    /// The flags `fcntl(F_GETFL)` reports: access mode, O_APPEND,
    /// O_NONBLOCK. Only O_APPEND and O_NONBLOCK can change (F_SETFL).
    flags: Mutex<u64>,
    /// The inode it was opened by, for `stat` and the calls that change
    /// what that reports; 0 for things that aren't on the disk.
    inode: u32,
    /// Where that is, and whether it's a directory, for telling inotify
    /// what's done with it; `None` for things that aren't on the disk.
    place: Option<Arc<inotify::Place>>,
    is_dir: bool,
    /// What /proc/<pid>/fd says it is: the path it was opened by, or what
    /// kind of thing it is.
    name: String,
}

pub type Handle = Arc<Description>;

enum Object {
    Console,
    /// A pty (src/pty.rs): the terminal itself, and its other end.
    Slave(pty::Slave),
    Master(pty::Master),
    File(RegularFile),
    Dir(Directory),
    PipeRead(PipeEnd),
    PipeWrite(PipeEnd),
    /// A FIFO opened for both: its read end and its write end.
    PipeBoth(PipeEnd, PipeEnd),
    /// An epoll instance (src/epoll.rs). Boxed so its address, the
    /// channel its waiters sleep on, stays put.
    Epoll(alloc::boxed::Box<crate::epoll::Epoll>),
    /// An inotify instance (src/inotify.rs).
    Inotify(Arc<inotify::Instance>),
    /// The keyboard or the mouse (src/input.rs).
    Input(Arc<input::Reader>),
    /// An eventfd: a 64-bit counter. Boxed for the same reason.
    EventFd(alloc::boxed::Box<EventFd>),
    /// A timer (src/timerfd.rs). Boxed for the same reason.
    Timer(alloc::boxed::Box<Timer>),
    /// An event, a mutex, a semaphore or a thread (src/waitable.rs).
    Waitable(Arc<crate::waitable::Waitable>),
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
    /// For a file in /proc, its path, which `stat`'s inode number is made
    /// from; empty for others.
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
    /// Shared memory (src/memfile.rs).
    Shared(Arc<MemoryFile>),
    /// /dev/null: reads see end-of-file, writes vanish.
    Null,
    /// /dev/zero: reads fill the buffer with zeros, writes vanish.
    Zero,
    /// /dev/random (`blocking`) or /dev/urandom: reads are random bytes
    /// (src/random.rs), writes are mixed into the generator. They differ
    /// only in `poll`: Velora's generator is ready from the start, so
    /// /dev/random never waits.
    Random { blocking: bool },
    /// /dev/wifi (src/net/wifi/control.rs): what it said when it was opened.
    Wifi(Vec<u8>),
    /// /dev/fb0: the screen's pixels, which can only be mapped.
    Screen(crate::display::Screen),
    /// A stick, or a partition of one: /dev/usb/sda and so on.
    Disk(Place),
    /// A file on a stick, in /usb.
    Stick(files::File),
}

/// Device numbers (`st_rdev`) of the memory devices, as Linux numbers
/// them: major 1, and the minor for each.
const DEV_NULL: u64 = makedev(1, 3);
const DEV_ZERO: u64 = makedev(1, 5);
const DEV_RANDOM: u64 = makedev(1, 8);
const DEV_URANDOM: u64 = makedev(1, 9);
/// Velora's own, with a number that Linux leaves for local use.
const DEV_WIFI: u64 = makedev(10, 240);
const DEV_SCREEN: u64 = makedev(29, 0);

/// A device number from its major and minor, as glibc's and musl's
/// `makedev` make one.
pub const fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xfffff000) << 32) | ((major & 0xfff) << 8) | ((minor & 0xffffff00) << 12) | (minor & 0xff)
}

/// The device files of the console: /dev/console, and the first two virtual
/// consoles, which are all the one there is.
const TERMINALS: [u64; 3] = [makedev(5, 1), makedev(4, 0), CONSOLE_DEVICE];
const CONSOLE_DEVICE: u64 = makedev(4, 1);
/// /dev/tty: the process's own controlling terminal, whichever that is.
const DEV_TTY: u64 = makedev(5, 0);

/// What device `device` gives when it's opened, if it's one there is.
fn memory_device(device: u64) -> Option<Contents> {
    Some(match device {
        DEV_NULL => Contents::Null,
        DEV_ZERO => Contents::Zero,
        DEV_RANDOM => Contents::Random { blocking: true },
        DEV_URANDOM => Contents::Random { blocking: false },
        DEV_WIFI => Contents::Wifi(crate::net::wifi::control::text()),
        DEV_SCREEN => Contents::Screen(crate::display::screen()?),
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
            Contents::Wifi(_) => Some(DEV_WIFI),
            Contents::Screen(_) => Some(DEV_SCREEN),
            // (It has a position, unlike the others.)
            Contents::Disk(_) | Contents::Stick(_) => None,
            Contents::Cached(_) | Contents::Memory(_) | Contents::Shared(_) => None,
        }
    }
}

impl RegularFile {
    fn size(&self) -> usize {
        match &self.contents {
            Contents::Cached(inode) => inode.size() as usize,
            Contents::Memory(data) => data.len(),
            Contents::Shared(file) => file.size() as usize,
            Contents::Disk(place) => place.bytes() as usize,
            Contents::Stick(file) => file.item().map_or(0, |item| item.size as usize),
            Contents::Null | Contents::Zero | Contents::Random { .. } | Contents::Wifi(_) | Contents::Screen(_) => 0,
        }
    }
}

struct Directory {
    path: String,
    /// What was in it when it was opened, or last rewound.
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
    /// How many times each kind of end has been opened, for a FIFO: opening
    /// one waits until the other kind has been, even if it's gone again.
    reader_opens: u64,
    writer_opens: u64,
    events: EventCounts,
}

/// One end of a pipe. Dropping it (when its description goes) counts it
/// as closed.
struct PipeEnd {
    pipe: Arc<Pipe>,
    reader: bool,
    /// How many times the other kind of end had been opened before this one
    /// was.
    others_before: u64,
}

impl PipeEnd {
    /// Another end of `pipe`.
    fn new(pipe: &Arc<Pipe>, reader: bool) -> PipeEnd {
        let others_before = {
            let mut buffer = pipe.buffer.lock();
            if reader {
                buffer.readers += 1;
                buffer.reader_opens += 1;
                buffer.writer_opens
            } else {
                buffer.writers += 1;
                buffer.writer_opens += 1;
                buffer.reader_opens
            }
        };
        PipeEnd { pipe: pipe.clone(), reader, others_before }
    }

    /// Whether nobody has ever opened the other kind of end while this one
    /// was open.
    fn alone(&self) -> bool {
        let buffer = self.pipe.buffer.lock();
        match self.reader {
            true => buffer.writers == 0 && buffer.writer_opens == self.others_before,
            false => buffer.readers == 0 && buffer.reader_opens == self.others_before,
        }
    }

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
        // waiting for room sees NoReader.
        scheduler::wake(self.channel());
    }
}

/// What `stat` and friends report.
#[derive(Clone, Copy, Default)]
pub struct Stat {
    /// The device it's on.
    pub device: u64,
    pub inode: u64,
    /// How many names it has.
    pub links: u64,
    /// Its type (`ext2::S_IFREG` and so on) and permissions.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    /// For a device file, which device it is.
    pub represents: u64,
    pub size: u64,
    pub block_size: u64,
    /// How much room it takes on the disk, in 512-byte units.
    pub sectors: u64,
    pub accessed: Time,
    pub modified: Time,
    pub changed: Time,
}

impl Stat {
    /// For something that isn't on the disk.
    fn other(mode: u16, inode: u64) -> Stat {
        Stat { device: 1, inode, links: 1, mode, block_size: 4096, ..Stat::default() }
    }

    /// For something in /proc, made up when it's looked at. Sizes are 0, as
    /// on Linux.
    fn proc(path: &str, is_dir: bool) -> Stat {
        let mode = if path == procfs::PTS { ext2::S_IFDIR | 0o755 } else if is_dir { ext2::S_IFDIR | 0o555 } else { ext2::S_IFREG | 0o444 };
        let now = now();
        let links = if is_dir { 2 } else { 1 };
        let (uid, gid) = procfs::owner(path);
        Stat { uid, gid, device: PROC_DEVICE, links, block_size: 1024, accessed: now, modified: now, changed: now, ..Stat::other(mode, inode_of(path)) }
    }

    fn of(number: u32, inode: &Inode, block_size: usize) -> Stat {
        Stat {
            device: fs::device(),
            inode: number as u64,
            links: inode.links as u64,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            represents: inode.device(),
            size: inode.size,
            block_size: block_size as u64,
            sectors: inode.sectors as u64,
            accessed: inode.accessed,
            modified: inode.modified,
            changed: inode.changed,
        }
    }

    /// /dev/pts/N.
    fn pty(pty: &pty::Pty) -> Stat {
        Stat { device: PTS_DEVICE, ..Stat::of(procfs::pty_inode(pty.index), &pty.node(), 1024) }
    }

    /// What's on a stick has no owner, so it's root's. Everybody may read it.
    fn stick(path: &str, item: &crate::fat::Item, device: u64) -> Stat {
        // (The volume itself has no date, and neither may something in it.)
        let time = if item.modified == 0 { now() } else { Time { seconds: item.modified, nanos: 0 } };
        let mode = if item.is_dir { ext2::S_IFDIR | 0o755 } else { ext2::S_IFREG | 0o644 };
        Stat {
            device,
            links: if item.is_dir { 2 } else { 1 },
            size: item.size,
            sectors: item.size.div_ceil(512),
            accessed: time,
            modified: time,
            changed: time,
            ..Stat::other(mode, inode_of(path))
        }
    }

    /// What `node` in /proc or /dev/pts, at `path`, is.
    fn node(path: &str, node: &procfs::Node) -> Stat {
        match node {
            procfs::Node::Terminal(terminal) if let Some(pty) = terminal.pty() => Stat::pty(pty),
            procfs::Node::Link(target) => {
                Stat { mode: ext2::S_IFLNK | 0o777, size: target.len() as u64, ..Stat::proc(path, false) }
            }
            procfs::Node::Stick(found) => Stat::stick(path, &found.item, found.device()),
            // Only for root: whatever permissions the files on it have,
            // they don't count here.
            procfs::Node::Disk(place) => {
                Stat { mode: ext2::S_IFBLK | 0o400, represents: makedev(8, place.minor), ..Stat::proc(path, false) }
            }
            node => Stat::proc(path, node.is_dir()),
        }
    }

    /// Its type, without the permissions.
    pub fn kind(&self) -> u16 {
        self.mode & ext2::S_IFMT
    }
}

/// What `stat` says /proc is on: no real device, so a major number of 0.
const PROC_DEVICE: u64 = makedev(0, 5);
/// And /dev/pts.
const PTS_DEVICE: u64 = makedev(0, 6);

pub fn now() -> Time {
    let (seconds, nanos) = crate::time::now();
    Time { seconds: seconds as i64, nanos: nanos as u32 }
}

fn new_handle(object: Object, flags: u64, name: String) -> Handle {
    Arc::new(Description { object: Mutex::new(object), flags: Mutex::new(flags), inode: 0, place: None, is_dir: false, name })
}

/// `new_handle`, for something opened by inode `inode`, which `walk` found.
fn inode_handle(object: Object, flags: u64, inode: u32, walk: fs::Walk) -> Handle {
    let is_dir = matches!(object, Object::Dir(_));
    let place = Some(inotify::place(walk.parent, &walk.name));
    let handle = Description { object: Mutex::new(object), flags: Mutex::new(flags), inode, place, is_dir, name: walk.path };
    handle.tell(inotify::IN_OPEN);
    Arc::new(handle)
}

impl Description {
    /// Tell inotify `event` happened to it.
    fn tell(&self, event: u32) {
        if let Some(place) = &self.place {
            inotify::opened(place, self.inode, event, self.is_dir);
        }
    }
}

/// Tell inotify that a system call did `event` to what `fd` is.
pub fn tell(fd: u64, event: u32) {
    if let Some(handle) = scheduler::fd_get(fd) {
        handle.tell(event);
    }
}

/// inotify_init1: a new instance, with O_NONBLOCK from `flags`.
pub fn inotify(flags: u64) -> Result<Handle, Error> {
    let instance = inotify::Instance::new(cred::current().user.real)?;
    Ok(new_handle(Object::Inotify(instance), O_RDONLY | (flags & O_NONBLOCK), String::from("anon_inode:inotify")))
}

/// The inotify instance `fd` is: InvalidArgument if it's something else.
fn inotify_of(fd: u64) -> Result<Arc<inotify::Instance>, Error> {
    match &*handle(fd)?.object.lock() {
        Object::Inotify(instance) => Ok(instance.clone()),
        _ => Err(Error::InvalidArgument),
    }
}

/// Whether `fd` is an inotify instance: InvalidArgument if not.
pub fn check_inotify(fd: u64) -> Result<(), Error> {
    inotify_of(fd).map(drop)
}

/// inotify_add_watch: watch what's at `path`, which must be readable. (In
/// /proc nothing ever happens, but it can be asked for.)
pub fn add_watch(fd: u64, path: &str, mask: u32) -> Result<i64, Error> {
    let instance = inotify_of(fd)?;
    let who = cred::current();
    let mut volume = fs::lock()?;
    let (walk, found) = find(&mut volume, &who, path, last(mask & inotify::IN_DONT_FOLLOW == 0))?;
    let (inode, is_dir) = match &found {
        Some((number, inode)) => (*number as u64, inode.is_dir()),
        None => {
            let node = procfs::lookup(&walk.path)?;
            (inode_of(&walk.path) | 1 << 63, node.is_dir())
        }
    };
    if mask & inotify::IN_ONLYDIR != 0 && !is_dir {
        return Err(Error::NotADirectory);
    }
    if let Some((_, inode)) = &found
        && mask & inotify::IN_ALL_EVENTS != 0
    {
        who.may(inode, cred::READ)?;
    }
    instance.watch(inode, mask).map(|number| number as i64)
}

/// inotify_rm_watch.
pub fn remove_watch(fd: u64, number: i32) -> Result<i64, Error> {
    inotify_of(fd)?.unwatch(number).map(|()| 0)
}

impl Drop for Description {
    fn drop(&mut self) {
        let writable = *self.flags.lock() & O_ACCMODE != O_RDONLY;
        self.tell(if writable { inotify::IN_CLOSE_WRITE } else { inotify::IN_CLOSE_NOWRITE });
        locks::description_closed(self as *const Description as usize);
    }
}

/// What stands for a description's file among the locks (src/locks.rs): its
/// inode number, or its own address (above any of those) for something
/// that isn't on the disk.
fn lock_key(handle: &Handle) -> u64 {
    if handle.inode == 0 { &**handle as *const Description as u64 } else { handle.inode as u64 }
}

/// flock(fd): take the lock, shared or `exclusive`, or give it up for
/// `None`.
pub fn flock(fd: u64, exclusive: Option<bool>) -> Result<(), Error> {
    let handle = handle(fd)?;
    locks::lock_whole(lock_key(&handle), &*handle as *const Description as usize, exclusive)
}

/// What `fcntl`'s record locks are asked with: a `struct flock`.
#[derive(Clone, Copy)]
pub struct Flock {
    /// F_RDLCK (0), F_WRLCK (1) or F_UNLCK (2).
    pub kind: i16,
    pub whence: i16,
    pub start: i64,
    pub len: i64,
    pub pid: i32,
}

pub const F_UNLCK: i16 = 2;

/// The bytes `lock` is about, first and last, and who'd own it: the
/// process, or with `open` (F_OFD_*) the description.
fn lock_range(fd: u64, handle: &Handle, lock: &Flock, open: bool) -> Result<locks::Record, Error> {
    let from = match lock.whence {
        0 => 0,
        1 => lseek(fd, 0, 1).unwrap_or(0) as i64,
        2 => fstat(fd)?.size as i64,
        _ => return Err(Error::InvalidArgument),
    };
    let start = from.checked_add(lock.start).ok_or(Error::TooLargeToTell)?;
    if start < 0 {
        return Err(Error::InvalidArgument);
    }
    // A negative length is the bytes before `start`; 0 is to the end.
    let (start, end) = match lock.len {
        0 => (start, i64::MAX),
        1.. => (start, start.checked_add(lock.len - 1).ok_or(Error::TooLargeToTell)?),
        _ if start + lock.len < 0 => return Err(Error::InvalidArgument),
        _ => (start + lock.len, start - 1),
    };
    if !(0..=F_UNLCK).contains(&lock.kind) {
        return Err(Error::InvalidArgument);
    }
    let owner = if open {
        locks::Owner::Open(&**handle as *const Description as usize)
    } else {
        locks::Owner::Process(scheduler::current_tgid())
    };
    Ok(locks::Record { file: lock_key(handle), owner, exclusive: lock.kind == 1, start: start as u64, end: end as u64 })
}

/// F_SETLK and F_SETLKW (`wait`), and their F_OFD_ versions (`open`).
/// `WouldWait` if it can't be had yet.
pub fn set_record_lock(fd: u64, lock: &Flock, open: bool, wait: bool) -> Result<(), Error> {
    let handle = handle(fd)?;
    let record = lock_range(fd, &handle, lock, open)?;
    // A lock for reading needs it open for that, and one for writing too.
    let mode = *handle.flags.lock() & O_ACCMODE;
    if lock.kind == 0 && mode == O_WRONLY || lock.kind == 1 && mode == O_RDONLY {
        return Err(Error::NotOpen);
    }
    if open && lock.pid != 0 {
        return Err(Error::InvalidArgument);
    }
    if lock.kind == F_UNLCK {
        locks::unlock_record(record.file, record.owner, record.start, record.end);
        return Ok(());
    }
    locks::lock_record(record, wait)?;
    // Closed meanwhile by another thread, which gave up the locks there
    // were then: this one came too late for that.
    if !open && !scheduler::fd_get(fd).is_some_and(|now| Arc::ptr_eq(&now, &handle)) {
        closed(&[handle]);
        return Err(Error::NotOpen);
    }
    Ok(())
}

/// F_GETLK: what's in the way of `lock`, or `lock` itself with F_UNLCK for
/// its kind if nothing is.
pub fn get_record_lock(fd: u64, lock: &Flock, open: bool) -> Result<Flock, Error> {
    let handle = handle(fd)?;
    if !open && lock.kind == F_UNLCK {
        return Err(Error::InvalidArgument);
    }
    let record = lock_range(fd, &handle, lock, open)?;
    if open && lock.pid != 0 {
        return Err(Error::InvalidArgument);
    }
    let other = if lock.kind == F_UNLCK { None } else { locks::find_record(&record) };
    Ok(match other {
        None => Flock { kind: F_UNLCK, ..*lock },
        Some(other) => Flock {
            kind: other.exclusive as i16,
            whence: 0,
            start: other.start as i64,
            len: if other.end == locks::TO_END { 0 } else { (other.end - other.start + 1) as i64 },
            pid: match other.owner {
                locks::Owner::Process(pid) => pid as i32,
                locks::Owner::Open(_) => -1,
            },
        },
    })
}

/// The running process has closed descriptors of these: its record locks on
/// their files go, even if it has others open on them.
pub fn closed(handles: &[Handle]) {
    let owner = locks::Owner::Process(scheduler::current_tgid());
    for handle in handles {
        locks::unlock_record(lock_key(handle), owner, 0, locks::TO_END);
    }
}

impl Description {
    /// See `name`.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// A description for the console, open for reading and writing: what a
/// new process gets as descriptors 0, 1 and 2.
pub fn console() -> Handle {
    new_handle(Object::Console, O_RDWR, String::from("/dev/tty1"))
}

/// A pipe with no ends yet.
fn new_pipe() -> Arc<Pipe> {
    Arc::new(Pipe {
        buffer: Mutex::new(PipeBuffer {
            bytes: alloc::collections::VecDeque::new(),
            readers: 0,
            writers: 0,
            reader_opens: 0,
            writer_opens: 0,
            events: EventCounts::default(),
        }),
    })
}

/// A new pipe: (read end, write end).
pub fn pipe(flags: u64) -> (Handle, Handle) {
    let pipe = new_pipe();
    let status = flags & O_NONBLOCK;
    let (reader, writer) = (PipeEnd::new(&pipe, true), PipeEnd::new(&pipe, false));
    let name = alloc::format!("pipe:[{}]", Arc::as_ptr(&pipe) as u64);
    (
        new_handle(Object::PipeRead(reader), O_RDONLY | status, name.clone()),
        new_handle(Object::PipeWrite(writer), O_WRONLY | status, name),
    )
}

/// The pipes behind the FIFOs that are open, by inode number.
static FIFOS: Mutex<Vec<(u32, alloc::sync::Weak<Pipe>)>> = Mutex::new(Vec::new());

/// Open the FIFO that is inode `number`, as Linux's `fifo_open`: everyone
/// who has it open shares one pipe. NothingThere for writing without waiting
/// (O_NONBLOCK) when nobody reads it; other opens for reading or writing
/// only may have to wait (`must_wait`).
fn open_fifo(number: u32, flags: u64) -> Result<Object, Error> {
    let pipe = {
        let mut fifos = FIFOS.lock();
        fifos.retain(|(_, pipe)| pipe.strong_count() > 0);
        match fifos.iter().find(|(inode, _)| *inode == number).and_then(|(_, pipe)| pipe.upgrade()) {
            Some(pipe) => pipe,
            None => {
                let pipe = new_pipe();
                fifos.push((number, Arc::downgrade(&pipe)));
                pipe
            }
        }
    };
    let object = match flags & O_ACCMODE {
        O_RDONLY => Object::PipeRead(PipeEnd::new(&pipe, true)),
        O_WRONLY => {
            if flags & O_NONBLOCK != 0 && pipe.buffer.lock().readers == 0 {
                return Err(Error::NothingThere);
            }
            Object::PipeWrite(PipeEnd::new(&pipe, false))
        }
        _ => Object::PipeBoth(PipeEnd::new(&pipe, true), PipeEnd::new(&pipe, false)),
    };
    scheduler::wake(Arc::as_ptr(&pipe) as scheduler::Channel); // whoever waits for this end
    Ok(object)
}

/// A FIFO that was just opened, and whose `open` has to wait: nobody has
/// opened its other end yet, and O_NONBLOCK wasn't given. What to wait on.
pub fn must_wait(handle: &Handle) -> Option<scheduler::Channel> {
    if handle.inode == 0 || *handle.flags.lock() & O_NONBLOCK != 0 {
        return None;
    }
    match &*handle.object.lock() {
        Object::PipeRead(end) | Object::PipeWrite(end) if end.alone() => Some(end.channel()),
        _ => None,
    }
}

/// A new epoll instance (`epoll_create1`), open for reading and writing as
/// on Linux, though neither works on it.
pub fn epoll() -> Handle {
    new_handle(Object::Epoll(alloc::boxed::Box::new(crate::epoll::Epoll::new())), O_RDWR, String::from("anon_inode:[eventpoll]"))
}

/// A new timer that isn't set, of the wall clock if `wall`, with O_NONBLOCK from `flags`.
pub fn timer(flags: u64, wall: bool) -> Handle {
    new_handle(Object::Timer(alloc::boxed::Box::new(Timer::new(wall))), O_RDWR | (flags & O_NONBLOCK), String::from("anon_inode:[timerfd]"))
}

/// Do something with the timer that `fd` is. InvalidArgument if it's
/// something else.
pub fn with_timer<R>(fd: u64, f: impl FnOnce(&mut Timer) -> R) -> Result<R, Error> {
    match &mut *handle(fd)?.object.lock() {
        Object::Timer(timer) => Ok(f(timer)),
        _ => Err(Error::InvalidArgument),
    }
}

/// When a read of `fd` that waits should look again, whatever else happens.
pub fn due(fd: u64) -> Option<u64> {
    with_timer(fd, |timer| timer.status(timerfd::now()).2).ok()?
}

/// A new eventfd holding `count`, with O_NONBLOCK from `flags` and
/// EFD_SEMAPHORE if `semaphore`.
pub fn eventfd(count: u64, flags: u64, semaphore: bool) -> Handle {
    let state = EventFd { count, semaphore, events: EventCounts::default() };
    new_handle(Object::EventFd(alloc::boxed::Box::new(state)), O_RDWR | (flags & O_NONBLOCK), String::from("anon_inode:[eventfd]"))
}

/// A new file in memory only, which is called `name` in /proc/<pid>/fd.
pub fn memory_file(name: &str, may_seal: bool) -> Handle {
    let contents = Contents::Shared(Arc::new(MemoryFile::new(may_seal)));
    let file = RegularFile { path: String::new(), contents, offset: 0, readable: true, writable: true };
    new_handle(Object::File(file), O_RDWR, alloc::format!("/memfd:{name} (deleted)"))
}

/// The file in memory that `fd` is, and whether it's open for writing.
/// InvalidArgument if it's something else.
pub fn memory_file_of(fd: u64) -> Result<(Arc<MemoryFile>, bool), Error> {
    let handle = handle(fd)?;
    match &*handle.object.lock() {
        Object::File(RegularFile { contents: Contents::Shared(file), writable, .. }) => Ok((file.clone(), *writable)),
        _ => Err(Error::InvalidArgument),
    }
}

/// A description for something that's only waited for.
pub fn waitable(object: Arc<crate::waitable::Waitable>) -> Handle {
    let name = alloc::format!("anon_inode:[{}]", object.kind.name());
    new_handle(Object::Waitable(object), O_RDWR, name)
}

/// What `handle` is, if it's one of those.
pub fn waitable_of(handle: &Handle) -> Option<Arc<crate::waitable::Waitable>> {
    match &*handle.object.lock() {
        Object::Waitable(object) => Some(object.clone()),
        _ => None,
    }
}

/// A description for a socket, open for reading and writing, with
/// O_NONBLOCK from `flags`.
pub fn socket(core: Arc<crate::socket::Core>, flags: u64) -> Handle {
    let name = alloc::format!("socket:[{}]", Arc::as_ptr(&core) as u64);
    new_handle(Object::Socket(core), O_RDWR | (flags & O_NONBLOCK), name)
}

/// A description for an IPv4 socket, open for reading and writing.
pub fn inet_socket(sock: Arc<crate::net::inet::Sock>, flags: u64) -> Handle {
    let name = alloc::format!("socket:[{}]", Arc::as_ptr(&sock) as u64);
    new_handle(Object::Inet(Arc::new(crate::net::inet::SockFile::new(sock))), O_RDWR | (flags & O_NONBLOCK), name)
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

/// The socket descriptor `fd` refers to: NotOpen if it isn't open, NotASocket
/// if it isn't a socket.
pub fn socket_of(fd: u64) -> Result<Arc<crate::socket::Core>, Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Socket(core) => Ok(core.clone()),
        _ => Err(Error::NotASocket),
    }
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
        String::new(),
    )
}

/// The last part of `path` as written: "" for the root.
fn last_part(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// For a call that adds, removes or renames the entry `path` names: Busy
/// (`rename`), or `dot` (`rmdir`, `unlink`), if it ends in `.`, `..` or is
/// the root, as on Linux, where those don't name an entry of a directory.
/// rmdir of `.` is InvalidArgument, of `..` NotEmpty (its parent holds the
/// directory you're in), of `/` Busy; unlink of any of them is IsADirectory.
fn check_entry_name(path: &str, rmdir: Option<bool>) -> Result<(), Error> {
    let root = path.trim_end_matches('/').is_empty() && path.starts_with('/');
    let errno = match (last_part(path), rmdir) {
        _ if !root && !matches!(last_part(path), "." | "..") => return Ok(()),
        (_, None) => Error::Busy,
        (_, Some(false)) => Error::IsADirectory,
        _ if root => Error::Busy,
        (".", Some(true)) => Error::InvalidArgument,
        _ => Error::NotEmpty,
    };
    Err(errno)
}

/// An inode number for `path` in /proc: an FNV-1a hash, never 0.
fn inode_of(path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

/// A new file's mode: `mode`'s permission bits, less what the process's
/// umask takes away.
fn new_mode(kind: u16, mode: u64) -> u16 {
    kind | (mode as u16 & 0o7777 & !scheduler::current_umask())
}

/// Give `handle` a descriptor.
pub fn install(handle: Handle, flags: u64) -> Result<u64, Error> {
    scheduler::fd_install(handle, flags & O_CLOEXEC != 0, 0).ok_or(Error::TooManyOpen)
}

/// Open `path` as a description, without giving it a descriptor yet. If it
/// makes a file, that gets `mode`'s permissions, less the umask. A FIFO's
/// may have to wait before it counts as open (`must_wait`).
pub fn open_handle(path: &str, flags: u64, mode: u64) -> Result<Handle, Error> {
    let access = flags & O_ACCMODE;
    let writable = access == O_WRONLY || access == O_RDWR;
    let readable = access != O_WRONLY;
    let kept_flags = access | (flags & (O_APPEND | O_NONBLOCK));
    let creating = flags & O_CREAT != 0;
    let exclusive = creating && flags & O_EXCL != 0;

    let who = cred::current();
    let mut volume = fs::lock()?;
    let last = if exclusive || flags & O_NOFOLLOW != 0 { Last::Keep } else { Last::Follow };
    let walk = fs::walk(&mut volume, &who, path, last)?;
    if walk.proc {
        drop(volume); // /proc is made up from the rest of the kernel
        return open_proc(walk.path, flags, kept_flags);
    }
    let Some(number) = walk.inode else {
        if !creating {
            return Err(Error::NotFound);
        }
        if walk.slash {
            return Err(Error::IsADirectory);
        }
        let number = create(&mut volume, &who, walk.parent, &walk.name, new_mode(ext2::S_IFREG, mode), 0)?;
        let contents = Contents::Cached(cache::open(number, 0));
        let file = RegularFile { path: String::new(), contents, offset: 0, readable, writable };
        inotify::created(walk.parent, &walk.name, false);
        return Ok(inode_handle(Object::File(file), kept_flags, number, walk));
    };
    if exclusive {
        return Err(Error::AlreadyExists);
    }
    let inode = volume.inode(number)?;
    if inode.is_dir() {
        if writable || creating {
            return Err(Error::IsADirectory);
        }
        who.may(&inode, cred::READ)?;
        let entries = fs::list(&mut volume, number)?;
        let directory = Directory { path: walk.path.clone(), entries, next: 0 };
        return Ok(inode_handle(Object::Dir(directory), kept_flags, number, walk));
    }
    if flags & O_DIRECTORY != 0 || walk.slash {
        return Err(Error::NotADirectory);
    }
    if inode.is_link() {
        return Err(Error::TooManyLinksFollowed); // O_NOFOLLOW
    }
    let cut = flags & O_TRUNC != 0;
    who.may(&inode, if readable { cred::READ } else { 0 } | if writable || cut { cred::WRITE } else { 0 })?;
    let object = match inode.kind() {
        ext2::S_IFREG => {
            let cached = cache::open(number, inode.size);
            if (writable || cut) && crate::mapped::runs(&cached) {
                return Err(Error::Running);
            }
            if writable && cut {
                drop_set_ids(&mut volume, &who, number)?;
            }
            drop(volume); // the file's own lock comes first
            if writable && cut {
                cached.set_size(0)?;
            }
            Object::File(RegularFile { path: String::new(), contents: Contents::Cached(cached), offset: 0, readable, writable })
        }
        ext2::S_IFIFO => open_fifo(number, flags)?,
        ext2::S_IFCHR if TERMINALS.contains(&inode.device()) => {
            if inode.device() == CONSOLE_DEVICE && readable && flags & O_NOCTTY == 0 {
                tty::CONSOLE.opened();
            }
            Object::Console
        }
        ext2::S_IFCHR if inode.device() == DEV_TTY => match tty::controlling(scheduler::current_sid()) {
            Some(tty::Line::Console) => Object::Console,
            Some(tty::Line::Pty(terminal)) => Object::Slave(pty::Slave::open(terminal)?),
            None => return Err(Error::NothingThere),
        },
        ext2::S_IFCHR if inode.device() == pty::PTMX => Object::Master(pty::Master::new(who.user.file)?),
        ext2::S_IFCHR if let Some(device) = input::Device::numbered(inode.device()) => Object::Input(input::Reader::new(device)),
        ext2::S_IFCHR => {
            let contents = memory_device(inode.device()).ok_or(Error::NothingThere)?;
            Object::File(RegularFile { path: String::new(), contents, offset: 0, readable, writable })
        }
        _ => return Err(Error::NothingThere), // a socket, or a disk
    };
    let handle = inode_handle(object, kept_flags, number, walk);
    if writable && cut && inode.is_file() {
        handle.tell(inotify::IN_MODIFY);
    }
    Ok(handle)
}

/// Open pty `terminal`: as `path`, or by TIOCGPTPEER.
fn open_slave(terminal: Arc<tty::Terminal>, flags: u64) -> Result<Handle, Error> {
    let slave = pty::Slave::open(terminal)?;
    if flags & O_ACCMODE != O_WRONLY && flags & O_NOCTTY == 0 {
        slave.0.opened();
    }
    let name = procfs::pty_path(&slave.0);
    Ok(new_handle(Object::Slave(slave), flags & (O_ACCMODE | O_APPEND | O_NONBLOCK), name))
}

/// TIOCGPTPEER: open the terminal whose master `fd` is, without a path.
pub fn open_peer(fd: u64, flags: u64) -> Result<u64, Error> {
    let terminal = match &*handle(fd)?.object.lock() {
        Object::Master(master) => master.0.clone(),
        _ => return Err(Error::NotForThisFile),
    };
    install(open_slave(terminal, flags)?, flags)
}

/// Whether `path`, which isn't on the disk, is on a stick.
fn on_stick(path: &str) -> bool {
    path.starts_with(files::PATH)
}

/// `open_handle` for what's at `path` in /proc or /dev/pts.
fn open_proc(path: String, flags: u64, kept_flags: u64) -> Result<Handle, Error> {
    if on_stick(&path) {
        let (access, create) = (flags & O_ACCMODE, flags & O_CREAT != 0);
        let (readable, writable) = (access != O_WRONLY, access != O_RDONLY);
        let exclusive = create && flags & O_EXCL != 0;
        // Only to make sure that it's there, everybody may.
        let there = || procfs::lookup(&path).is_ok_and(|node| !node.is_dir());
        if writable || exclusive || create && !there() {
            if flags & O_DIRECTORY != 0 {
                return Err(Error::NotADirectory);
            }
            let contents = Contents::Stick(files::open(&path, create, exclusive, writable && flags & O_TRUNC != 0)?);
            let name = path.clone();
            return Ok(new_handle(Object::File(RegularFile { path, contents, offset: 0, readable, writable }), kept_flags, name));
        }
    }
    let node = procfs::lookup(&path)?;
    let node = match node {
        procfs::Node::Stick(found) if found.item.is_dir => procfs::Node::Dir(found.list()?),
        node => node,
    };
    if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
        return Err(Error::AlreadyExists);
    }
    if let procfs::Node::Terminal(terminal) = node {
        if flags & O_DIRECTORY != 0 {
            return Err(Error::NotADirectory);
        }
        let access = flags & O_ACCMODE;
        let want = if access != O_WRONLY { cred::READ } else { 0 } | if access != O_RDONLY { cred::WRITE } else { 0 };
        cred::current().may(&terminal.pty().ok_or(Error::NotFound)?.node(), want)?;
        return open_slave(terminal, flags);
    }
    if flags & O_ACCMODE != O_RDONLY {
        return Err(Error::AccessDenied);
    }
    let name = path.clone();
    Ok(match node {
        procfs::Node::Disk(_) if flags & O_DIRECTORY != 0 => return Err(Error::NotADirectory),
        procfs::Node::Disk(_) if !cred::current().capable(cred::CAP_DAC_READ_SEARCH) => return Err(Error::AccessDenied),
        procfs::Node::Disk(place) => {
            let contents = Contents::Disk(place);
            new_handle(Object::File(RegularFile { path, contents, offset: 0, readable: true, writable: false }), kept_flags, name)
        }
        // Followed already, unless O_NOFOLLOW said not to.
        procfs::Node::Link(_) | procfs::Node::Terminal(_) => return Err(Error::TooManyLinksFollowed),
        procfs::Node::Dir(entries) => {
            let dot = |name: &str, path: &str| fs::DirEntry { name: String::from(name), inode: inode_of(path), kind: ext2::S_IFDIR };
            let mut all = alloc::vec![dot(".", &path), dot("..", &path[..path.rfind('/').unwrap_or(0)])];
            all.extend(entries.into_iter().map(|entry| {
                let inode = match entry.inode {
                    0 => inode_of(&alloc::format!("{path}/{}", entry.name)),
                    known => known,
                };
                fs::DirEntry { inode, ..entry }
            }));
            new_handle(Object::Dir(Directory { path, entries: all, next: 0 }), kept_flags, name)
        }
        procfs::Node::Stick(_) if flags & O_DIRECTORY != 0 => return Err(Error::NotADirectory),
        procfs::Node::Stick(found) => {
            let contents = Contents::Stick(found.open()?);
            new_handle(Object::File(RegularFile { path, contents, offset: 0, readable: true, writable: false }), kept_flags, name)
        }
        procfs::Node::File(_) if flags & O_DIRECTORY != 0 => return Err(Error::NotADirectory),
        procfs::Node::File(data) => {
            let contents = Contents::Memory(data);
            new_handle(Object::File(RegularFile { path, contents, offset: 0, readable: true, writable: false }), kept_flags, name)
        }
    })
}

/// Make `name` in directory `parent`, belonging to `who`: AccessDenied if `who`
/// may not write there.
fn create(volume: &mut Locked, who: &Credentials, parent: u32, name: &str, mut mode: u16, device: u64) -> Result<u32, Error> {
    let directory = volume.inode(parent)?;
    who.may(&directory, cred::WRITE | cred::EXECUTE)?;
    // A program that would run as the directory's group isn't for others
    // to make.
    let set_group = ext2::S_ISGID | 0o010;
    if directory.mode & ext2::S_ISGID != 0
        && mode & ext2::S_IFMT != ext2::S_IFDIR
        && mode & set_group == set_group
        && !who.in_group(directory.gid)
        && !who.capable(cred::CAP_FSETID)
    {
        mode &= !ext2::S_ISGID;
    }
    volume.create(parent, name.as_bytes(), mode, device, (who.user.file, who.group.file))
}

/// `who` is about to change what's in file `number`: it's not the program
/// it was, so it loses its set-user-ID and set-group-ID bits.
fn drop_set_ids(volume: &mut Locked, who: &Credentials, number: u32) -> Result<(), Error> {
    if who.capable(cred::CAP_FSETID) {
        return Ok(());
    }
    let inode = volume.inode(number)?;
    let mode = who.without_set_ids(&inode);
    if mode != inode.mode { volume.update(number, |inode| inode.mode = mode) } else { Ok(()) }
}

/// The regular file at `path`, for the kernel's own use: AccessDenied if it's
/// something else, or can't be read.
pub fn open_inode(path: &str) -> Result<Arc<cache::Inode>, Error> {
    open_for(path, cred::READ).map(|(cached, ..)| cached)
}

/// The program at `path`, for `execve`, its inode, which may say to run it as
/// its owner, and its path without links: AccessDenied if it's no regular file, or not to be run.
pub fn open_program(path: &str) -> Result<(Arc<cache::Inode>, Inode, String), Error> {
    open_for(path, cred::EXECUTE)
}

fn open_for(path: &str, want: u16) -> Result<(Arc<cache::Inode>, Inode, String), Error> {
    let mut volume = fs::lock()?;
    let who = cred::current();
    let (walk, found) = find(&mut volume, &who, path, Last::Follow)?;
    let (number, inode) = found.ok_or(Error::AccessDenied)?; // nothing in /proc can be run
    if !inode.is_file() {
        return Err(Error::AccessDenied);
    }
    who.may(&inode, want)?;
    Ok((cache::open(number, inode.size), inode, walk.path))
}

fn handle(fd: u64) -> Result<Handle, Error> {
    scheduler::fd_get(fd).ok_or(Error::NotOpen)
}

/// Whether descriptor `fd` is non-blocking (O_NONBLOCK).
pub fn nonblocking(fd: u64) -> bool {
    scheduler::fd_get(fd).is_some_and(|h| *h.flags.lock() & O_NONBLOCK != 0)
}

/// read(fd, buf): fills `buf` from the current position. `Error::MustWait` if
/// nothing's available yet (an empty pipe, or the keyboard).
pub fn read(fd: u64, buf: &mut [u8]) -> Result<usize, Error> {
    let handle = handle(fd)?;
    let access = *handle.flags.lock() & O_ACCMODE;
    let mut object = handle.object.lock();
    match &mut *object {
        _ if access == O_WRONLY => Err(Error::NotOpen),
        // Just what's ready: `read` itself goes to the terminal directly,
        // to apply VTIME's timer from when it began.
        Object::Console | Object::Slave(_) => {
            let terminal = line_of(&object).ok_or(Error::NotForThisFile)?;
            match terminal.read(buf, crate::time::uptime_nanos(), false) {
                tty::Read::Done(count) => Ok(count),
                tty::Read::Wait(_) => Err(Error::MustWait),
            }
        }
        Object::Master(master) => master.read(buf),
        Object::File(f) if f.readable => {
            let count = match &mut f.contents {
                Contents::Cached(inode) => inode.read(f.offset as u64, buf)?,
                Contents::Shared(file) => file.read(f.offset as u64, buf),
                Contents::Memory(data) | Contents::Wifi(data) => {
                    let start = f.offset.min(data.len());
                    let count = (data.len() - start).min(buf.len());
                    buf[..count].copy_from_slice(&data[start..start + count]);
                    count
                }
                Contents::Disk(place) => place.read(f.offset as u64, buf)?,
                Contents::Stick(file) => file.read(f.offset as u64, buf)?,
                Contents::Screen(_) => return Err(Error::InvalidArgument),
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
        Object::File(_) | Object::PipeWrite(_) => Err(Error::NotOpen),
        Object::Dir(_) => Err(Error::IsADirectory),
        // No read operation: InvalidArgument, as Linux's `vfs_read`. Sockets are
        // read through src/socket.rs.
        Object::Epoll(_) | Object::Waitable(_) | Object::Socket(_) | Object::Inet(_) => Err(Error::InvalidArgument),
        Object::Inotify(instance) => instance.read(buf)?.ok_or(Error::MustWait),
        Object::Input(reader) => reader.read(buf)?.ok_or(Error::MustWait),
        // As Linux's `eventfd_read`: 8 bytes, the count (or 1 for a
        // semaphore), taken from it; nothing to take waits.
        Object::EventFd(event) => {
            if buf.len() < 8 {
                return Err(Error::InvalidArgument);
            }
            if event.count == 0 {
                return Err(Error::MustWait);
            }
            let value = if event.semaphore { 1 } else { event.count };
            event.count -= value;
            event.events.output += 1;
            buf[..8].copy_from_slice(&value.to_le_bytes());
            scheduler::wake(event.channel()); // room for a waiting writer
            Ok(8)
        }
        // How often it was due, in 8 bytes too.
        Object::Timer(timer) => {
            if buf.len() < 8 {
                return Err(Error::InvalidArgument);
            }
            let count = timer.take(timerfd::now()).ok_or(Error::MustWait)?;
            buf[..8].copy_from_slice(&count.to_le_bytes());
            Ok(8)
        }
        Object::PipeRead(end) | Object::PipeBoth(end, _) => {
            let count = {
                let mut pipe = end.pipe.buffer.lock();
                if pipe.bytes.is_empty() {
                    // Empty: end of data once every writer has gone.
                    return if pipe.writers == 0 { Ok(0) } else { Err(Error::MustWait) };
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

/// What `write` did.
pub enum Written {
    Count(usize),
    /// Nothing: it's a terminal. The caller sees to job control, which may
    /// stop it, and then uses `write_terminal`.
    ToTerminal,
}

/// Write to the terminal `fd` is. `None` for the console: the caller prints
/// it (printing from under a description's lock isn't wanted).
/// `Error::MustWait` while Ctrl+S holds output back.
pub fn write_terminal(fd: u64, data: &[u8]) -> Result<Option<usize>, Error> {
    let terminal = terminal_of(fd)?;
    if terminal.stopped() && !terminal.hung_up() {
        return Err(Error::MustWait);
    }
    let Some(pty) = terminal.pty() else { return Ok(None) };
    let count = pty.show(&terminal.termios(), data)?;
    scheduler::wake(terminal.channel());
    Ok(Some(count))
}

/// Read from the terminal `fd` is: see `tty::Terminal::read`.
pub fn read_terminal(fd: u64, buf: &mut [u8], started: u64, nonblocking: bool) -> Result<tty::Read, Error> {
    Ok(terminal_of(fd)?.read(buf, started, nonblocking))
}

fn line_of(object: &Object) -> Option<tty::Line> {
    match object {
        Object::Console => Some(tty::Line::Console),
        Object::Slave(slave) => Some(tty::Line::Pty(slave.0.clone())),
        _ => None,
    }
}

/// The terminal `fd` is: NotOpen if it's not open, NotForThisFile if it's no
/// terminal. A pty's master isn't one here.
pub fn terminal_of(fd: u64) -> Result<tty::Line, Error> {
    line_of(&handle(fd)?.object.lock()).ok_or(Error::NotForThisFile)
}

/// The terminal `fd` is about, for `ioctl`, and whether it's the master:
/// most of what's asked of that is about the terminal.
pub fn terminal_behind(fd: u64) -> Result<(tty::Line, bool), Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Master(master) => Ok((tty::Line::Pty(master.0.clone()), true)),
        other => line_of(other).map(|line| (line, false)).ok_or(Error::NotForThisFile),
    }
}

/// write(fd, data): writes at the current position (or the end, for a file
/// opened with O_APPEND), growing the file as needed. NoReader if nobody's
/// left to read a pipe. `Error::MustWait` if a pipe is full, or if `data` is
/// at most PIPE_BUF bytes and doesn't all fit: those go in whole or not
/// at all, as on Linux. A longer write puts in what fits.
pub fn write(fd: u64, data: &[u8]) -> Result<Written, Error> {
    let handle = handle(fd)?;
    let flags = *handle.flags.lock();
    if flags & O_ACCMODE == O_RDONLY {
        return Err(Error::NotOpen);
    }
    let mut object = handle.object.lock();
    match &mut *object {
        Object::Console | Object::Slave(_) => Ok(Written::ToTerminal),
        Object::Master(master) => master.write(data).map(Written::Count),
        Object::File(RegularFile { contents: Contents::Stick(file), offset, writable: true, .. }) => {
            let at = (flags & O_APPEND == 0).then_some(*offset as u64);
            let (count, end) = file.write(at, data)?;
            *offset = end as usize;
            Ok(Written::Count(count))
        }
        Object::File(f) if f.writable => {
            if let Contents::Shared(file) = &f.contents {
                if flags & O_APPEND != 0 {
                    f.offset = file.size() as usize;
                }
                let count = file.write(f.offset as u64, data)?;
                f.offset += count;
                return Ok(Written::Count(count));
            }
            let Contents::Cached(inode) = &f.contents else {
                match f.contents {
                    Contents::Random { .. } => crate::random::mix(data),
                    Contents::Wifi(_) => crate::net::wifi::control::write(data)?,
                    Contents::Screen(_) => return Err(Error::InvalidArgument),
                    _ => {}
                }
                return Ok(Written::Count(data.len())); // a device
            };
            crate::behind::pace();
            if flags & O_APPEND != 0 {
                f.offset = inode.size() as usize;
            }
            // A write that would go past the longest a file can be writes
            // what fits, and one starting there is FileTooLarge.
            let offset = f.offset as u64;
            let limit = fs::lock()?.max_file_size();
            if offset >= limit && !data.is_empty() {
                return Err(Error::FileTooLarge);
            }
            let data = &data[..data.len().min((limit - offset.min(limit)) as usize)];
            let who = cred::current();
            if !data.is_empty() && !who.capable(cred::CAP_FSETID) {
                drop_set_ids(&mut fs::lock()?, &who, inode.number())?;
            }
            let count = inode.write(offset, data)?;
            f.offset += count;
            Ok(Written::Count(count))
        }
        Object::PipeWrite(end) | Object::PipeBoth(_, end) => {
            let mut pipe = end.pipe.buffer.lock();
            if pipe.readers == 0 {
                return Err(Error::NoReader);
            }
            let room = PIPE_CAPACITY - pipe.bytes.len();
            if room == 0 || (data.len() <= PIPE_BUF && room < data.len()) {
                return Err(Error::MustWait);
            }
            let count = room.min(data.len());
            pipe.bytes.extend(&data[..count]);
            pipe.events.input += 1;
            drop(pipe);
            scheduler::wake(end.channel()); // data for a waiting reader
            Ok(Written::Count(count))
        }
        Object::Epoll(_) | Object::Waitable(_) => Err(Error::InvalidArgument),
        // Only TCP: what sendfile is used with.
        Object::Inet(sock) if sock.sock().is_stream() => match crate::net::tcp::write(sock.sock(), data)? {
            Some(count) => Ok(Written::Count(count)),
            None => Err(Error::MustWait),
        },
        // As Linux's `eventfd_write`: exactly 8 bytes, a value added to
        // the count, waiting while it would reach u64::MAX, which can't be
        // added.
        Object::EventFd(event) => {
            let Ok(bytes) = <[u8; 8]>::try_from(data) else { return Err(Error::InvalidArgument) };
            let value = u64::from_le_bytes(bytes);
            if value == u64::MAX {
                return Err(Error::InvalidArgument);
            }
            if u64::MAX - event.count <= value {
                return Err(Error::MustWait);
            }
            event.count += value;
            event.events.input += 1;
            scheduler::wake(event.channel()); // a waiting reader
            Ok(Written::Count(8))
        }
        Object::Timer(_) => Err(Error::InvalidArgument),
        _ => Err(Error::NotOpen),
    }
}

/// Whether `sendfile` can read from `fd`: files can, and what they come from
/// in small pieces, as they arrive, can't. NotOpen if it's not open to read.
pub fn can_sendfile(fd: u64) -> Result<bool, Error> {
    let handle = handle(fd)?;
    if *handle.flags.lock() & O_ACCMODE == O_WRONLY {
        return Err(Error::NotOpen);
    }
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::File(_)))
}

/// lseek(fd, offset, whence): SEEK_SET (0), SEEK_CUR (1) or SEEK_END (2).
pub fn lseek(fd: u64, offset: i64, whence: u64) -> Result<u64, Error> {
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
        Object::Epoll(_) | Object::Waitable(_) | Object::EventFd(_) | Object::Timer(_) | Object::Inotify(_) | Object::Input(_) => return Ok(0),
        _ => return Err(Error::NoPosition),
    };
    let base = match whence {
        0 => 0,
        1 => *position as i64,
        2 => length as i64,
        _ => return Err(Error::InvalidArgument),
    };
    let target = base.checked_add(offset).filter(|t| *t >= 0).ok_or(Error::InvalidArgument)?;
    *position = target as usize;
    // Rewinding a directory looks at it afresh.
    if let Object::Dir(d) = &mut *object
        && target == 0
        && let Ok(entries) = list_again(&d.path, handle.inode)
    {
        d.entries = entries;
    }
    Ok(target as u64)
}

/// What's in the directory at `path` now, if it's still inode `inode`.
fn list_again(path: &str, inode: u32) -> Result<Vec<fs::DirEntry>, Error> {
    let mut volume = fs::lock()?;
    let path = fs::as_seen(path).ok_or(Error::NotFound)?;
    match fs::walk(&mut volume, &cred::current(), &path, Last::Name)?.inode {
        Some(number) if number == inode => fs::list(&mut volume, number),
        _ => Err(Error::NotFound),
    }
}

/// One directory entry, as `getdents` hands it out.
pub struct DirEntryOut {
    pub entry: fs::DirEntry,
    /// Where the entry after it is (its index), for `d_off`: what `lseek`
    /// takes to go on from there.
    pub next: u64,
}

/// The next entries of directory `fd`, as many as `fits` accepts (it's
/// called with each candidate and says whether there's room). Returns them
/// and advances past them; an empty result means the end.
pub fn read_dir(fd: u64, mut fits: impl FnMut(&str) -> bool) -> Result<Vec<DirEntryOut>, Error> {
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    let Object::Dir(d) = &mut *object else { return Err(Error::NotADirectory) };
    let mut out = Vec::new();
    while let Some(entry) = d.entries.get(d.next) {
        if !fits(&entry.name) {
            break;
        }
        d.next += 1;
        out.push(DirEntryOut { entry: entry.clone(), next: d.next as u64 });
    }
    Ok(out)
}

/// The absolute path of the directory open as `fd`, for the `*at` calls
/// and `fchdir`. NotADirectory for any other kind of descriptor. It's the path
/// the directory was opened by: renaming the directory while it's open
/// leaves this pointing at the old name.
pub fn directory_path(fd: u64) -> Result<String, Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        // Outside its root (opened before `chroot`), there's no path to it.
        Object::Dir(d) => fs::as_seen(&d.path).ok_or(Error::NotFound),
        _ => Err(Error::NotADirectory),
    }
}

/// stat for an open descriptor.
pub fn fstat(fd: u64) -> Result<Stat, Error> {
    let handle = handle(fd)?;
    if handle.inode != 0 {
        let mut volume = fs::lock()?;
        let inode = volume.inode(handle.inode)?;
        return Ok(Stat::of(handle.inode, &inode, volume.block_size()));
    }
    if matches!(&*handle.object.lock(), Object::Console) {
        return stat("/dev/tty1", true); // what a process has from the start
    }
    let object = handle.object.lock();
    Ok(match &*object {
        Object::File(RegularFile { path, contents: Contents::Stick(file), .. }) => Stat::stick(path, &file.item()?, file.device()),
        // (It has no name.)
        Object::File(RegularFile { contents: Contents::Shared(file), .. }) => {
            let (size, sectors) = (file.size(), file.taken() / 512);
            Stat { links: 0, size, sectors, ..Stat::other(ext2::S_IFREG | 0o777, file.number) }
        }
        Object::File(f) => Stat::proc(&f.path, false),
        // (The same as `stat` says, which programs compare.)
        Object::Dir(d) => procfs::lookup(&d.path).map_or_else(|_| Stat::proc(&d.path, true), |node| Stat::node(&d.path, &node)),
        Object::Slave(slave) => slave.0.pty().map(Stat::pty).ok_or(Error::DeviceFailed)?,
        Object::Console | Object::Master(_) => return Err(Error::DeviceFailed), // dealt with above
        Object::PipeRead(end) | Object::PipeWrite(end) | Object::PipeBoth(end, _) => {
            Stat::other(ext2::S_IFIFO | 0o600, Arc::as_ptr(&end.pipe) as u64)
        }
        // Linux's "anonymous inode", the same one for all, with no type.
        Object::Epoll(_) | Object::Waitable(_) | Object::EventFd(_) | Object::Timer(_) | Object::Inotify(_) | Object::Input(_) => Stat::other(0o600, 3),
        Object::Socket(core) => Stat::other(ext2::S_IFSOCK | 0o777, Arc::as_ptr(core) as u64),
        Object::Inet(sock) => Stat::other(ext2::S_IFSOCK | 0o777, Arc::as_ptr(sock.sock()) as u64),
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
    /// then fails with NoReader.
    pub error: bool,
    /// POLLRDHUP: a socket whose reading is shut (by its peer's writing
    /// side, or itself).
    pub read_hung_up: bool,
    /// How many times it has had new data or room, for edge-triggered
    /// epoll. Zero for files, which are always ready.
    pub events: EventCounts,
    /// It'll be readable then (nanoseconds since boot) without anybody
    /// waking those who wait for it: a timer. They have to look again.
    pub due: Option<u64>,
}

/// The earlier of two times to look again, where None is never.
pub fn sooner(one: Option<u64>, other: Option<u64>) -> Option<u64> {
    one.into_iter().chain(other).min()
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
            readable: tty::CONSOLE.readable(),
            writable: !tty::CONSOLE.stopped(),
            events: EventCounts { input: tty::CONSOLE.input_events(), output: 0 },
            ..status
        },
        Object::Slave(slave) => {
            let (terminal, pty) = (&slave.0, slave.0.pty());
            let events = EventCounts { input: terminal.input_events(), output: pty.map_or(0, |pty| pty.output_drained()) };
            match terminal.hung_up() {
                // Everything, as Linux's `hung_up_tty_poll`.
                true => PollStatus {
                    readable: true,
                    writable: true,
                    hung_up: true,
                    error: true,
                    events: EventCounts { input: events.input + 1, output: events.output + 1 },
                    ..status
                },
                false => PollStatus {
                    readable: terminal.readable(),
                    writable: !terminal.stopped() && pty.is_some_and(|pty| pty.has_room()),
                    events,
                    ..status
                },
            }
        }
        Object::Master(master) => master.poll_status(),
        // /dev/random polls readable once the generator is ready (it
        // always is) and never writable; everything else has no poll of
        // its own, and is both.
        Object::File(RegularFile { contents: Contents::Random { blocking: true }, .. }) => {
            PollStatus { readable: true, ..status }
        }
        Object::File(_) | Object::Dir(_) => PollStatus { readable: true, writable: true, ..status },
        Object::PipeRead(end) => {
            let pipe = end.pipe.buffer.lock();
            // A FIFO nobody has written to yet isn't hung up, just empty.
            let hung_up = pipe.writers == 0 && pipe.writer_opens != end.others_before;
            PollStatus { readable: !pipe.bytes.is_empty(), hung_up, events: pipe.events, ..status }
        }
        Object::PipeBoth(end, _) => {
            let pipe = end.pipe.buffer.lock();
            let (readable, writable) = (!pipe.bytes.is_empty(), pipe.bytes.len() < PIPE_CAPACITY);
            PollStatus { readable, writable, events: pipe.events, ..status }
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
        Object::Inotify(instance) => {
            let (readable, events) = instance.status();
            PollStatus { readable, writable: false, events, ..status }
        }
        Object::Input(reader) => {
            let (readable, events) = reader.status();
            PollStatus { readable, events, ..status }
        }
        Object::Timer(timer) => {
            let (readable, events, due) = timer.status(timerfd::now());
            PollStatus { readable, events, due, ..status }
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
        // Only for Windows programs, which don't wait for it like this.
        Object::Waitable(_) => status,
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
/// regular file, what's left after the position. NotForThisFile for a directory
/// or a device (/dev/null, /dev/zero).
pub fn bytes_ready(fd: u64) -> Result<usize, Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::Console => Ok(tty::CONSOLE.bytes_ready()),
        Object::Slave(slave) if slave.0.hung_up() => Err(Error::DeviceFailed),
        Object::Slave(slave) => Ok(slave.0.bytes_ready()),
        Object::Master(master) => Ok(master.bytes_ready()),
        Object::PipeRead(end) | Object::PipeWrite(end) | Object::PipeBoth(end, _) => Ok(end.pipe.buffer.lock().bytes.len()),
        Object::File(f) => Ok(match &f.contents {
            Contents::Cached(inode) => (inode.size() as usize).saturating_sub(f.offset),
            Contents::Memory(data) => data.len().saturating_sub(f.offset),
            Contents::Shared(file) => (file.size() as usize).saturating_sub(f.offset),
            Contents::Stick(file) => (file.item()?.size as usize).saturating_sub(f.offset),
            // Linux's FIONREAD only answers for regular files, leaving the
            // rest to the device: /dev/null and /dev/zero have no ioctl
            // (NotForThisFile), and the random devices' say InvalidArgument.
            Contents::Null | Contents::Zero | Contents::Wifi(_) | Contents::Screen(_) | Contents::Disk(_) => return Err(Error::NotForThisFile),
            Contents::Random { .. } => return Err(Error::InvalidArgument),
        }),
        Object::Socket(core) => Ok(crate::socket::bytes_ready(core)),
        Object::Inet(sock) => crate::net::inet::bytes_ready(sock.sock()),
        Object::Inotify(instance) => Ok(instance.bytes_ready()),
        Object::Dir(_) | Object::Epoll(_) | Object::Waitable(_) | Object::EventFd(_) | Object::Timer(_) | Object::Input(_) => Err(Error::NotForThisFile),
    }
}

/// SIOCOUTQ: how much a socket has sent that isn't acknowledged. None if
/// `fd` isn't an IPv4 socket.
pub fn bytes_unsent(fd: u64) -> Option<Result<usize, Error>> {
    inet_of(fd).map(|sock| crate::net::inet::bytes_unsent(sock.sock()))
}

/// Whether `fd` is a pipe (either end), for F_GETPIPE_SZ.
pub fn is_pipe(fd: u64) -> Result<bool, Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::PipeRead(_) | Object::PipeWrite(_) | Object::PipeBoth(..)))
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
        Object::Slave(pty::Slave(terminal)) | Object::Master(pty::Master(terminal)) => push(terminal.channel()),
        Object::PipeRead(end) | Object::PipeWrite(end) | Object::PipeBoth(end, _) => push(end.channel()),
        Object::EventFd(event) => push(event.channel()),
        Object::Timer(timer) => push(timer.channel()),
        Object::Inotify(instance) => push(instance.channel()),
        Object::Input(reader) => push(reader.channel()),
        Object::Epoll(epoll) => epoll.channels(push),
        Object::Waitable(_) => {}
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
pub fn is_random_device(fd: u64) -> Result<bool, Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    Ok(matches!(&*object, Object::File(RegularFile { contents: Contents::Random { .. }, .. })))
}

/// The keyboard or mouse, or the screen, that `fd` is, for their ioctls.
pub enum DrawingDevice {
    Input(Arc<input::Reader>),
    Screen(crate::display::Screen),
}

pub fn drawing_device(fd: u64) -> Option<DrawingDevice> {
    match &*scheduler::fd_get(fd)?.object.lock() {
        Object::Input(reader) => Some(DrawingDevice::Input(reader.clone())),
        Object::File(RegularFile { contents: Contents::Screen(screen), .. }) => Some(DrawingDevice::Screen(*screen)),
        _ => None,
    }
}

/// What's at `path` on the disk: NotFound if nothing is, NotADirectory if it's no
/// directory but the path ends in a slash. `None` if it's in /proc, with
/// its path there.
fn find(volume: &mut Locked, who: &Credentials, path: &str, last: Last) -> Result<(Walk, Option<(u32, Inode)>), Error> {
    let walk = fs::walk(volume, who, path, last)?;
    if walk.proc {
        return Ok((walk, None));
    }
    let number = walk.inode.ok_or(Error::NotFound)?;
    let inode = volume.inode(number)?;
    if walk.slash && !inode.is_dir() {
        return Err(Error::NotADirectory);
    }
    Ok((walk, Some((number, inode))))
}

/// The inode at `path`, for a call that changes it: NotPermitted in /proc.
fn find_inode(volume: &mut Locked, who: &Credentials, path: &str, last: Last) -> Result<(fs::Walk, u32, Inode), Error> {
    match find(volume, who, path, last)? {
        (walk, Some((number, inode))) => Ok((walk, number, inode)),
        (walk, None) => {
            procfs::lookup(&walk.path)?;
            Err(Error::NotPermitted)
        }
    }
}

/// `follow` as `Last`: whether a call sees through a symbolic link.
fn last(follow: bool) -> Last {
    if follow { Last::Follow } else { Last::Keep }
}

/// stat for a path; for the link itself if it's a symbolic link and not
/// `follow` (lstat).
pub fn stat(path: &str, follow: bool) -> Result<Stat, Error> {
    let mut volume = fs::lock()?;
    match find(&mut volume, &cred::current(), path, last(follow))? {
        (_, Some((number, inode))) => Ok(Stat::of(number, &inode, volume.block_size())),
        (walk, None) => {
            drop(volume);
            let node = procfs::lookup(&walk.path)?;
            if walk.slash && !node.is_dir() {
                return Err(Error::NotADirectory);
            }
            Ok(Stat::node(&walk.path, &node))
        }
    }
}

/// The name in directory `directory` that's `name` but for its capitals, if
/// there is one. If it can't be listed, there's none to be seen.
pub fn look_alike(directory: &str, name: &str) -> Result<Option<String>, Error> {
    // One for one, as Windows does it: `ß` isn't `SS`.
    fn capital(c: char) -> char {
        let mut capitals = c.to_uppercase();
        match (capitals.next(), capitals.next()) {
            (Some(capital), None) => capital,
            _ => c,
        }
    }
    let who = cred::current();
    let mut volume = fs::lock()?;
    let entries = match find(&mut volume, &who, directory, Last::Follow)? {
        (_, Some((_, inode))) if !inode.is_dir() => return Err(Error::NotADirectory),
        (_, Some((number, inode))) => match who.may(&inode, cred::READ) {
            Ok(()) => fs::list(&mut volume, number)?,
            Err(_) => return Ok(None),
        },
        (walk, None) => {
            drop(volume);
            match procfs::lookup(&walk.path)? {
                procfs::Node::Dir(entries) => entries,
                procfs::Node::Stick(found) => found.list()?,
                _ => return Err(Error::NotADirectory),
            }
        }
    };
    let same = |entry: &fs::DirEntry| entry.name.chars().map(capital).eq(name.chars().map(capital));
    Ok(entries.into_iter().find(same).map(|entry| entry.name))
}

/// access(path, mode): whether the file can be read (4), written (2) and
/// run (1), as `mode` asks: by the real user, unless `effective`
/// (AT_EACCESS).
pub fn access(path: &str, mode: u64, follow: bool, effective: bool) -> Result<(), Error> {
    if mode & !7 != 0 {
        return Err(Error::InvalidArgument);
    }
    let who = if effective { cred::current() } else { cred::current().as_real() };
    let mut volume = fs::lock()?;
    match find(&mut volume, &who, path, last(follow))? {
        (_, Some((_, inode))) => who.may(&inode, mode as u16),
        (walk, None) => {
            drop(volume);
            let node = procfs::lookup(&walk.path)?;
            let mode = mode as u16;
            if let procfs::Node::Terminal(terminal) = &node {
                return who.may(&terminal.pty().ok_or(Error::NotFound)?.node(), mode);
            }
            // Not even root can write on a stick.
            if mode & cred::WRITE != 0 && walk.path.starts_with(files::PATH) {
                return Err(Error::ReadOnly);
            }
            let is_dir = node.is_dir();
            let refused = (mode & cred::WRITE != 0 && !who.capable(cred::CAP_DAC_OVERRIDE)) || (mode & cred::EXECUTE != 0 && !is_dir);
            if refused { Err(Error::AccessDenied) } else { Ok(()) }
        }
    }
}

/// The inode number of the socket file at `path`, for `connect`, which has
/// to be able to write to it. ConnectionRefused if it isn't a socket.
pub fn socket_file(path: &str) -> Result<u32, Error> {
    let mut volume = fs::lock()?;
    let who = cred::current();
    let (_, found) = find(&mut volume, &who, path, Last::Follow)?;
    let (number, inode) = found.ok_or(Error::ConnectionRefused)?;
    who.may(&inode, cred::WRITE)?;
    if inode.kind() == ext2::S_IFSOCK { Ok(number) } else { Err(Error::ConnectionRefused) }
}

/// If `path` isn't on the disk but in /proc or /dev/pts, where, for
/// `statfs`.
pub fn made_up_path(path: &str) -> Result<Option<String>, Error> {
    let mut volume = fs::lock()?;
    let walk = find(&mut volume, &cred::current(), path, Last::Follow)?.0;
    Ok(walk.proc.then_some(walk.path))
}

/// Where the symbolic link at `path` points: InvalidArgument if it isn't one.
pub fn read_link(path: &str) -> Result<Vec<u8>, Error> {
    let mut volume = fs::lock()?;
    match find(&mut volume, &cred::current(), path, Last::Keep)? {
        (_, Some((number, _))) => volume.read_link(number),
        (walk, None) => {
            match procfs::lookup(&walk.path)? {
                procfs::Node::Link(target) => Ok(target.into_bytes()),
                _ => Err(Error::InvalidArgument),
            }
        }
    }
}

/// A length for `truncate`/`ftruncate` (an `off_t`, so negative if its top
/// bit is set): InvalidArgument if negative, FileTooLarge past what a file can hold.
fn check_length(length: u64) -> Result<(), Error> {
    if (length as i64) < 0 {
        Err(Error::InvalidArgument)
    } else if length > fs::lock()?.max_file_size() {
        Err(Error::FileTooLarge)
    } else {
        Ok(())
    }
}

/// ftruncate(fd, length): cut the file down (or extend it with zeros) to
/// `length` bytes. The position stays where it was.
pub fn truncate(fd: u64, length: u64) -> Result<(), Error> {
    check_length(length)?;
    let handle = handle(fd)?;
    let mut object = handle.object.lock();
    match &mut *object {
        Object::File(f) if f.writable => match &f.contents {
            Contents::Cached(inode) => {
                drop_set_ids(&mut fs::lock()?, &cred::current(), inode.number())?;
                inode.set_size(length)?;
                handle.tell(inotify::IN_MODIFY);
                Ok(())
            }
            Contents::Shared(file) => file.set_size(length),
            Contents::Stick(file) => file.set_size(length),
            // Not a regular file: InvalidArgument, as Linux's `do_ftruncate`.
            Contents::Memory(_) => Ok(()),
            _ => Err(Error::InvalidArgument),
        },
        Object::Dir(_) => Err(Error::IsADirectory),
        _ => Err(Error::InvalidArgument),
    }
}

/// fallocate(fd, mode, offset, length): Linux's checks, then NotSupported,
/// which is what its ext2 says too: programs ask for the space, and do
/// without if it can't be had (Go's linker, musl's `posix_fallocate`).
pub fn fallocate(fd: u64, mode: u64, offset: u64, length: u64) -> Result<i64, Error> {
    const KEEP_SIZE: u32 = 0x01;
    const PUNCH_HOLE: u32 = 0x02;
    let handle = handle(fd)?;
    if (offset as i64) < 0 || length as i64 <= 0 {
        return Err(Error::InvalidArgument);
    }
    // Punching a hole must keep the size; the other modes need nothing
    // said here, as they aren't supported either way.
    if mode as u32 & !(KEEP_SIZE | PUNCH_HOLE) != 0 || mode as u32 == PUNCH_HOLE {
        return Err(Error::NotSupported);
    }
    if *handle.flags.lock() & O_ACCMODE == O_RDONLY {
        return Err(Error::NotOpen);
    }
    let object = handle.object.lock();
    match &*object {
        Object::File(f) if f.contents.device().is_none() => {}
        Object::PipeRead(_) | Object::PipeWrite(_) | Object::PipeBoth(..) => return Err(Error::NoPosition),
        Object::Dir(_) => return Err(Error::IsADirectory),
        _ => return Err(Error::NoSuchDevice),
    }
    if (offset as i64).checked_add(length as i64).is_none() {
        return Err(Error::FileTooLarge);
    }
    Err(Error::NotSupported)
}

/// truncate(path, length): `ftruncate` on a file by name.
pub fn truncate_path(path: &str, length: u64) -> Result<(), Error> {
    check_length(length)?;
    let (cached, walk) = {
        let mut volume = fs::lock()?;
        let who = cred::current();
        let walk = fs::walk(&mut volume, &who, path, Last::Follow)?;
        if walk.proc && on_stick(&walk.path) {
            drop(volume);
            return files::open(&walk.path, false, false, false)?.set_size(length);
        }
        let (walk, number, inode) = find_inode(&mut volume, &who, path, Last::Follow)?;
        match inode.kind() {
            ext2::S_IFREG => {}
            ext2::S_IFDIR => return Err(Error::IsADirectory),
            _ => return Err(Error::InvalidArgument),
        }
        who.may(&inode, cred::WRITE)?;
        let cached = cache::open(number, inode.size);
        if crate::mapped::runs(&cached) {
            return Err(Error::Running);
        }
        drop_set_ids(&mut volume, &who, number)?;
        (cached, walk)
    };
    cached.set_size(length)?;
    inotify::named(walk.parent, &walk.name, cached.number(), inotify::IN_MODIFY, false);
    Ok(())
}

// ------------------------------------------------------------------
// Changing what `stat` reports.
// ------------------------------------------------------------------

/// What a call that changes an inode names it by.
#[derive(Clone, Copy)]
pub enum Target<'a> {
    /// A path, and whether to follow a symbolic link at its end.
    Path(&'a str, bool),
    Descriptor(u64),
}

/// Change `target`'s inode with `f`, if `allowed`, and say it changed now;
/// and tell inotify it was `event`.
/// Things that aren't on the disk only have to be there: nothing is kept
/// about them.
fn change(
    target: Target,
    event: u32,
    allowed: impl FnOnce(&Credentials, &Inode) -> Result<(), Error>,
    f: impl FnOnce(&Credentials, &mut Inode),
) -> Result<(), Error> {
    let who = cred::current();
    let (mut volume, number, place) = match target {
        Target::Path(path, follow) => {
            let mut volume = fs::lock()?;
            match find(&mut volume, &who, path, last(follow))? {
                (walk, Some((number, _))) => (volume, number, inotify::place(walk.parent, &walk.name)),
                (walk, None) => match procfs::lookup(&walk.path)? {
                    procfs::Node::Terminal(terminal) => return change_pty(&terminal, &who, allowed, f),
                    // Owners and permissions can't be kept there. Refusing
                    // them would make `mv` and `cp -p` complain.
                    procfs::Node::Stick(found) => {
                        drop(volume);
                        let before = Time { seconds: found.item.modified, nanos: 0 };
                        let mut inode = Inode::made_up(0, (0, 0), 0, before);
                        f(&who, &mut inode);
                        return files::describe(&walk.path, (inode.modified != before).then_some(inode.modified.seconds));
                    }
                    _ => return Err(Error::NotPermitted),
                },
            }
        }
        Target::Descriptor(fd) => {
            let handle = handle(fd)?;
            if handle.inode == 0 {
                if on_stick(&handle.name) {
                    // (By the name it was opened by.)
                    return change(Target::Path(&fs::as_seen(&handle.name).ok_or(Error::NotFound)?, true), event, allowed, f);
                }
                let terminal = line_of(&handle.object.lock());
                return terminal.map_or(Ok(()), |terminal| change_pty(&terminal, &who, allowed, f));
            }
            let place = handle.place.clone().ok_or(Error::NotOpen)?; // it has one, being on the disk
            (fs::lock()?, handle.inode, place)
        }
    };
    let inode = volume.inode(number)?;
    allowed(&who, &inode)?;
    volume.update(number, |inode| f(&who, inode))?;
    inotify::opened(&place, number, event, inode.is_dir());
    Ok(())
}

/// `change` for /dev/pts/N. (The console, as a process has it from the
/// start, wasn't opened by an inode: nothing to change.)
fn change_pty(
    terminal: &tty::Terminal,
    who: &Credentials,
    allowed: impl FnOnce(&Credentials, &Inode) -> Result<(), Error>,
    f: impl FnOnce(&Credentials, &mut Inode),
) -> Result<(), Error> {
    let Some(pty) = terminal.pty() else { return Ok(()) };
    let mut node = pty.node();
    allowed(who, &node)?;
    f(who, &mut node);
    node.changed = now();
    pty.set_node(node);
    Ok(())
}

/// chmod: the twelve permission bits, for the owner to change. (Linux
/// doesn't do it to symbolic links: NotSupported.)
pub fn set_mode(target: Target, mode: u64) -> Result<(), Error> {
    if let Target::Path(path, false) = target
        && stat(path, false)?.kind() == ext2::S_IFLNK
    {
        return Err(Error::NotSupported);
    }
    change(
        target,
        inotify::IN_ATTRIB,
        |who, inode| if who.owns(inode) { Ok(()) } else { Err(Error::NotPermitted) },
        |who, inode| inode.mode = who.changed_mode(inode, mode as u16),
    )
}

/// chown: the owner and group, each left alone if it's -1. Like Linux, it
/// takes the set-user-ID bit off anything but a directory, and the
/// set-group-ID bit if the group can run it.
pub fn set_owner(target: Target, uid: u64, gid: u64) -> Result<(), Error> {
    let given = |id: u64| (id as u32 != u32::MAX).then_some(id as u32);
    let (uid, gid) = (given(uid), given(gid));
    change(
        target,
        if uid.or(gid).is_some() { inotify::IN_ATTRIB } else { 0 },
        |who, inode| if who.may_chown(inode, uid, gid) { Ok(()) } else { Err(Error::NotPermitted) },
        |who, inode| {
            inode.mode = who.without_set_ids(inode);
            inode.uid = uid.unwrap_or(inode.uid);
            inode.gid = gid.unwrap_or(inode.gid);
        },
    )
}

/// utimensat: when it was last used and last changed, each left alone if
/// it's `None`. That's for the owner; but anybody who can write to it can
/// say it was `touched`, both of them now.
pub fn set_times(target: Target, accessed: Option<Time>, modified: Option<Time>, touched: bool) -> Result<(), Error> {
    let (accessed, modified) = {
        let volume = fs::lock()?;
        (accessed.map(|time| volume.clamp_time(time)), modified.map(|time| volume.clamp_time(time)))
    };
    // As if it had been used or written to, when it's only that time.
    let event = match (accessed, modified) {
        (Some(_), None) => inotify::IN_ACCESS,
        (None, Some(_)) => inotify::IN_MODIFY,
        _ => inotify::IN_ATTRIB,
    };
    change(
        target,
        event,
        |who, inode| match who.owns(inode) {
            true => Ok(()),
            false if touched => who.may(inode, cred::WRITE),
            false => Err(Error::NotPermitted),
        },
        |_, inode| {
            inode.accessed = accessed.unwrap_or(inode.accessed);
            inode.modified = modified.unwrap_or(inode.modified);
        },
    )
}

/// fsync(fd): write the file back now, and everything it takes to find it.
pub fn sync(fd: u64) -> Result<(), Error> {
    let handle = handle(fd)?;
    let object = handle.object.lock();
    match &*object {
        Object::File(RegularFile { contents: Contents::Cached(inode), .. }) => {
            inode.flush()?;
            fs::flush(false)
        }
        Object::File(RegularFile { contents: Contents::Stick(file), .. }) => file.sync(),
        Object::Dir(directory) if on_stick(&directory.path) => files::flush_all(),
        Object::Dir(_) => fs::flush(false),
        Object::File(RegularFile { contents: Contents::Shared(_), .. }) => Ok(()),
        _ => Err(Error::InvalidArgument), // nothing to write, as on Linux
    }
}

/// F_GETFL.
pub fn get_flags(fd: u64) -> Result<u64, Error> {
    Ok(*handle(fd)?.flags.lock())
}

/// F_SETFL: only O_APPEND and O_NONBLOCK can change.
pub fn set_flags(fd: u64, new: u64) -> Result<(), Error> {
    let handle = handle(fd)?;
    let mut flags = handle.flags.lock();
    let changeable = O_APPEND | O_NONBLOCK;
    *flags = (*flags & !changeable) | (new & changeable);
    Ok(())
}

/// close(fd): free the descriptor. If it was the last one for its
/// description, that closes too.
pub fn close(fd: u64) -> Result<(), Error> {
    closed(&[scheduler::fd_take(fd).ok_or(Error::NotOpen)?]);
    Ok(())
}

/// Close every descriptor the running process has open, and write back
/// what its shared mappings changed. Called on exit and when a process is
/// killed.
pub fn close_all() {
    locks::process_ended(scheduler::current_tgid());
    crate::display::process_ended(scheduler::current_tgid());
    drop(scheduler::fd_take_all());
    cache::sync_shared();
}

/// What `mmap` can map from descriptor `fd`.
pub enum MmapSource {
    /// A file on the disk, through the page cache, and whether the
    /// descriptor is open for writing (a shared, writable mapping needs it).
    File(Arc<cache::Inode>, bool),
    /// A file in memory, and the same.
    Shared(Arc<MemoryFile>, bool),
    /// /dev/zero: the same as anonymous memory.
    Zero,
    /// /dev/fb0, and whether the descriptor is open for writing.
    Screen(crate::display::Screen, bool),
}

impl MmapSource {
    /// Page `index` of a file (see `cache::Inode::map_page`). `writable`: it
    /// may be written there, and others are to see that.
    pub fn page(&self, index: u64, writable: bool) -> Result<x86_64::structures::paging::PhysFrame, Error> {
        match self {
            MmapSource::File(inode, _) => inode.map_page(index, writable),
            MmapSource::Shared(file, _) => file.map_page(index, writable),
            MmapSource::Zero | MmapSource::Screen(..) => Err(Error::NoSuchDevice),
        }
    }
}

/// The file behind `fd`, for `mmap`. AccessDenied if it isn't open for reading,
/// NoSuchDevice for things that can't be mapped (pipes, the terminal,
/// directories, /proc files).
pub fn mmap_source(fd: u64) -> Result<MmapSource, Error> {
    let handle = handle(fd)?;
    let access = *handle.flags.lock() & O_ACCMODE;
    let object = handle.object.lock();
    match &*object {
        Object::File(f) => match &f.contents {
            _ if access == O_WRONLY => Err(Error::AccessDenied),
            Contents::Cached(inode) => Ok(MmapSource::File(inode.clone(), access == O_RDWR)),
            Contents::Shared(file) => Ok(MmapSource::Shared(file.clone(), access == O_RDWR)),
            Contents::Zero => Ok(MmapSource::Zero),
            Contents::Screen(screen) => Ok(MmapSource::Screen(*screen, access == O_RDWR)),
            _ => Err(Error::NoSuchDevice),
        },
        _ => Err(Error::NoSuchDevice),
    }
}

// ------------------------------------------------------------------
// Making, naming and removing.
// ------------------------------------------------------------------

/// The directory and name for something new at `path`. AlreadyExists if there's
/// something already, a symbolic link to nowhere included. A name that ends
/// in a slash is only for a directory (`dir`): NotFound for others. AccessDenied
/// if `who` may not write to the directory.
fn new_name(volume: &mut Locked, who: &Credentials, path: &str, dir: bool) -> Result<(u32, String), Error> {
    let walk = fs::walk(volume, who, path, Last::Name)?;
    if walk.inode.is_some() || (walk.proc && procfs::lookup(&walk.path).is_ok()) {
        return Err(Error::AlreadyExists);
    }
    if walk.proc {
        return Err(if on_stick(&walk.path) { Error::NotPermitted } else { Error::NotFound });
    }
    if walk.slash && !dir {
        return Err(Error::NotFound);
    }
    who.may(&volume.inode(walk.parent)?, cred::WRITE | cred::EXECUTE)?;
    Ok((walk.parent, walk.name))
}

/// mkdir(path, mode).
pub fn mkdir(path: &str, mode: u64) -> Result<(), Error> {
    let who = cred::current();
    let mut volume = fs::lock()?;
    let walk = fs::walk(&mut volume, &who, path, Last::Name)?;
    if walk.proc && on_stick(&walk.path) {
        drop(volume);
        return if procfs::lookup(&walk.path).is_ok() { Err(Error::AlreadyExists) } else { files::make_directory(&walk.path) };
    }
    let (parent, name) = new_name(&mut volume, &who, path, true)?;
    let mode = new_mode(ext2::S_IFDIR, mode & 0o1777); // not set-user-ID or set-group-ID, as on Linux
    create(&mut volume, &who, parent, &name, mode, 0)?;
    inotify::created(parent, &name, true);
    Ok(())
}

/// mknod(path, mode, device): a file, FIFO, socket or device file, as the
/// type in `mode` says; none means a file. NotPermitted for a directory, and for a
/// device without CAP_MKNOD. Returns its inode number.
pub fn mknod(path: &str, mode: u64, device: u64) -> Result<u32, Error> {
    let kind = match mode as u16 & ext2::S_IFMT {
        0 => ext2::S_IFREG,
        ext2::S_IFDIR => return Err(Error::NotPermitted),
        kind @ (ext2::S_IFREG | ext2::S_IFIFO | ext2::S_IFSOCK | ext2::S_IFCHR | ext2::S_IFBLK) => kind,
        _ => return Err(Error::InvalidArgument),
    };
    let who = cred::current();
    let mut volume = fs::lock()?;
    let (parent, name) = new_name(&mut volume, &who, path, false)?;
    if matches!(kind, ext2::S_IFCHR | ext2::S_IFBLK) && !who.capable(cred::CAP_MKNOD) {
        return Err(Error::NotPermitted);
    }
    // The number is 32 bits.
    let number = create(&mut volume, &who, parent, &name, new_mode(kind, mode), device as u32 as u64)?;
    inotify::created(parent, &name, false);
    Ok(number)
}

/// symlink(target, path): `path` becomes a link to `target`, whatever that
/// is.
pub fn symlink(target: &str, path: &str) -> Result<(), Error> {
    let who = cred::current();
    let mut volume = fs::lock()?;
    let (parent, name) = new_name(&mut volume, &who, path, false)?;
    volume.symlink(parent, name.as_bytes(), target.as_bytes(), (who.user.file, who.group.file))?;
    inotify::created(parent, &name, false);
    Ok(())
}

/// link(from, to): another name for the file at `from`. NotPermitted for a
/// directory; OtherFilesystem out of /proc.
pub fn link(from: Target, to: &str) -> Result<(), Error> {
    let who = cred::current();
    let mut volume = match from {
        // Looked at before the volume is locked: it needs the descriptor.
        Target::Descriptor(fd) => {
            let number = handle(fd)?.inode;
            let mut volume = fs::lock()?;
            let (parent, name) = new_name(&mut volume, &who, to, false)?;
            return if number == 0 { Err(Error::OtherFilesystem) } else { link_inode(&mut volume, number, parent, &name) };
        }
        Target::Path(..) => fs::lock()?,
    };
    let Target::Path(from, follow) = from else { unreachable!() };
    let (_, found) = find(&mut volume, &who, from, last(follow))?;
    let (parent, name) = new_name(&mut volume, &who, to, false)?;
    link_inode(&mut volume, found.ok_or(Error::OtherFilesystem)?.0, parent, &name)
}

/// Give inode `number` another name, `name` in directory `parent`.
fn link_inode(volume: &mut Locked, number: u32, parent: u32, name: &str) -> Result<(), Error> {
    volume.link(number, parent, name.as_bytes())?;
    inotify::attributes(number);
    inotify::created(parent, name, false);
    Ok(())
}

/// A call removed inode `number`'s last name: it's freed, now or when the
/// last descriptor for it closes. Unlocks the volume.
fn removed(mut volume: Locked, number: u32) -> Result<(), Error> {
    // A socket bound there can't be found by it any more, nor a FIFO.
    crate::socket::forget_file(number);
    FIFOS.lock().retain(|(inode, _)| *inode != number);
    match cache::forget(number) {
        Some(cached) => {
            drop(volume); // dropping the file may need it
            drop(cached);
            Ok(())
        }
        None => {
            inotify::gone(number);
            volume.release(number)
        }
    }
}

/// unlink(path) (`dir == false`) or rmdir(path) (`dir == true`).
pub fn remove(path: &str, dir: bool) -> Result<(), Error> {
    check_entry_name(path, Some(dir))?;
    let who = cred::current();
    let mut volume = fs::lock()?;
    let walk = fs::walk(&mut volume, &who, path, Last::Name)?;
    if walk.proc {
        drop(volume);
        let node = procfs::lookup(&walk.path)?;
        if on_stick(&walk.path) {
            return if walk.slash && !dir && !node.is_dir() { Err(Error::NotADirectory) } else { files::remove(&walk.path, dir) };
        }
        return Err(if walk.path == "/proc" { Error::Busy } else { Error::NotPermitted });
    }
    let number = walk.inode.ok_or(Error::NotFound)?;
    let inode = volume.inode(number)?;
    let name = walk.name.as_bytes();
    if walk.slash && !dir && !inode.is_dir() {
        return Err(Error::NotADirectory);
    }
    who.may_remove(&volume.inode(walk.parent)?, &inode)?;
    if dir {
        volume.rmdir(walk.parent, name)?; // NotADirectory if it isn't one
        inotify::gone(number);
        inotify::unlinked(walk.parent, &walk.name);
        inotify::deleted(walk.parent, &walk.name, true);
        return Ok(());
    }
    let last_name = volume.unlink(walk.parent, name)?.is_some();
    inotify::unlinked(walk.parent, &walk.name);
    inotify::attributes(number);
    let freed = if last_name { removed(volume, number) } else { Ok(()) };
    inotify::deleted(walk.parent, &walk.name, false);
    freed
}

/// renameat2's flags: fail rather than replace, and swap the two.
pub const RENAME_NOREPLACE: u64 = 1;
pub const RENAME_EXCHANGE: u64 = 2;

/// rename(from, to). Replaces an existing file at `to`, or an empty
/// directory if `from` is one too.
///
/// `flags` are renameat2's: RENAME_NOREPLACE fails with AlreadyExists if `to`
/// exists, RENAME_EXCHANGE swaps the two; anything else, or both, is InvalidArgument
/// (RENAME_WHITEOUT included). Checked in Linux's order: the names, then
/// both parent directories (NotFound, NotADirectory), then what's there.
pub fn rename(from: &str, to: &str, flags: u64) -> Result<(), Error> {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0 || flags == RENAME_NOREPLACE | RENAME_EXCHANGE {
        return Err(Error::InvalidArgument);
    }
    check_entry_name(from, None)?;
    check_entry_name(to, None)?;
    let who = cred::current();
    let mut volume = fs::lock()?;
    let source = fs::walk(&mut volume, &who, from, Last::Name)?;
    let target = fs::walk(&mut volume, &who, to, Last::Name)?;
    if source.proc || target.proc {
        drop(volume);
        let sticks = [&source, &target].map(|walk| walk.proc && on_stick(&walk.path));
        if sticks == [true, true] {
            let is_dir = procfs::lookup(&source.path)?.is_dir();
            return match flags & RENAME_EXCHANGE != 0 {
                true => Err(Error::InvalidArgument), // as Linux's says too
                false if (source.slash || target.slash) && !is_dir => Err(Error::NotADirectory),
                false => files::rename(&source.path, &target.path, flags & RENAME_NOREPLACE != 0),
            };
        }
        return Err(if source.proc && target.proc && sticks == [false, false] { Error::NotPermitted } else { Error::OtherFilesystem });
    }
    let number = source.inode.ok_or(Error::NotFound)?;
    let exchange = flags & RENAME_EXCHANGE != 0;
    if exchange && target.inode.is_none() {
        return Err(Error::NotFound);
    }
    if flags & RENAME_NOREPLACE != 0 && target.inode.is_some() {
        return Err(Error::AlreadyExists);
    }
    // A name that ends in a slash is a directory's: whichever is moved to
    // `to`, and there's `from` for the other in an exchange.
    let slash = source.slash || (target.slash && !exchange);
    if slash && !volume.inode(number)?.is_dir() {
        return Err(Error::NotADirectory);
    }
    if let Some(there) = target.inode.filter(|_| exchange && target.slash)
        && !volume.inode(there)?.is_dir()
    {
        return Err(Error::NotADirectory);
    }
    let is_dir = volume.inode(number)?.is_dir();
    let there_is_dir = match target.inode {
        Some(there) => volume.inode(there)?.is_dir(),
        None => false,
    };
    // Two names for one file: nothing to do, so nothing to be allowed.
    if target.inode != Some(number) {
        let (from_dir, to_dir) = (volume.inode(source.parent)?, volume.inode(target.parent)?);
        let moved = volume.inode(number)?;
        let there = target.inode.map(|there| volume.inode(there)).transpose()?;
        who.may_remove(&from_dir, &moved)?;
        match &there {
            Some(there) => who.may_remove(&to_dir, there)?,
            None => who.may(&to_dir, cred::WRITE | cred::EXECUTE)?,
        }
        // A directory's `..` changes when it moves, which is writing to it.
        if source.parent != target.parent {
            for directory in [Some(&moved), there.as_ref().filter(|_| exchange)].into_iter().flatten().filter(|i| i.is_dir()) {
                who.may(directory, cred::WRITE)?;
            }
        }
    }
    let (from, to) = (source.name.as_bytes(), target.name.as_bytes());
    let (from_place, to_place) = ((source.parent, source.name.as_str()), (target.parent, target.name.as_str()));
    if exchange {
        volume.exchange(source.parent, from, target.parent, to)?;
        if let Some(there) = target.inode.filter(|there| *there != number) {
            inotify::renamed(from_place, to_place, true);
            inotify::moved(number, is_dir, from_place, to_place, None);
            inotify::moved(there, there_is_dir, to_place, from_place, None);
        }
        return Ok(());
    }
    let replaced = volume.rename(source.parent, from, target.parent, to, false)?;
    if target.inode != Some(number) {
        inotify::renamed(from_place, to_place, false);
        inotify::moved(number, is_dir, from_place, to_place, target.inode);
        if there_is_dir {
            target.inode.into_iter().for_each(inotify::gone); // freed already
        }
    }
    match replaced {
        Some(replaced) => removed(volume, replaced),
        None => Ok(()),
    }
}

/// chdir(path).
pub fn chdir(path: &str) -> Result<(), Error> {
    let who = cred::current();
    let mut volume = fs::lock()?;
    let (walk, found) = find(&mut volume, &who, path, Last::Follow)?;
    drop(volume);
    let is_dir = match found {
        Some((_, inode)) => {
            if inode.is_dir() {
                who.may(&inode, cred::EXECUTE)?;
            }
            inode.is_dir()
        }
        None => procfs::lookup(&walk.path)?.is_dir(),
    };
    if !is_dir {
        return Err(Error::NotADirectory);
    }
    scheduler::set_current_cwd(walk.path);
    Ok(())
}

/// chroot(path): from now on the process's paths start there. The current
/// directory stays where it is, as on Linux.
pub fn chroot(path: &str) -> Result<(), Error> {
    let who = cred::current();
    let mut volume = fs::lock()?;
    let (walk, found) = find(&mut volume, &who, path, Last::Follow)?;
    let inode = found.ok_or(Error::NotPermitted)?.1; // nothing to run in /proc
    if !inode.is_dir() {
        return Err(Error::NotADirectory);
    }
    who.may(&inode, cred::EXECUTE)?;
    if !who.capable(cred::CAP_SYS_CHROOT) {
        return Err(Error::NotPermitted);
    }
    drop(volume);
    scheduler::set_current_root(walk.path);
    Ok(())
}

/// close_range(first, last, flags), `cloexec` for CLOSE_RANGE_CLOEXEC.
pub fn close_range(first: u64, last: u64, cloexec: bool) {
    closed(&scheduler::fd_take_range(first, last, cloexec));
}
