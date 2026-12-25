// ============================================================
// fs.rs
// The kernel's filesystem: an ext2 volume labelled `velora`, in a partition
// of a disk (as scripts/make-disk.sh makes it) or all of one (as `cargo run`
// has it), on IDE or SATA (src/disk.rs). src/ext2.rs knows the format;
// this file gives it the disk, keeps the one mounted volume behind a lock,
// and finds what a path names (`walk`), following symbolic links.
//
// The disk image itself is built by real host tooling (`mke2fs` and
// `debugfs`, see build.rs), and `e2fsck` checks what Velora leaves on it.
//
// Changes stay in memory at first: files' contents in the page cache
// (src/cache.rs), the rest in the volume's own cache. `flusher`, a kernel
// thread, writes them to the disk every couple of seconds; fsync, sync and
// shutting down do at once, and have the drive flush its write cache too.
// Once everything is written, the volume is marked clean on the disk, so
// only a machine that stops in the middle of something leaves one that
// needs `e2fsck`.
//
// Locks: a file's (in src/cache.rs) comes before the volume's, and the
// table of cached files after it.
// ============================================================

use crate::error::Error;
use crate::cred::{self, Credentials, CAP_DAC_OVERRIDE};
use crate::disk::{self, Drive, SECTOR_SIZE};
use crate::ext2::{self, Device, Time};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::{Mutex, MutexGuard};

/// Which device the volume is on: its number, as Linux would have it, which
/// `stat` gives as the one files are on. Linux's /dev/hdb until it's mounted.
static DEVICE: AtomicU64 = AtomicU64::new(crate::file::makedev(3, 64));
/// Its name in Linux's /dev.
static DEVICE_NAME: Mutex<String> = Mutex::new(String::new());

pub fn device() -> u64 {
    DEVICE.load(Ordering::Relaxed)
}

pub fn device_name() -> String {
    DEVICE_NAME.lock().clone()
}

/// How much memory the volume's cache of blocks takes, from the heap: 512
/// blocks of 4 KiB.
const CACHE_BYTES: usize = 2 * 1024 * 1024;

/// How often changes are written to the disk.
const FLUSH_INTERVAL_NANOS: u64 = 2_000_000_000;

pub type Volume = ext2::Volume<Disk>;

/// The mounted volume, or `None` before it's first used. The lock
/// serializes every filesystem operation: the disk does one thing at a
/// time, and two half-finished updates interleaved on the same
/// volume would corrupt it. Only touched under the kernel's page table: the
/// volume's own memory is on the heap.
static VOLUME: Mutex<Option<Volume>> = Mutex::new(None);

/// Whether anything has been written since the drive last flushed its
/// write cache.
static UNFLUSHED: AtomicBool = AtomicBool::new(false);

/// The part of a drive the volume is on, as src/ext2.rs reads and writes it.
#[derive(Clone, Copy)]
pub struct Disk {
    drive: Drive,
    /// Its first sector, and how many it has.
    start: u64,
    sectors: u64,
    /// The partition's number, or 0 for the whole drive.
    partition: u64,
}

impl Disk {
    /// Where `sector` of it is on the drive, if `bytes` there are all
    /// inside it.
    fn lba(&self, sector: u64, bytes: usize) -> Result<u64, Error> {
        let end = sector.checked_add((bytes / SECTOR_SIZE) as u64).ok_or(Error::DeviceFailed)?;
        if end <= self.sectors { Ok(self.start + sector) } else { Err(Error::DeviceFailed) }
    }

    /// Whether there's an ext2 (or ext4) volume here, and if so, whether
    /// it's Velora's own, by its label.
    fn label(&self) -> Option<bool> {
        let mut sector = [0u8; SECTOR_SIZE];
        self.drive.read(self.lba(2, SECTOR_SIZE).ok()?, &mut [&mut sector]).ok()?;
        (sector[56..58] == [0x53, 0xEF]).then(|| sector[120..136] == *LABEL)
    }

    /// Whether it's Velora's volume with this UUID.
    fn is_volume(&self, uuid: &[u8; 16]) -> bool {
        self.label() == Some(true) && self.uuid().is_some_and(|its| its == *uuid)
    }

