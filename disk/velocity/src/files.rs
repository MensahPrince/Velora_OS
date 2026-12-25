//! What Equinox, the file manager, does to files: list, name, copy, move,
//! throw away and put back. Nothing here draws.
//!
//! - Nothing is ever written over. What has to make room goes to the Trash.
//! - A link is handled as a link: what it leads to is left alone.
//! - The Trash is where Linux's desktops have it (freedesktop.org's "Trash
//!   specification"), so other programs find it too.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, FileTimes, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{clock, sys};

/// Something in a folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub path: PathBuf,
    /// Its name, fit to be shown.
    pub name: String,
    pub folder: bool,
    pub size: u64,
    /// In seconds after 1970 began.
    pub changed: i64,
    /// If it's in the Trash: where it was.
    pub from: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum By {
    #[default]
    Name,
    Size,
    Changed,
}

/// A path's last part, without what would do something odd on the screen.
pub fn shown(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().chars().map(|one| if one.is_control() { '\u{FFFD}' } else { one }).collect()
}

pub(crate) fn entry(path: PathBuf) -> Option<Entry> {
    let own = fs::symlink_metadata(&path).ok()?;
    // (A link to a folder can be opened as one.)
    let about = if own.is_symlink() { fs::metadata(&path).unwrap_or(own) } else { own };
    let changed = match about.modified().ok()?.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        Err(before) => -(before.duration().as_secs() as i64),
    };
    Some(Entry { name: shown(&path), folder: about.is_dir(), size: if about.is_dir() { 0 } else { about.len() }, changed, from: None, path })
}

/// What's in a folder, in no order.
pub fn list(folder: &Path, hidden: bool) -> io::Result<Vec<Entry>> {
    let all = fs::read_dir(folder)?.flatten();
    Ok(all.filter(|one| hidden || !one.file_name().as_bytes().starts_with(b".")).filter_map(|one| entry(one.path())).collect())
}

/// Folders first; numbers in names count as numbers, so 9 is before 10.
pub fn sort(entries: &mut [Entry], by: By, backwards: bool) {
    entries.sort_by_cached_key(|entry| (key(&entry.name), entry.path.clone()));
    match by {
        By::Name => {}
        By::Size => entries.sort_by_key(|entry| entry.size),
        By::Changed => entries.sort_by_key(|entry| entry.changed),
    }
    if backwards {
        entries.reverse();
    }
    entries.sort_by_key(|entry| !entry.folder);
}

fn key(name: &str) -> Vec<(u128, String)> {
    let (mut parts, mut rest) = (Vec::new(), name);
    while !rest.is_empty() {
        let words = rest.trim_start_matches(|one: char| !one.is_ascii_digit());
        let after = words.trim_start_matches(|one: char| one.is_ascii_digit());
        let number = words[..words.len() - after.len()].parse().unwrap_or(u128::MAX);
        parts.push((0, rest[..rest.len() - words.len()].to_lowercase()));
        parts.push((number, String::new()));
        rest = after;
    }
    parts
}

/// How large something is, in words.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1024 {
        return if bytes == 1 { "1 byte".into() } else { format!("{bytes} bytes") };
    }
    let (mut size, mut unit) = (bytes as f64 / 1024.0, 0);
    while size >= 999.5 && unit + 1 < UNITS.len() {
        (size, unit) = (size / 1024.0, unit + 1);
    }
    if size < 9.95 && (size * 10.0).round() % 10.0 != 0.0 { format!("{size:.1} {}", UNITS[unit]) } else { format!("{size:.0} {}", UNITS[unit]) }
}

/// Why a name can't be given in `folder`. `own` is the one it has now.
pub fn fault(folder: &Path, name: &str, own: Option<&OsStr>) -> Option<String> {
    if name.trim().is_empty() {
        return Some("It needs a name.".into());
    }
    if name == "." || name == ".." || name.contains(['/', '\0']) {
        return Some("A name can’t be “.” or “..”, or have a “/” in it.".into());
    }
    if name.len() > 255 {
        return Some("That’s too long.".into());
    }
    let taken = own != Some(OsStr::new(name)) && is_there(&folder.join(name));
    taken.then(|| format!("“{name}” is taken. Try another name."))
}

