// ============================================================
// fs.rs
// The kernel's filesystem: a FAT volume on the second IDE drive
// (`ata::Drive::Secondary`, see src/ata.rs), read and written through the
// `fatfs` crate (MIT, github.com/rafalh/rust-fatfs). That gives FAT12/16/32,
// subdirectories, long filenames, and writes, none of which the earlier
// hand-written read-only FAT16 driver here had.
//
// This file only provides what `fatfs` needs from the kernel, a seekable
// byte stream over raw disk sectors (`AtaDisk`), plus a small path-based
// API on top (`read_file`, `write_file`, `create_dir`, `remove`,
// `list_dir`, and `read_at`/`write_back` for the page cache in
// src/cache.rs) so the rest of the kernel never touches `fatfs` types.
//
// The disk image itself is still built by real host tooling (`mkfs.fat`,
// `mtools` — see build.rs), so reads are checked against an independent
// FAT implementation, not just against this one.
//
// Writes go straight to the disk (and, under QEMU, straight into `fs.img`
// on the host), so they persist across reboots until build.rs next
// rebuilds the image.
// ============================================================

use crate::ata::{self, Drive, SECTOR_SIZE};
use alloc::string::String;
use alloc::vec::Vec;
use fatfs::{IoBase, Read, Seek, SeekFrom, Write};
use spin::Mutex;

/// The whole filesystem lives on the secondary drive — the boot disk
/// (`Drive::Primary`) is left untouched, still just the bootloader/kernel
/// image it always was.
const FS_DRIVE: Drive = Drive::Secondary;

/// Serializes every filesystem operation. The ATA ports are one shared
/// piece of hardware, and two half-finished FAT updates interleaved on the
/// same volume would corrupt it.
static FS_LOCK: Mutex<()> = Mutex::new(());

/// A drive presented as one long, seekable byte stream, which is what
/// `fatfs` reads and writes through. Byte-granular requests that don't line
/// up with 512-byte sectors are turned into whole-sector reads, and
/// read-modify-write cycles for partial writes.
///
/// `fatfs` reads metadata in small pieces (a 32-byte directory entry, a
/// 2-byte FAT entry), often many from the same sector in a row, so the last
/// sector touched is kept in `cache`. Without it, every one of those small
/// reads was a full PIO sector read from the drive, which made boot
/// noticeably slower. Writes go through to the disk and update the cache,
/// so it never holds anything the disk doesn't. An `AtaDisk` only lives for
/// one mount (see `with_root_dir`), so nothing else can change the disk
/// underneath it.
struct AtaDisk {
    drive: Drive,
    position: u64,
    cache: Option<(u32, [u8; SECTOR_SIZE])>,
}

impl IoBase for AtaDisk {
    // The ATA driver panics on a hardware error rather than returning one
    // (see `ata::read_sector`), so there's nothing to carry here.
    type Error = ();
}

impl AtaDisk {
    fn lba_and_offset(&self) -> Result<(u32, usize), ()> {
        let lba = self.position / SECTOR_SIZE as u64;
        if lba >= 1 << 28 {
            return Err(()); // past what LBA28 can address
        }
        Ok((lba as u32, (self.position % SECTOR_SIZE as u64) as usize))
    }

    /// The contents of sector `lba`, from the cache if it's there.
    fn sector(&mut self, lba: u32) -> &mut [u8; SECTOR_SIZE] {
        if self.cache.as_ref().is_none_or(|(cached, _)| *cached != lba) {
            let mut data = [0u8; SECTOR_SIZE];
            ata::read_sector(self.drive, lba, &mut data);
            self.cache = Some((lba, data));
        }
        &mut self.cache.as_mut().unwrap().1
    }
}