    /// The number that tells its volume from all others.
    fn uuid(&self) -> Option<[u8; 16]> {
        let mut sector = [0u8; SECTOR_SIZE];
        self.drive.read(self.lba(2, SECTOR_SIZE).ok()?, &mut [&mut sector]).ok()?;
        sector[104..120].try_into().ok()
    }
}

/// Mount the volume, wherever it is: on each drive in turn, the Linux
/// partitions, then the whole of it. `None` if there's none.
///
/// Only one with Velora's label: a real machine's disk may have others, and
/// those aren't Velora's to write to.
fn find() -> Option<Volume> {
    let mut places = Vec::new();
    for disk::Disk { drive, sectors: size } in disk::all() {
        let mut sector = [0u8; SECTOR_SIZE];
        if drive.read(0, &mut [&mut sector]).is_err() {
            continue;
        }
        // The partition table: four entries of 16 bytes, each with its kind
        // at 4, its first sector at 8 and its length at 12.
        for (index, entry) in sector[446..510].chunks_exact(16).enumerate() {
            let number = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()) as u64;
            let (start, sectors) = (number(8), number(12));
            if entry[4] == LINUX_PARTITION && start != 0 && start + sectors <= size {
                places.push(Disk { drive, start, sectors, partition: index as u64 + 1 });
            }
        }
        places.push(Disk { drive, start: 0, sectors: size, partition: 0 });
    }
    places.into_iter().find_map(|disk| {
        let name = disk.drive.name(disk.partition);
        if !disk.label()? {
            crate::serial_println!("[fs]    {}: a volume that isn't labelled `velora`, left alone", name);
            return None;
        }
        open(disk)
    })
}

/// In the files in memory: which volume on a stick has the real ones, by
/// its number (its UUID). `make-stick.sh -k` puts it there.
const KEPT_ON: &str = "/etc/velora-volume";
/// How long that stick may take to show up.
const STICK_TIME: u64 = 15_000_000_000;

/// Where the files are, for whoever starts Velora to know.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// On a disk or a stick, so they stay.
    Yes,
    /// In memory.
    No,
    /// In memory too, but they should be on a stick, which isn't there.
    StickMissing,
}

static STICK_MISSING: AtomicBool = AtomicBool::new(false);

pub fn kept() -> Kept {
    match lock_volume().as_mut().map(|volume| volume.device().drive) {
        Some(Drive::Memory) if STICK_MISSING.load(Ordering::Relaxed) => Kept::StickMissing,
        Some(Drive::Memory) => Kept::No,
        _ => Kept::Yes,
    }
}

/// Started from a stick, with the files in memory: go over to those on the
/// stick, if there's a volume for them. Once, at boot, before anything has
/// been opened. USB has to be started.
///
/// Only the volume that was made together with what's in memory: with two
/// of Velora's sticks plugged in, each finds its own.
pub fn keep_on_stick() {
    let Some(wanted) = read_file(KEPT_ON).as_deref().and_then(uuid) else { return };
    crate::serial_println!("[fs]    looking for the files on the stick...");
    let deadline = crate::time::uptime_nanos() + STICK_TIME;
    let mut looked_at: Vec<u32> = Vec::new();
    let found = loop {
        let new = crate::usb::storage::disks().into_iter().find(|disk| !disk.partitions.is_empty() && !looked_at.contains(&disk.id));
        if let Some(disk) = new {
            looked_at.push(disk.id);
            let place = |p: &crate::partitions::Partition| Disk { drive: Drive::Usb(disk.id), start: p.start, sectors: p.sectors, partition: p.number as u64 };
            if let Some(place) = disk.partitions.iter().map(place).find(|place| place.is_volume(&wanted)) {
                break Some(place);
            }
            continue;
        }
        if crate::time::uptime_nanos() >= deadline {
            break None;
        }
        crate::scheduler::Wait::new(&[], Some(crate::time::uptime_nanos() + 50_000_000)).sleep();
    };
    let Some(mut volume) = found.and_then(open) else {
        STICK_MISSING.store(true, Ordering::Relaxed);
        crate::serial_println!("[fs]    FAILED: no stick has them, so the files stay in memory");
        return;
    };
    let mut guard = lock_volume();
    if let Some(new) = guard.as_mut() {
        bring_up_to_date(new, &mut volume);
    }
    // Nothing of the other volume may be taken for this one's.
    crate::cache::forget_all();
    *guard = Some(volume);
}