pub fn is_there(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Where the name ends and the kind begins: ".txt" of "a.txt". Folders have
/// no kind, and neither have ".profile" and "a.".
pub fn stem(name: &str, folder: bool) -> usize {
    match name.rfind('.') {
        Some(at) if !folder && at > 0 && at + 1 < name.len() => at,
        _ => name.len(),
    }
}

/// `name`, or with a number if that's taken: "plan 2.md".
pub fn free_name(folder: &Path, name: &OsStr, is_folder: bool) -> PathBuf {
    let plain = folder.join(name);
    if !is_there(&plain) {
        return plain;
    }
    let bytes = name.as_bytes();
    // (Names needn't be text.)
    let end = name.to_str().map_or(bytes.len(), |name| stem(name, is_folder));
    let numbered = |number: u32| {
        let number = format!(" {number}");
        // The longest name has 255 bytes, and letters aren't cut in two.
        let mut most = end.min(255usize.saturating_sub(number.len() + bytes.len() - end));
        while name.to_str().is_some_and(|name| !name.is_char_boundary(most)) {
            most -= 1;
        }
        folder.join(OsString::from_vec([&bytes[..most], number.as_bytes(), &bytes[end..]].concat()))
    };
    (2..).map(numbered).find(|path| !is_there(path)).unwrap_or(plain)
}

pub fn new_folder(folder: &Path) -> io::Result<PathBuf> {
    let path = free_name(folder, OsStr::new("New folder"), true);
    fs::create_dir(&path)?;
    Ok(path)
}

pub fn rename(path: &Path, name: &str) -> io::Result<PathBuf> {
    guard(path)?;
    let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
    if let Some(fault) = fault(folder, name, path.file_name()) {
        return Err(io::Error::other(fault));
    }
    let to = folder.join(name);
    fs::rename(path, &to)?;
    Ok(to)
}

/// Where a person's own files are.
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_absolute() && home.is_dir()).unwrap_or("/".into())
}

/// The system couldn't go on without what's straight in "/" and the way to
/// the home folder: that stays where it is.
fn guard(path: &Path) -> io::Result<()> {
    let real = match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(folder)), Some(name)) => folder.join(name),
        _ => path.to_path_buf(),
    };
    let home = fs::canonicalize(home()).unwrap_or_else(|_| home());
    if real.components().count() <= 2 || home.starts_with(&real) || trash().starts_with(&real) {
        return Err(io::Error::other("Velora needs it where it is"));
    }
    Ok(())
}

/// What's to be done, away from the window, as it may take long.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Work {
    Put { what: Vec<PathBuf>, to: PathBuf, moving: bool, clash: Clash },
    Trash(Vec<PathBuf>),
    /// Out of the Trash, to where they were.
    PutBack(Vec<Entry>),
    /// Out of the Trash, for good.
    Erase(Vec<Entry>),
}

/// What to do about a name that's taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Clash {
    KeepBoth,
    /// The one that's there goes to the Trash.
    Replace,
}

/// How far it is. Another thread can look, and have it stopped.
#[derive(Default)]
pub struct Progress {
    pub bytes: AtomicU64,
    pub stop: AtomicBool,
}

/// What came of it. What went wrong with one doesn't keep it from the others.
#[derive(Default, Debug)]
pub struct Outcome {
    /// Where things are now.
    pub done: Vec<PathBuf>,
    /// What's in the Trash because of it.
    pub trashed: Vec<Entry>,
    pub trouble: Option<String>,
}

pub fn perform(work: &Work, progress: &Progress) -> Outcome {
    let mut outcome = Outcome::default();
    let mut failed = 0;
    let mut note = |path: &Path, error: io::Error| {
        failed += 1;
        // Being told to stop is no trouble.
        if outcome.trouble.is_none() && error.kind() != ErrorKind::Interrupted {
            outcome.trouble = Some(format!("“{}”: {}", shown(path), why(&error)));
        }
    };
    match work {
        Work::Put { what, to, moving, clash } => {
            for path in what {
                match put(path, to, *moving, *clash, progress) {
                    Ok((path, trashed)) => {
                        outcome.done.push(path);
                        outcome.trashed.extend(trashed);
                    }
                    Err(error) => note(path, error),
                }
            }
        }
        Work::Trash(what) => {
            for path in what {
                match throw_away(path, progress) {
                    Ok(entry) => outcome.trashed.push(entry),
                    Err(error) => note(path, error),
                }
            }
        }
        Work::PutBack(what) => {
            for entry in what {
                match put_back(entry, progress) {
                    Ok(path) => outcome.done.push(path),
                    Err(error) => note(Path::new(&entry.name), error),
                }
            }
        }
        Work::Erase(what) => {
            for entry in what {
                let erased = if progress.stop.load(Relaxed) { Err(ErrorKind::Interrupted.into()) } else { erase(entry) };
                if let Err(error) = erased {
                    note(Path::new(&entry.name), error);
                }
            }
        }
    }
    if let Some(trouble) = &mut outcome.trouble
        && failed > 1
    {
        trouble.push_str(&format!(" (and {} more)", failed - 1));
    }
    outcome
}