impl Read for AtaDisk {
    /// Reads from the current position to, at most, the end of its sector.
    /// `fatfs` calls `read_exact`, which loops until the request is filled.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (lba, offset) = self.lba_and_offset()?;
        let count = buf.len().min(SECTOR_SIZE - offset);
        buf[..count].copy_from_slice(&self.sector(lba)[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Write for AtaDisk {
    /// Writes from the current position to, at most, the end of its sector.
    fn write(&mut self, buf: &[u8]) -> Result<usize, ()> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (lba, offset) = self.lba_and_offset()?;
        let count = buf.len().min(SECTOR_SIZE - offset);

        if count == SECTOR_SIZE {
            // A whole sector: no need to read the old contents first.
            let mut data = [0u8; SECTOR_SIZE];
            data.copy_from_slice(&buf[..count]);
            self.cache = Some((lba, data));
        } else {
            // Only part of the sector changes: keep the rest as it was.
            self.sector(lba)[offset..offset + count].copy_from_slice(&buf[..count]);
        }
        let drive = self.drive;
        ata::write_sector(drive, lba, self.sector(lba));

        self.position += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> Result<(), ()> {
        ata::flush_cache(self.drive);
        Ok(())
    }
}

impl Seek for AtaDisk {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, ()> {
        self.position = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta).ok_or(())?,
            // Would need the drive's size (ATA IDENTIFY), and `fatfs` gets
            // the volume size from the boot sector instead.
            SeekFrom::End(_) => return Err(()),
        };
        Ok(self.position)
    }
}

type FileSystem = fatfs::FileSystem<AtaDisk, fatfs::NullTimeProvider, fatfs::LossyOemCpConverter>;
type Dir<'a> = fatfs::Dir<'a, AtaDisk, fatfs::NullTimeProvider, fatfs::LossyOemCpConverter>;

/// Mount the volume, run `f` against its root directory, then unmount
/// (which flushes the FAT and the drive's write cache).
///
/// Mounting fresh every call costs a couple of sector reads and means no
/// filesystem state outlives a call, the same trade the old driver made by
/// re-reading the boot sector on every lookup.
///
/// Interrupts stay on: reading a large program takes long enough that the
/// keyboard would drop keys otherwise. The holder of `FS_LOCK` can be
/// preempted, so a caller that finds it taken gives up its turn until it's
/// free (`lock_fs`) rather than spinning, which with interrupts off would
/// never let the holder run again. ATA PIO here is pure polling, so it
/// needs no interrupts itself.
///
/// Returns `None` if the drive holds no FAT volume `fatfs` recognizes (for
/// example a blank placeholder image, when build.rs couldn't run
/// `mkfs.fat`), or if `f` does.
fn with_root_dir<T>(f: impl FnOnce(&Dir<'_>) -> Option<T>) -> Option<T> {
    let _guard = lock_fs();
    let disk = AtaDisk { drive: FS_DRIVE, position: 0, cache: None };
    let fs = FileSystem::new(disk, fatfs::FsOptions::new()).ok()?;
    let result = f(&fs.root_dir());
    let unmounted = fs.unmount().is_ok();
    if unmounted { result } else { None }
}

/// Take `FS_LOCK`, letting other threads run while someone else has it.
fn lock_fs() -> spin::MutexGuard<'static, ()> {
    loop {
        if let Some(guard) = FS_LOCK.try_lock() {
            return guard;
        }
        crate::scheduler::yield_now();
    }
}

/// The volume's size and free space, for `statfs` (`df`): (cluster size in
/// bytes, total clusters, free clusters). Counting the free clusters reads
/// the whole FAT.
pub fn usage() -> Option<(u64, u64, u64)> {
    let _guard = lock_fs();
    let disk = AtaDisk { drive: FS_DRIVE, position: 0, cache: None };
    let fs = FileSystem::new(disk, fatfs::FsOptions::new()).ok()?;
    let stats = fs.stats().ok()?;
    let usage = (stats.cluster_size() as u64, stats.total_clusters() as u64, stats.free_clusters() as u64);
    fs.unmount().ok()?;
    Some(usage)
}

/// `fatfs` paths are relative to the directory they're looked up in, so
/// a leading `/` (meaning "from the root", which is the only place lookups
/// start here anyway) is dropped.
fn relative(path: &str) -> &str {
    path.trim_start_matches('/')
}

/// Read the full contents of the file at `path` (e.g. `"ECHO.ELF"` or
/// `"/docs/readme.txt"`; matching is case-insensitive, as FAT is). Returns
/// `None` if there's no such file or no filesystem at all — never a panic,
/// since `path` can come straight from a ring-3 program's `SYS_OPEN` or
/// `SYS_SPAWN`.
pub fn read_file(path: &str) -> Option<Vec<u8>> {
    with_root_dir(|root| {
        let mut file = root.open_file(relative(path)).ok()?;
        let mut data = Vec::new();
        let mut chunk = [0u8; SECTOR_SIZE];
        loop {
            let count = file.read(&mut chunk).ok()?;
            if count == 0 {
                return Some(data);
            }
            data.extend_from_slice(&chunk[..count]);
        }
    })
}

/// Read up to `limit` bytes of the file at `path`, starting `offset` bytes
/// in, into `buffers` one after another (the page cache's pages: see
/// src/cache.rs). Returns how many bytes were read, which is short at the
/// end of the file or of `limit`.
pub fn read_at(path: &str, offset: u64, limit: u64, buffers: &mut [&mut [u8]]) -> Option<usize> {
    with_root_dir(|root| {
        let mut file = root.open_file(relative(path)).ok()?;
        if file.seek(SeekFrom::Start(offset)).ok()? != offset {
            return Some(0); // starts past the end
        }
        let mut total = 0usize;
        for buffer in buffers.iter_mut() {
            let mut filled = 0;
            while filled < buffer.len() && ((total + filled) as u64) < limit {
                let want = (buffer.len() - filled).min((limit - (total + filled) as u64) as usize);
                let count = file.read(&mut buffer[filled..filled + want]).ok()?;
                if count == 0 {
                    return Some(total + filled);
                }
                filled += count;
            }
            total += filled;
            if filled < buffer.len() {
                break;
            }
        }
        Some(total)
    })
}

/// Bring the file at `path` up to date with the page cache's copy, in one
/// mount: cut off whatever is on the disk past its first `keep` bytes (a
/// stale tail, after the file was shortened in the cache), write each
/// `(offset, bytes)` piece, filling any gap before it with zeros, then make
/// the file exactly `size` bytes long, again with zeros if it grows.
pub fn write_back(path: &str, keep: u64, pieces: &[(u64, &[u8])], size: u64) -> Option<()> {
    with_root_dir(|root| {
        let mut file = root.open_file(relative(path)).ok()?;
        let mut length = file.seek(SeekFrom::End(0)).ok()?;
        if length > keep {
            file.seek(SeekFrom::Start(keep)).ok()?;
            file.truncate().ok()?;
            length = keep;
        }
        for &(offset, bytes) in pieces {
            if offset > length {
                file.seek(SeekFrom::Start(length)).ok()?;
                write_zeros(&mut file, offset - length)?;
            } else {
                file.seek(SeekFrom::Start(offset)).ok()?;
            }
            file.write_all(bytes).ok()?;
            length = length.max(offset + bytes.len() as u64);
        }
        if length < size {
            file.seek(SeekFrom::Start(length)).ok()?;
            write_zeros(&mut file, size - length)?;
        } else if length > size {
            file.seek(SeekFrom::Start(size)).ok()?;
            file.truncate().ok()?;
        }
        file.flush().ok()
    })
}

fn write_zeros(file: &mut impl Write, mut count: u64) -> Option<()> {
    let zeros = [0u8; SECTOR_SIZE];
    while count > 0 {
        let n = count.min(SECTOR_SIZE as u64) as usize;
        file.write_all(&zeros[..n]).ok()?;
        count -= n as u64;
    }
    Some(())
}

/// Create the file at `path` (its parent directory must already exist), or
/// replace the contents of the one already there, with `data`.
pub fn write_file(path: &str, data: &[u8]) -> Option<()> {
    with_root_dir(|root| {
        let mut file = root.create_file(relative(path)).ok()?;
        file.truncate().ok()?; // create_file keeps an existing file's old contents
        file.write_all(data).ok()?;
        file.flush().ok()
    })
}

/// Create a directory at `path`. Succeeds if it already exists.
pub fn create_dir(path: &str) -> Option<()> {
    with_root_dir(|root| root.create_dir(relative(path)).ok().map(|_| ()))
}

/// Delete the file, or empty directory, at `path`.
pub fn remove(path: &str) -> Option<()> {
    with_root_dir(|root| root.remove(relative(path)).ok())
}

/// One entry from `list_dir`.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// List the directory at `path` (`""` or `"/"` for the root), skipping the
/// `.` and `..` entries every subdirectory has.
pub fn list_dir(path: &str) -> Option<Vec<DirEntry>> {
    with_root_dir(|root| {
        let path = relative(path);
        let opened;
        let dir = if path.is_empty() {
            root
        } else {
            opened = root.open_dir(path).ok()?;
            &opened
        };
        let mut entries = Vec::new();
        for entry in dir.iter() {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            entries.push(DirEntry { name, is_dir: entry.is_dir(), size: entry.len() });
        }
        Some(entries)
    })
}

/// What `metadata` reports about a path.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub is_dir: bool,
    pub size: u64,
    /// The path spelled with each part's 8.3 short name, in capitals
    /// (`/DOCS/LONGFI~1.TXT`): the same for every way of naming the file.
    /// FAT matches names regardless of case and accepts either a long
    /// name or its short alias, so `/docs/LongFileName.txt` and
    /// `/DOCS/LONGFI~1.TXT` are one file. The page cache keys files by
    /// this, and `rename` compares it to tell whether two paths are the
    /// same file.
    pub canonical: String,
}