/// If the files Velora has started with are of another version than those
/// on the stick, replace those (src/update.rs).
fn bring_up_to_date(new: &mut Volume, kept: &mut Volume) {
    let Some(uuid) = new.device().uuid() else { return };
    let name: String = uuid.iter().map(|byte| alloc::format!("{byte:02x}")).collect();
    let start = crate::time::uptime_nanos();
    let result = crate::update::update(new, &name, kept);
    let took = (crate::time::uptime_nanos() - start) / 1_000_000;
    match result {
        Ok(None) => {}
        Ok(Some(done)) => {
            crate::serial_println!("[fs]    Velora on the stick is up to date, after {} ms: {:?}", took, done);
        }
        Err(why) => {
            crate::serial_println!("[fs]    FAILED: Velora on the stick can't be brought up to date ({:?}), so some of it is older", why);
        }
    }
}

/// The 16 bytes that a UUID's text stands for.
fn uuid(text: &[u8]) -> Option<[u8; 16]> {
    let digits: Vec<u8> = text.trim_ascii().iter().filter(|byte| **byte != b'-').map(|byte| (*byte as char).to_digit(16).map(|digit| digit as u8)).collect::<Option<_>>()?;
    let bytes: Vec<u8> = digits.chunks(2).map(|pair| pair.iter().fold(0, |value, digit| value << 4 | digit)).collect();
    (digits.len() == 32).then(|| bytes.try_into().ok())?
}

/// Mount what's on `disk`, and remember what it's called.
fn open(disk: Disk) -> Option<Volume> {
    if let Drive::Usb(id) = disk.drive {
        crate::behind::start(id);
    }
    let name = disk.drive.name(disk.partition);
    let mut volume = Volume::mount(disk, CACHE_BYTES)?;
    let (major, minor) = disk.drive.number(disk.partition);
    DEVICE.store(crate::file::makedev(major, minor), Ordering::Relaxed);
    crate::serial_println!("[fs]    the files are on {}", name);
    if !volume.was_clean() {
        crate::serial_println!("[fs]    Velora wasn't shut down properly, so the files are looked through...");
        let start = crate::time::uptime_nanos();
        match volume.repair() {
            Ok(done) => {
                let took = (crate::time::uptime_nanos() - start) / 1_000_000;
                crate::serial_println!("[fs]    they're in order again, after {} ms: {:?}", took, done);
            }
            Err(why) => {
                crate::serial_println!("[fs]    FAILED: they can't be repaired ({:?}): run `e2fsck -f` on them from Linux", why);
            }
        }
    }
    *DEVICE_NAME.lock() = name;
    Some(volume)
}

/// A partition's kind, when Linux made it.
const LINUX_PARTITION: u8 = 0x83;
/// The label build.rs gives the volume.
const LABEL: &[u8; 16] = b"velora\0\0\0\0\0\0\0\0\0\0";

impl Device for Disk {
    fn read(&mut self, sector: u64, buffers: &mut [&mut [u8]]) -> Result<(), Error> {
        self.drive.read(self.lba(sector, buffers.iter().map(|b| b.len()).sum())?, buffers)
    }

    fn write(&mut self, sector: u64, buffers: &[&[u8]]) -> Result<(), Error> {
        UNFLUSHED.store(true, Ordering::Relaxed);
        self.drive.write(self.lba(sector, buffers.iter().map(|b| b.len()).sum())?, buffers)
    }

    fn store(&mut self) -> Result<(), Error> {
        if UNFLUSHED.swap(false, Ordering::Relaxed)
            && let Err(why) = self.drive.barrier()
        {
            UNFLUSHED.store(true, Ordering::Relaxed); // still to be done
            return Err(why);
        }
        Ok(())
    }

    fn now(&self) -> Time {
        let (seconds, nanos) = crate::time::now();
        Time { seconds: seconds as i64, nanos: nanos as u32 }
    }
}

/// The volume, locked.
pub struct Locked(MutexGuard<'static, Option<Volume>>);

impl core::ops::Deref for Locked {
    type Target = Volume;
    fn deref(&self) -> &Volume {
        self.0.as_ref().unwrap() // `lock` made sure
    }
}

impl core::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut Volume {
        self.0.as_mut().unwrap()
    }
}