/// An error in words, without its number.
pub fn why(error: &io::Error) -> String {
    let text = error.to_string();
    text.split(" (os error").next().unwrap_or_default().to_string()
}

fn put(path: &Path, to: &Path, moving: bool, clash: Clash, progress: &Progress) -> io::Result<(PathBuf, Option<Entry>)> {
    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let about = fs::symlink_metadata(path)?;
    let real = fs::canonicalize(to)?;
    if about.is_dir() && real.starts_with(fs::canonicalize(path)?) {
        return Err(io::Error::other("a folder can’t go into itself"));
    }
    let same = path.parent().is_some_and(|parent| fs::canonicalize(parent).is_ok_and(|parent| parent == real));
    if moving {
        guard(path)?;
        if same {
            return Ok((path.to_path_buf(), None));
        }
    }
    let plain = to.join(name);
    if clash == Clash::KeepBoth || same || !is_there(&plain) {
        let target = free_name(to, name, about.is_dir());
        transfer(path, &target, moving, progress)?;
        return Ok((target, None));
    }
    // What's there makes room only once the other is complete beside it.
    let beside = free_name(to, OsStr::new(".equinox-new"), true);
    transfer(path, &beside, moving, progress)?;
    let made_room = throw_away(&plain, progress).and_then(|old| fs::rename(&beside, &plain).map(|()| old));
    match made_room {
        Ok(old) => Ok((plain, Some(old))),
        Err(error) => {
            // Then it's as if nothing had happened.
            if moving {
                let _ = transfer(&beside, path, true, progress);
            } else {
                let _ = remove(&beside);
            }
            Err(error)
        }
    }
}

/// Copy or move to a name that's free. If it fails, nothing is left of it.
fn transfer(from: &Path, to: &Path, moving: bool, progress: &Progress) -> io::Result<()> {
    if progress.stop.load(Relaxed) {
        return Err(ErrorKind::Interrupted.into());
    }
    if moving {
        match fs::rename(from, to) {
            Err(error) if error.kind() == ErrorKind::CrossesDevices => {}
            done => return done,
        }
        // It's on another disk, so it's copied; but not if it couldn't be
        // taken away there.
        sys::may_write(from.parent().unwrap_or(from))?;
    }
    if let Err(error) = copy(from, to, progress) {
        if error.kind() != ErrorKind::AlreadyExists {
            let _ = remove(to);
        }
        return Err(error);
    }
    // (From here on the copy is the one that counts, whatever happens.)
    if moving { remove(from).map_err(|error| io::Error::new(error.kind(), format!("it was copied, but can’t be taken away: {}", why(&error)))) } else { Ok(()) }
}

fn copy(from: &Path, to: &Path, progress: &Progress) -> io::Result<()> {
    let about = fs::symlink_metadata(from)?;
    if about.is_symlink() {
        return symlink(fs::read_link(from)?, to);
    }
    if about.is_dir() {
        // Nobody else looks inside before it's complete.
        DirBuilder::new().mode(0o700).create(to)?;
        for one in fs::read_dir(from)? {
            let one = one?;
            copy(&one.path(), &to.join(one.file_name()), progress)?;
        }
        return keep_facts(&File::open(to)?, &about);
    }
    if !about.is_file() {
        // (Reading from a device or a pipe might never end.)
        return Err(io::Error::other(format!("“{}” is no ordinary file", shown(from))));
    }
    let mut source = File::open(from)?;
    let mut target = OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
    let mut piece = vec![0; 256 << 10];
    loop {
        if progress.stop.load(Relaxed) {
            return Err(ErrorKind::Interrupted.into());
        }
        let count = match source.read(&mut piece) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        target.write_all(&piece[..count])?;
        progress.bytes.fetch_add(count as u64, Relaxed);
    }
    keep_facts(&target, &about)
}

/// Who may do what with it, and when it was changed.
fn keep_facts(file: &File, about: &Metadata) -> io::Result<()> {
    // (Not that it runs as its owner: the copy may have another.)
    file.set_permissions(Permissions::from_mode(about.permissions().mode() & 0o777))?;
    // Not every kind of disk can keep the time.
    if let Ok(changed) = about.modified() {
        let _ = file.set_times(FileTimes::new().set_modified(changed));
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
}

/// The Trash: the things are in `files`, and in `info` is where they were.
pub fn trash() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|place| place.is_absolute());
    let data = data.unwrap_or_else(|| home().join(".local/share"));
    fs::canonicalize(&data).unwrap_or(data).join("Trash")
}