/// Whether `path` exists, and if so whether it's a directory, how big it
/// is, and its canonical spelling. The root directory always exists.
pub fn metadata(path: &str) -> Option<Metadata> {
    let path = relative(path).trim_end_matches('/');
    if path.is_empty() {
        return Some(Metadata { is_dir: true, size: 0, canonical: String::from("/") });
    }
    with_root_dir(|root| {
        let mut dir = root.clone();
        let mut canonical = String::new();
        let mut parts = path.split('/').filter(|p| !p.is_empty()).peekable();
        while let Some(name) = parts.next() {
            let entry = dir.iter().filter_map(|e| e.ok()).find(|entry| {
                entry.file_name().eq_ignore_ascii_case(name) || entry.short_file_name().eq_ignore_ascii_case(name)
            })?;
            canonical.push('/');
            canonical.push_str(&entry.short_file_name().to_ascii_uppercase());
            if parts.peek().is_none() {
                return Some(Metadata { is_dir: entry.is_dir(), size: entry.len(), canonical });
            }
            if !entry.is_dir() {
                return None;
            }
            dir = entry.to_dir();
        }
        None
    })
}

/// Move or rename the file or directory at `from` to `to`. `to` must not
/// already exist (FAT can't replace an entry in place).
pub fn rename(from: &str, to: &str) -> Option<()> {
    with_root_dir(|root| root.rename(relative(from), root, relative(to)).ok())
}