/// Take `VOLUME`, letting other threads run while someone else has it.
///
/// Interrupts stay on: reading a large program takes long enough that the
/// keyboard would drop keys otherwise. The holder of `VOLUME` can be
/// preempted, so a caller that finds it taken gives up its turn until it's
/// free rather than spinning, which with interrupts off would never let the
/// holder run again. The holder may also be asleep, waiting for the disk.
fn lock_volume() -> MutexGuard<'static, Option<Volume>> {
    loop {
        if let Some(guard) = VOLUME.try_lock() {
            return guard;
        }
        crate::scheduler::yield_now();
    }
}

/// The volume, locked, mounting it first if it isn't. NotFound if no drive
/// holds one (for example a blank placeholder image, when build.rs
/// couldn't make a real one): there are no files then.
pub fn lock() -> Result<Locked, Error> {
    let mut guard = lock_volume();
    if guard.is_none() {
        *guard = Some(find().ok_or(Error::NotFound)?);
    }
    Ok(Locked(guard))
}

/// Write everything but files' contents to the disk, and have the drive
/// store it: for fsync, and, with `mark_clean` once those are written too,
/// for sync and shutting down (see `ext2::Volume::flush`).
pub fn flush(mark_clean: bool) -> Result<(), Error> {
    let mut guard = lock_volume();
    let Some(volume) = guard.as_mut() else { return Ok(()) };
    volume.flush(mark_clean)?;
    volume.device().store()?;
    let drive = volume.device().drive;
    drop(guard);
    // A stick can take its time, but nobody else has to wait for it.
    if let Drive::Usb(id) = drive { crate::behind::flush(id) } else { Ok(()) }
}

/// The programs that somebody will want soon, one to a line (build.rs).
const PRELOAD: &str = "/etc/preload";

/// A thread that reads the desktop's programs into memory while nothing
/// else is going on, and ends. From a stick, that takes long enough to be
/// noticed when they're started.
pub fn preloader() -> ! {
    crate::scheduler::set_current_name(b"preloader");
    let list = read_file(PRELOAD).unwrap_or_default();
    for path in core::str::from_utf8(&list).unwrap_or("").lines() {
        let Ok(inode) = crate::file::open_inode(path) else { continue };
        // A byte of each page brings that and those after it.
        for at in (0..inode.size()).step_by(crate::ext2::PAGE_SIZE) {
            if inode.read(at, &mut [0]).is_err() {
                break;
            }
            // Whoever is waiting for the volume goes first.
            crate::scheduler::yield_now();
        }
    }
    crate::scheduler::exit_current_thread()
}

/// The thread that writes changes to the disk (Linux's writeback threads).
pub fn flusher() -> ! {
    crate::scheduler::set_current_name(b"flusher");
    loop {
        let deadline = crate::time::uptime_nanos() + FLUSH_INTERVAL_NANOS;
        let wait = crate::scheduler::Wait::new(&[], Some(deadline));
        while crate::time::uptime_nanos() < deadline {
            wait.sleep();
        }
        drop(wait);
        crate::cache::write_dirty();
        let mut guard = lock_volume();
        if let Some(volume) = guard.as_mut()
            && volume.needs_flush()
        {
            // Marking it clean takes a stick long, and has to be undone for
            // the next change. So that's for when nothing has changed since
            // the last time.
            let quiet = !volume.has_changes();
            let _ = volume.flush(quiet);
        }
    }
}

// ------------------------------------------------------------------
// Paths.
// ------------------------------------------------------------------

/// What `walk` does with a symbolic link that's the last part of a path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Last {
    /// Follow it: what most calls do (`stat`, `open`).
    Follow,
    /// The link itself, unless the path ends in a slash (`lstat`).
    Keep,
    /// The link itself, whatever comes after: for calls about the name
    /// rather than what it leads to (`unlink`, `rename`).
    Name,
}

/// Where a path leads.
pub struct Walk {
    /// The same place without symbolic links, `.` or `..`.
    pub path: String,
    /// What's there: `None` if nothing is, but its directory exists.
    pub inode: Option<u32>,
    /// The directory it's in, and its name there ("" for the root).
    pub parent: u32,
    pub name: String,
    /// It's /proc or /dev/pts, or inside: `path` is what to look up there
    /// (`procfs::lookup`), and the rest means nothing.
    pub proc: bool,
    /// The path ends in a slash, so it can only be a directory.
    pub slash: bool,
}