fn info_of(name: &OsStr) -> PathBuf {
    let mut name = name.to_os_string();
    name.push(".trashinfo");
    trash().join("info").join(name)
}

fn throw_away(path: &Path, progress: &Progress) -> io::Result<Entry> {
    guard(path)?;
    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let folder = fs::canonicalize(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
    let from = folder.join(name);
    if from.starts_with(trash()) {
        return Err(io::Error::other("it’s in the Trash already"));
    }
    let is_folder = fs::symlink_metadata(path)?.is_dir();
    for part in ["files", "info"] {
        DirBuilder::new().recursive(true).mode(0o700).create(trash().join(part))?;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64);
    let text = format!("[Trash Info]\nPath={}\nDeletionDate={}\n", escaped(&from), clock::stamp(now));
    // Its name there is free in both places.
    let mut wanted = name.as_bytes()[..name.len().min(255 - ".trashinfo".len() - 8)].to_vec();
    while name.to_str().is_some() && std::str::from_utf8(&wanted).is_err() {
        wanted.pop();
    }
    let wanted = OsString::from_vec(wanted);
    let mut number = 1;
    let (place, info) = loop {
        let mut there = wanted.clone();
        if number > 1 {
            there.push(format!(" {number}"));
        }
        number += 1;
        let place = trash().join("files").join(&there);
        if is_there(&place) {
            continue;
        }
        let info = info_of(&there);
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())?;
                break (place, info);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = transfer(path, &place, true, progress) {
        // (A copy that couldn't be taken away from there has to stay known.)
        if !is_there(&place) {
            let _ = fs::remove_file(&info);
        }
        return Err(error);
    }
    Ok(Entry { path: place, name: shown(name.as_ref()), folder: is_folder, size: 0, changed: now, from: Some(from) })
}

/// What's in the Trash. `changed` is when it came there.
pub fn trashed() -> Vec<Entry> {
    let Ok(all) = fs::read_dir(trash().join("files")) else { return Vec::new() };
    let about = |path: PathBuf| {
        let mut entry = entry(path)?;
        let text = fs::read_to_string(info_of(entry.path.file_name()?)).unwrap_or_default();
        let fact = |name: &str| text.lines().find_map(|line| line.strip_prefix(name));
        entry.from = fact("Path=").map(unescaped).filter(|path| path.is_absolute() && path.file_name().is_some());
        if let Some(from) = &entry.from {
            entry.name = shown(from);
        }
        if let Some(when) = fact("DeletionDate=").and_then(clock::seconds) {
            entry.changed = when;
        }
        // (A link leads somewhere else from here.)
        entry.folder = fs::symlink_metadata(&entry.path).ok()?.is_dir();
        Some(entry)
    };
    all.flatten().filter_map(|one| about(one.path())).collect()
}

/// Whether it's still what `entry` says, and in the Trash.
fn in_trash(entry: &Entry) -> io::Result<OsString> {
    let name = entry.path.file_name().ok_or(ErrorKind::InvalidInput)?;
    if entry.path != trash().join("files").join(name) {
        return Err(io::Error::other("it isn’t in the Trash"));
    }
    Ok(name.to_os_string())
}

fn put_back(entry: &Entry, progress: &Progress) -> io::Result<PathBuf> {
    let name = in_trash(entry)?;
    // If nobody knows where it was, it's put where it's seen.
    let from = entry.from.clone().unwrap_or_else(|| home().join(&name));
    let folder = from.parent().ok_or(ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    let to = free_name(folder, from.file_name().ok_or(ErrorKind::InvalidInput)?, entry.folder);
    transfer(&entry.path, &to, true, progress)?;
    let _ = fs::remove_file(info_of(&name));
    Ok(to)
}

fn erase(entry: &Entry) -> io::Result<()> {
    let name = in_trash(entry)?;
    // Folders that nobody may write in can be thrown away too.
    if fs::symlink_metadata(&entry.path)?.is_dir() {
        let _ = fs::set_permissions(&entry.path, Permissions::from_mode(0o700));
    }
    remove(&entry.path)?;
    let _ = fs::remove_file(info_of(&name));
    Ok(())
}

/// As in the address of a web page: all but plain letters are `%` and two
/// digits.
pub(crate) fn escaped(path: &Path) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte);
    path.as_os_str().as_bytes().iter().map(|&byte| if plain(byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect()
}

pub(crate) fn unescaped(text: &str) -> PathBuf {
    let (mut bytes, mut rest) = (Vec::new(), text.as_bytes());
    while let [first, more @ ..] = rest {
        let digit = |at: usize| more.get(at).and_then(|&digit| (digit as char).to_digit(16));
        match (first, digit(0), digit(1)) {
            (b'%', Some(high), Some(low)) => {
                bytes.push((high * 16 + low) as u8);
                rest = &more[2..];
            }
            _ => {
                bytes.push(*first);
                rest = more;
            }
        }
    }
    // (Nothing in it leads up again.)
    let path = PathBuf::from(OsString::from_vec(bytes));
    if path.components().any(|part| part == Component::ParentDir) { PathBuf::new() } else { path }
}

/// What can be done with a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Text,
    /// It can be started: one of Linux or of Windows.
    Program,
    Other,
}

pub fn kind(path: &Path) -> io::Result<Kind> {
    if !fs::metadata(path)?.is_file() {
        return Ok(Kind::Other);
    }
    let mut start = Vec::new();
    File::open(path)?.take(4096).read_to_end(&mut start)?;
    if start.starts_with(b"\x7FELF") || start.starts_with(b"MZ") && start.contains(&0) {
        return Ok(Kind::Program);
    }
    // (The last letter may be cut in two.)
    let text = std::str::from_utf8(&start).map_or_else(|error| error.error_len().is_none(), |_| true);
    Ok(if text && !start.contains(&0) { Kind::Text } else { Kind::Other })
}

/// Whether the system tells what's there when it's asked, so that it isn't on
/// any disk. Reading it may have to wait for something to happen.
pub fn is_told(path: &Path) -> bool {
    ["/proc", "/sys", "/dev"].iter().any(|place| path.starts_with(place))
}

/// What something is, in words, and how a text begins.
pub fn describe(entry: &Entry) -> (String, Option<String>) {
    const ENDS: [(&str, &str); 34] = [
        ("md", "Markdown text"), ("txt", "Text"), ("log", "Log"), ("rs", "Rust code"), ("c", "C code"), ("h", "C header"), ("cpp", "C++ code"), ("go", "Go code"), ("py", "Python program"), ("js", "JavaScript"), ("sh", "Shell script"),
        ("toml", "TOML settings"), ("json", "JSON data"), ("yml", "YAML settings"), ("yaml", "YAML settings"), ("xml", "XML data"), ("csv", "Table"), ("html", "Web page"), ("css", "Style sheet"), ("lua", "Lua code"),
        ("png", "PNG picture"), ("jpg", "JPEG picture"), ("jpeg", "JPEG picture"), ("gif", "GIF picture"), ("svg", "SVG drawing"), ("bmp", "BMP picture"), ("pdf", "PDF document"), ("zip", "ZIP archive"), ("gz", "Packed file"), ("tar", "Archive"),
        ("mp3", "Sound"), ("wav", "Sound"), ("mp4", "Video"), ("dll", "Windows library"),
    ];
    if entry.folder {
        return ("Folder".into(), None);
    }
    if is_told(&entry.path) {
        return ("From the system".into(), None);
    }
    let kind = kind(&entry.path);
    let mut start = Vec::new();
    if matches!(kind, Ok(Kind::Text | Kind::Program)) {
        let _ = File::open(&entry.path).and_then(|file| file.take(2048).read_to_end(&mut start));
    }
    let text = matches!(kind, Ok(Kind::Text)).then(|| String::from_utf8_lossy(&start).trim_end_matches('\u{FFFD}').to_string());
    let end = entry.name[stem(&entry.name, false)..].trim_start_matches('.').to_lowercase();
    let words = match (ENDS.iter().find(|(known, _)| *known == end), kind) {
        (Some((_, words)), _) => words,
        (None, Ok(Kind::Text)) if start.is_empty() => "Empty file",
        (None, Ok(Kind::Text)) => "Text",
        (None, Ok(Kind::Program)) if start.starts_with(b"MZ") => "Windows program",
        (None, Ok(Kind::Program)) => "Linux program",
        _ => "File",
    };
    (words.into(), text.filter(|text| !text.is_empty()))
}

/// What one may do with it.
pub fn may(path: &Path) -> &'static str {
    match (sys::may_read(path).is_ok(), sys::may_write(path).is_ok()) {
        (true, true) => "Read and change it",
        (true, false) => "Only read it",
        (false, true) => "Only change it",
        (false, false) => "Nothing",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Mutex;

    /// The place of the Trash is the same for all tests, so one at a time.
    static ONE: Mutex<()> = Mutex::new(());

    fn with_place(test: impl FnOnce(&Path)) {
        let _one = ONE.lock().unwrap_or_else(|broken| broken.into_inner());
        let place = std::env::temp_dir().join(format!("equinox-{}", std::process::id()));
        let _ = fs::remove_dir_all(&place);
        fs::create_dir_all(place.join("data")).unwrap();
        fs::create_dir_all(place.join("a")).unwrap();
        fs::create_dir_all(place.join("b")).unwrap();
        unsafe { std::env::set_var("XDG_DATA_HOME", place.join("data")) };
        test(&fs::canonicalize(&place).unwrap());
        fs::remove_dir_all(&place).unwrap();
    }

    #[test]
    fn tells_what_things_are() {
        with_place(|place| {
            let tell = |name: &str, bytes: &[u8]| {
                fs::write(place.join(name), bytes).unwrap();
                describe(&entry(place.join(name)).unwrap())
            };
            assert_eq!(tell("plan.MD", b"# Plan\n"), ("Markdown text".into(), Some("# Plan\n".into())));
            assert_eq!(tell("notes", "ü".repeat(1500).as_bytes()), ("Text".into(), Some("ü".repeat(1024))));
            assert_eq!(tell("odd", format!("a{}", "ü".repeat(1500)).as_bytes()).1.unwrap().chars().count(), 1024);
            assert_eq!([tell("a.exe", b"MZ\0"), tell("ls", b"\x7FELF"), tell("x.png", b"\x89PNG\0"), tell("none", b""), tell("blob", b"\0")].map(|(words, text)| (words, text.is_none())), ["Windows program", "Linux program", "PNG picture", "Empty file", "File"].map(|words| (words.to_string(), true)));
            assert_eq!((may(&place.join("ls")), may(&place.join("not there"))), ("Read and change it", "Nothing"));
        });
    }

    /// All that's in a folder, but not when it was changed.
    fn all(folder: &Path) -> BTreeMap<PathBuf, String> {
        let mut found = BTreeMap::new();
        for one in fs::read_dir(folder).unwrap().flatten() {
            let (path, about) = (one.path(), fs::symlink_metadata(one.path()).unwrap());
            let what = if about.is_symlink() {
                format!("link {:?}", fs::read_link(&path).unwrap())
            } else if about.is_dir() {
                for (inner, what) in all(&path) {
                    found.insert(Path::new(&one.file_name()).join(inner), what);
                }
                "folder".into()
            } else {
                format!("{:o} {:?}", about.mode(), fs::read_to_string(&path).unwrap())
            };
            found.insert(one.file_name().into(), what);
        }
        found
    }

    fn work(work: Work) -> Outcome {
        perform(&work, &Progress::default())
    }

    fn put_all(what: &[PathBuf], to: &Path, moving: bool, clash: Clash) -> Outcome {
        work(Work::Put { what: what.to_vec(), to: to.into(), moving, clash })
    }

    fn some_tree(place: &Path) -> PathBuf {
        let tree = place.join("a/tree");
        fs::create_dir_all(tree.join("in/deeper")).unwrap();
        fs::write(tree.join("in/deeper/x.txt"), "x").unwrap();
        fs::write(tree.join("run"), "#!").unwrap();
        fs::set_permissions(tree.join("run"), Permissions::from_mode(0o755)).unwrap();
        symlink("/", tree.join("everything")).unwrap();
        symlink("nowhere", tree.join("broken")).unwrap();
        tree
    }

    #[test]
    fn copies_and_moves() {
        with_place(|place| {
            let (tree, b) = (some_tree(place), place.join("b"));
            let before = all(&tree);
            let copied = put_all(&[tree.clone()], &b, false, Clash::KeepBoth);
            assert!(copied.trouble.is_none(), "{copied:?}");
            assert_eq!((all(&tree), all(&b.join("tree"))), (before.clone(), before.clone()));
            assert_eq!(fs::metadata(tree.join("run")).unwrap().mtime(), fs::metadata(b.join("tree/run")).unwrap().mtime());
            // Again, and in its own folder: beside it.
            assert_eq!(put_all(&[tree.clone()], &b, false, Clash::KeepBoth).done, [b.join("tree 2")]);
            assert_eq!(put_all(&[tree.clone()], &place.join("a"), false, Clash::Replace).done, [place.join("a/tree 2")]);
            // Not into itself, not even by a way around.
            symlink(tree.join("in"), place.join("around")).unwrap();
            for to in [tree.clone(), tree.join("in/deeper"), place.join("around")] {
                for moving in [false, true] {
                    assert!(put_all(&[tree.clone()], &to, moving, Clash::KeepBoth).trouble.unwrap().contains("into itself"));
                }
            }
            assert_eq!(all(&tree), before);
            assert_eq!(put_all(&[tree.clone()], &b, true, Clash::KeepBoth).done, [b.join("tree 3")]);
            assert!(!tree.exists());
            assert_eq!(all(&b.join("tree 3")), before);
            // Moved to where it is.
            assert_eq!(put_all(&[b.join("tree")], &b, true, Clash::Replace).done, [b.join("tree")]);
            assert_eq!(all(&b.join("tree")), before);
        });
    }

    #[test]
    fn replaces_what_can_be_had_back() {
        with_place(|place| {
            let (new, old) = (place.join("a/plan.md"), place.join("b/plan.md"));
            for moving in [false, true] {
                fs::write(&new, "new").unwrap();
                fs::write(&old, "old").unwrap();
                let outcome = put_all(&[new.clone()], &place.join("b"), moving, Clash::Replace);
                assert_eq!((outcome.done, outcome.trouble), (vec![old.clone()], None));
                assert_eq!((fs::read_to_string(&old).unwrap().as_str(), new.exists()), ("new", !moving));
                assert_eq!(fs::read_to_string(&outcome.trashed[0].path).unwrap(), "old");
                assert_eq!(all(&place.join("b")).len(), 1);
            }
        });
    }

    #[test]
    fn trash_and_back() {
        with_place(|place| {
            let odd = OsString::from_vec(b"100% \xFF\n\xC3\xBC.txt".to_vec());
            let long = "ü".repeat(127);
            let mut what = vec![some_tree(place)];
            for name in [&odd, OsStr::new(&long), OsStr::new("same")] {
                fs::write(place.join("a").join(name), "1").unwrap();
                what.push(place.join("a").join(name));
            }
            let before = all(&place.join("a").join("tree"));
            fs::write(place.join("b/same"), "2").unwrap();
            what.push(place.join("b/same"));
            let outcome = work(Work::Trash(what.clone()));
            assert!(outcome.trouble.is_none(), "{outcome:?}");
            assert!(all(&place.join("a")).is_empty() && all(&place.join("b")).is_empty());
            // What the files say is what was done.
            let mut found = trashed();
            found.sort_by_key(|entry| entry.path.clone());
            let mut expected = outcome.trashed.clone();
            expected.sort_by_key(|entry| entry.path.clone());
            assert_eq!(found.iter().map(|one| (&one.path, &one.from, &one.name, one.folder, one.changed)).collect::<Vec<_>>(),
                expected.iter().map(|one| (&one.path, &one.from, &one.name, one.folder, one.changed)).collect::<Vec<_>>());
            // One's place is taken, and another's folder is gone.
            fs::write(place.join("a/same"), "3").unwrap();
            fs::remove_dir(place.join("b")).unwrap();
            let back = work(Work::PutBack(found));
            assert!(back.trouble.is_none(), "{back:?}");
            assert_eq!(all(&place.join("a/tree")), before);
            assert_eq!(["a/same", "a/same 2", "b/same"].map(|name| fs::read_to_string(place.join(name)).unwrap()), ["3", "1", "2"]);
            assert!(place.join("a").join(&odd).exists() && place.join("a").join(&long).exists());
            assert!(trashed().is_empty() && all(&trash().join("info")).is_empty());
        });
    }

    #[test]
    fn erases_only_the_trash() {
        with_place(|place| {
            let tree = some_tree(place);
            fs::write(place.join("b/keep"), "k").unwrap();
            symlink(place.join("b"), tree.join("to b")).unwrap();
            let gone = work(Work::Trash(vec![tree])).trashed;
            let not_there = Entry { path: place.join("b/keep"), from: None, ..gone[0].clone() };
            assert!(work(Work::Erase(vec![not_there.clone()])).trouble.is_some());
            assert!(work(Work::PutBack(vec![not_there])).trouble.is_some());
            assert!(work(Work::Erase(gone)).trouble.is_none());
            assert!(trashed().is_empty() && all(&trash().join("info")).is_empty());
            assert_eq!(fs::read_to_string(place.join("b/keep")).unwrap(), "k");
        });
    }

    #[test]
    fn keeps_what_velora_needs() {
        with_place(|place| {
            for path in ["/", "/bin", "/etc", "/usr/../etc"].map(PathBuf::from).into_iter().chain([home(), place.join("data"), trash()]) {
                assert!(work(Work::Trash(vec![path.clone()])).trouble.is_some(), "{path:?}");
                assert!(put_all(&[path.clone()], &place.join("b"), true, Clash::KeepBoth).trouble.is_some(), "{path:?}");
                assert!(rename(&path, "other").is_err(), "{path:?}");
            }
        });
    }

    #[test]
    fn trouble_leaves_things_alone() {
        with_place(|place| {
            let tree = some_tree(place);
            let before = all(&tree);
            let stopped = Progress::default();
            stopped.stop.store(true, Relaxed);
            for moving in [false, true] {
                let outcome = perform(&Work::Put { what: vec![tree.clone()], to: place.join("b"), moving, clash: Clash::KeepBoth }, &stopped);
                assert!(outcome.done.is_empty() && outcome.trouble.is_none());
            }
            // Something in it that can't be copied.
            let _listener = std::os::unix::net::UnixListener::bind(tree.join("socket")).unwrap();
            fs::write(place.join("a/fine"), "f").unwrap();
            let outcome = put_all(&[tree.clone(), place.join("a/fine"), place.join("a/none")], &place.join("b"), false, Clash::KeepBoth);
            assert_eq!(outcome.done, [place.join("b/fine")]);
            assert_eq!(outcome.trouble.unwrap(), "“tree”: “socket” is no ordinary file (and 1 more)");
            assert_eq!(all(&place.join("b")).len(), 1);
            fs::remove_file(tree.join("socket")).unwrap();
            assert_eq!(all(&tree), before);
        });
    }

    #[test]
    fn names() {
        with_place(|place| {
            let a = place.join("a");
            fs::write(a.join("one.txt"), "").unwrap();
            assert_eq!(free_name(&a, OsStr::new("one.txt"), false), a.join("one 2.txt"));
            assert_eq!(new_folder(&a).unwrap(), a.join("New folder"));
            assert_eq!(new_folder(&a).unwrap(), a.join("New folder 2"));
            let long = "ü".repeat(125) + ".txt";
            fs::write(a.join(&long), "").unwrap();
            let next = free_name(&a, OsStr::new(&long), false);
            assert!(next.file_name().unwrap().len() <= 255 && next.to_str().unwrap().ends_with("ü 2.txt"), "{next:?}");
            for bad in ["", "  ", ".", "..", "a/b", "one.txt", &"a".repeat(256)] {
                assert!(rename(&a.join("New folder"), bad).is_err(), "{bad}");
            }
            assert_eq!(rename(&a.join("New folder"), "new").unwrap(), a.join("new"));
            assert_eq!(rename(&a.join("new"), "new").unwrap(), a.join("new"));
        });
        assert_eq!([("a.txt", false), (".profile", false), ("a.", false), ("v1.2", true)].map(|(name, folder)| stem(name, folder)), [1, 8, 2, 4]);
        assert_eq!([0, 1, 1023, 1024, 1536, 10 * 1024, 1023 * 1024, 5 << 30].map(size), ["0 bytes", "1 byte", "1023 bytes", "1 KB", "1.5 KB", "10 KB", "1 MB", "5 GB"]);
        assert_eq!(size(u64::MAX), "16 EB");
    }

    #[test]
    fn in_order() {
        let one = |name: &str, folder, size| Entry { path: name.into(), name: name.into(), folder, size, changed: -(size as i64), from: None };
        let mut some = vec![one("b10", false, 1), one("B9", false, 2), one("z", true, 3), one("a", false, 4), one("99999999999999999999999999999999999999999999", false, 5)];
        let names = |some: &[Entry]| some.iter().map(|entry| entry.name.chars().take(3).collect::<String>()).collect::<Vec<_>>().join(" ");
        sort(&mut some, By::Name, false);
        assert_eq!(names(&some), "z 999 a B9 b10");
        sort(&mut some, By::Size, true);
        assert_eq!(names(&some), "z 999 a B9 b10");
        sort(&mut some, By::Changed, false);
        assert_eq!(names(&some), "z 999 a B9 b10");
    }

    #[test]
    fn kinds() {
        with_place(|place| {
            let path = place.join("a/file");
            for (bytes, what) in [(&b""[..], Kind::Text), (b"hi \xC3\xBC", Kind::Text), (b"MZ is text", Kind::Text), (b"MZ\0", Kind::Program), (b"\x7FELF\x02", Kind::Program), (b"\x89PNG\r\n\0", Kind::Other)] {
                fs::write(&path, bytes).unwrap();
                assert_eq!(kind(&path).unwrap(), what, "{bytes:?}");
            }
            fs::write(&path, "a".to_string() + &"ü".repeat(4096)).unwrap();
            assert_eq!(kind(&path).unwrap(), Kind::Text);
            assert_eq!(kind(Path::new("/dev/zero")).unwrap(), Kind::Other);
        });
    }
}