/// How many symbolic links one path may go through, as on Linux.
const MAX_LINKS: usize = 40;

/// Where apps from elsewhere live: each source in a directory of its own,
/// which its programs have as their root (apps.md). So they find their own
/// libraries, and can't get in the way of Velora's or another source's.
const APPS: &str = "/apps/";

/// What a program with such a root sees of Velora all the same, as if it was
/// in there: a person's files, the devices, and how to reach the network.
const SHARED: &[&str] = &["dev", "home", "proc", "root", "sys", "tmp", "usb", "etc/hosts", "etc/resolv.conf"];

/// Whether `root` is a source's directory: that itself, nothing inside.
fn is_home_of_apps(root: &str) -> bool {
    root.strip_prefix(APPS).is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// `path`, from the real root, as the running process would write it: from
/// its own root (`chroot`). `None` if it's outside that.
pub fn as_seen(path: &str) -> Option<String> {
    let root = crate::scheduler::current_root();
    let within = |shared: &&str| path[1..].strip_prefix(*shared).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if is_home_of_apps(&root) && path.starts_with('/') && SHARED.iter().any(within) {
        return Some(String::from(path));
    }
    match path.strip_prefix(root.as_str())? {
        "" => Some(String::from("/")),
        rest if rest.starts_with('/') => Some(String::from(rest)),
        _ => None,
    }
}

/// Find what `path` names, from the running process's current directory if
/// it isn't absolute. NotFound or NotADirectory if a directory on the way isn't
/// there or isn't one, TooManyLinksFollowed for too many symbolic links, AccessDenied if `who`
/// may not search one. The way to the current directory isn't checked:
/// being there is enough, as on Linux.
pub fn walk(volume: &mut Volume, who: &Credentials, path: &str, last: Last) -> Result<Walk, Error> {
    let mut slash = path.ends_with('/');
    // The parts still to go, last first.
    let mut parts: Vec<String> = Vec::new();
    let push = |parts: &mut Vec<String>, path: &str| {
        parts.extend(path.rsplit('/').filter(|part| !part.is_empty()).map(String::from));
    };
    push(&mut parts, path);
    // Where absolute paths start, which `..` doesn't leave either.
    let root = crate::scheduler::current_root();
    let depth = root.split('/').filter(|part| !part.is_empty()).count();
    let shares = is_home_of_apps(&root);
    let named = parts.len();
    push(&mut parts, &if path.starts_with('/') { root.clone() } else { crate::scheduler::current_cwd() });
    let mut unchecked = parts.len() - named;
    let searches_all = who.capable(CAP_DAC_OVERRIDE);
    // The way there from the root, so `..` can go back.
    let mut way: Vec<(String, u32)> = Vec::new();
    let mut proc: Vec<String> = Vec::new();
    let mut links = 0;
    let joined = |names: &mut dyn Iterator<Item = &String>| {
        let mut path = String::new();
        for name in names {
            path.push('/');
            path.push_str(name);
        }
        if path.is_empty() { String::from("/") } else { path }
    };
    while let Some(part) = parts.pop() {
        let dir = way.last().map_or(ext2::ROOT, |&(_, inode)| inode);
        if shares && unchecked == 0 && part != "." {
            let here = joined(&mut way.iter().map(|(name, _)| name).chain(proc.iter()));
            if part == ".." {
                // Up from what's shared is the program's own root.
                if SHARED.contains(&&here[1..]) {
                    way.clear();
                    proc.clear();
                    push(&mut parts, &root);
                    unchecked = depth;
                    continue;
                }
            } else if let Some(inside) = here.strip_prefix(root.as_str()) {
                let name = alloc::format!("{inside}/{part}");
                if SHARED.contains(&&name[1..]) {
                    way.clear();
                    push(&mut parts, &name);
                    continue;
                }
            }
        }
        if unchecked > 0 {
            unchecked -= 1;
        } else if proc.is_empty() && !searches_all {
            who.may(&volume.inode(dir)?, cred::EXECUTE)?;
        }
        if part == "." {
            continue;
        }
        if part == ".." {
            if depth > 0
                && way.len() + proc.len() == depth
                && joined(&mut way.iter().map(|(name, _)| name).chain(proc.iter())) == root
            {
                continue;
            }
            if proc.is_empty() { way.pop().map(drop) } else { proc.pop().map(drop) };
            continue;
        }
        let in_dev = way.len() == 1 && way[0].0 == "dev";
        if !proc.is_empty() || (way.is_empty() && (part == "proc" || part == "usb" || part == "sys")) || (in_dev && (part == "pts" || part == "usb")) {
            proc.push(part);
            let more = !parts.is_empty();
            if (more || last == Last::Follow || (last == Last::Keep && slash))
                && let Some(target) = crate::procfs::link(&joined(&mut way.iter().map(|(name, _)| name).chain(proc.iter())))
            {
                links += 1;
                if links > MAX_LINKS {
                    return Err(Error::TooManyLinksFollowed);
                }
                // One to something with no path, like a pipe, leads nowhere.
                if !target.starts_with('/') {
                    return Err(Error::NotFound);
                }
                way.clear();
                proc.clear();
                push(&mut parts, &target);
            }
            continue;
        }
        let Some(number) = volume.lookup(dir, part.as_bytes())? else {
            if !parts.is_empty() {
                return Err(Error::NotFound);
            }
            let path = joined(&mut way.iter().map(|(name, _)| name).chain([&part]));
            return Ok(Walk { path, inode: None, parent: dir, name: part, proc: false, slash });
        };
        let inode = volume.inode(number)?;
        let more = !parts.is_empty();
        if inode.is_link() && (more || last == Last::Follow || (last == Last::Keep && slash)) {
            links += 1;
            if links > MAX_LINKS {
                return Err(Error::TooManyLinksFollowed);
            }
            let target = String::from_utf8(volume.read_link(number)?).map_err(|_| Error::NotFound)?;
            if target.is_empty() {
                return Err(Error::NotFound);
            }
            if target.starts_with('/') {
                way.clear();
            }
            slash |= !more && target.ends_with('/');
            push(&mut parts, &target);
            if target.starts_with('/') {
                push(&mut parts, &root);
                unchecked = depth;
            }
            continue;
        }
        if more && !inode.is_dir() {
            return Err(Error::NotADirectory);
        }
        way.push((part, number));
    }
    if !proc.is_empty() {
        let path = joined(&mut way.iter().map(|(name, _)| name).chain(proc.iter()));
        return Ok(Walk { path, inode: None, parent: ext2::ROOT, name: String::new(), proc: true, slash });
    }
    let path = joined(&mut way.iter().map(|(name, _)| name));
    let (name, inode) = way.pop().unwrap_or((String::new(), ext2::ROOT));
    let parent = way.last().map_or(ext2::ROOT, |&(_, inode)| inode);
    Ok(Walk { path, inode: Some(inode), parent, name, proc: false, slash })
}

// ------------------------------------------------------------------
// For the kernel itself: Velora's own syscalls, and the boot checks.
// ------------------------------------------------------------------

/// Read the full contents of the file at `path`. Returns `None` if there's
/// no such file or no filesystem at all — never a panic, since `path` can
/// come straight from a ring-3 program's `SYS_OPEN` or `SYS_SPAWN`.
pub fn read_file(path: &str) -> Option<Vec<u8>> {
    let inode = crate::file::open_inode(path).ok()?;
    let mut data = alloc::vec![0u8; inode.size() as usize];
    let count = inode.read(0, &mut data).ok()?;
    data.truncate(count);
    Some(data)
}

/// One entry of a directory.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub inode: u64,
    /// What it is, as in a mode (`ext2::S_IFDIR` and so on).
    pub kind: u16,
}

/// Everything in directory `inode`, `.` and `..` too.
pub fn list(volume: &mut Volume, inode: u32) -> Result<Vec<DirEntry>, Error> {
    let entries = volume.list(inode)?;
    Ok(entries
        .into_iter()
        .map(|entry| DirEntry {
            name: String::from_utf8_lossy(&entry.name).into_owned(),
            inode: entry.inode as u64,
            kind: entry.kind,
        })
        .collect())
}
