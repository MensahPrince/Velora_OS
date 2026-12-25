//! Reading a text from a file, and saving it: whole or not at all wherever
//! that's possible, and in the form that it had.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, chown};
use std::path::{Path, PathBuf};

/// What's larger isn't opened: all of it is in memory, several times.
pub const LARGEST: u64 = 8 << 20;
const MOST_LINES: usize = 500_000;

/// What isn't shown of a file, but stays as it was.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Form {
    /// Its lines end as Windows has them.
    pub returns: bool,
    /// It begins with the mark that some programs of Windows put there.
    pub mark: bool,
}

/// By this one sees whether another program has changed a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp(i64, i64, u64);

pub fn stamp(path: &Path) -> Option<Stamp> {
    fs::metadata(path).ok().map(|about| Stamp(about.mtime(), about.mtime_nsec(), about.size()))
}

pub fn read(path: &Path) -> io::Result<(String, Form, Option<Stamp>)> {
    let about = fs::metadata(path)?;
    if about.is_dir() {
        return Err(io::Error::other("it’s a folder"));
    }
    // (Others, such as devices, may never end.)
    if !about.is_file() {
        return Err(io::Error::other("it isn’t a file with text"));
    }
    let stamp = stamp(path);
    let mut bytes = Vec::new();
    File::open(path)?.take(LARGEST + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LARGEST || bytes.iter().filter(|byte| **byte == b'\n').count() > MOST_LINES {
        return Err(io::Error::other("it’s too large to be opened here"));
    }
    let (text, form) = understand(bytes).ok_or_else(|| io::Error::other("what’s in it isn’t text"))?;
    Ok((text, form, stamp))
}

fn understand(bytes: Vec<u8>) -> Option<(String, Form)> {
    let mut text = String::from_utf8(bytes).ok().filter(|text| !text.contains('\0'))?;
    let mark = text.starts_with('\u{FEFF}');
    if mark {
        text.remove(0);
    }
    let count = |what: &str| text.matches(what).count();
    let returns = text.contains('\n') && count("\r\n") == count("\n");
    if returns {
        text = text.replace("\r\n", "\n");
    }
    Some((text, Form { returns, mark }))
}

pub fn bytes(lines: &[String], form: Form) -> Vec<u8> {
    let text = lines.join(if form.returns { "\r\n" } else { "\n" });
    if form.mark { [b"\xEF\xBB\xBF", text.as_bytes()].concat() } else { text.into_bytes() }
}

/// Save it. The new file takes the place of the old one only when it's
/// complete, with the same owner and the same rights.
pub fn save(path: &Path, bytes: &[u8]) -> io::Result<Option<Stamp>> {
    // (If it's a link, what that leads to is changed.)
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let old = match fs::metadata(&real) {
        Ok(about) => Some(about),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(old) = &old {
        if !old.is_file() {
            return Err(io::Error::other("there’s something else of that name"));
        }
        // (With a new file in its place, one could write what one mustn't.)
        OpenOptions::new().write(true).open(&real)?;
    }
    let beside = real.with_file_name(format!(".meridian-new-{}", std::process::id()));
    let _ = fs::remove_file(&beside);
    // If it has several names, all of them have to stay the same file.
    let in_place = old.as_ref().is_some_and(|old| old.nlink() > 1);
    let done = if in_place { Err(ErrorKind::PermissionDenied.into()) } else { write_beside(&beside, &real, old.as_ref(), bytes) };
    if let Err(error) = done {
        let _ = fs::remove_file(&beside);
        // No new file can be there, but the old one can still be written to.
        // (If the disk is full, it had better stay as it is.)
        if old.is_none() || !matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem) {
            return Err(error);
        }
        let mut file = OpenOptions::new().write(true).open(&real)?;
        file.write_all(bytes)?;
        file.set_len(bytes.len() as u64)?;
        file.sync_all()?;
    }
    Ok(stamp(&real))
}

fn write_beside(beside: &Path, real: &Path, old: Option<&fs::Metadata>, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(if old.is_some() { 0o600 } else { 0o666 }).open(beside)?;
    if let Some(old) = old {
        let new = file.metadata()?;
        if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
            chown(beside, Some(old.uid()), Some(old.gid())).map_err(|_| ErrorKind::PermissionDenied)?;
        }
        fs::set_permissions(beside, old.permissions())?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(beside, real)
}

/// The same file always has the same path, even if it isn't there yet.
pub fn full(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(real) = fs::canonicalize(&path) {
        return real;
    }
    match (path.parent().and_then(|folder| fs::canonicalize(folder).ok()), path.file_name()) {
        (Some(folder), Some(name)) => folder.join(name),
        _ => path,
    }
}

/// Whether it's more likely to be for a computer than for a person, by its
/// name and how it begins.
pub fn is_code(path: Option<&Path>, first_line: &str) -> bool {
    const ENDS: [&str; 45] = [
        "asm", "awk", "bash", "bat", "c", "cc", "cfg", "conf", "cpp", "css", "csv", "desktop", "diff", "go", "h", "hpp", "html", "ini", "java", "js", "json", "jsx", "kt", "ld", "lock", "lua", "mk", "patch", "php", "pl", "ps1", "py",
        "rb", "rs", "s", "service", "sh", "sql", "swift", "toml", "ts", "tsx", "xml", "yaml", "yml",
    ];
    if first_line.starts_with("#!") {
        return true;
    }
    let Some(path) = path else { return false };
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    match name.rsplit_once('.') {
        // (".profile" and the like)
        Some(("", _)) => true,
        Some((_, end)) if ENDS.contains(&end) => true,
        Some(_) => false,
        None => matches!(name.as_str(), "makefile" | "dockerfile" | "vagrantfile") || path.starts_with("/etc"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::Text;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn stays_the_same_if_nothing_is_changed() {
        for text in ["", "a", "a\n", "a\nb", "a\r\nb\r\n", "a\r\nb\n", "\u{FEFF}a\r\n", "\n\n", "a\rb", "\r\r\n", "ü\t\u{1b}"] {
            let (read, form) = understand(text.as_bytes().to_vec()).unwrap();
            assert_eq!(bytes(Text::new(&read).lines(), form), text.as_bytes(), "{text:?}");
        }
        assert_eq!((understand(b"\xFF".to_vec()), understand(b"a\0".to_vec())), (None, None));
    }

    #[test]
    fn saves_over_what_is_there() {
        let folder = std::env::temp_dir().join(format!("meridian-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let (file, link, other) = (folder.join("a.sh"), folder.join("link"), folder.join("other"));
        save(&file, b"one").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        symlink("a.sh", &link).unwrap();
        let stamp = save(&link, b"longer than that").unwrap();
        assert_eq!((fs::read(&file).unwrap(), fs::metadata(&file).unwrap().mode() & 0o777), (b"longer than that".to_vec(), 0o750));
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink() && stamp == super::stamp(&file));
        // With two names it stays one file.
        fs::hard_link(&file, &other).unwrap();
        save(&file, b"two").unwrap();
        assert_eq!((fs::read(&other).unwrap(), fs::metadata(&file).unwrap().nlink()), (b"two".to_vec(), 2));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
        assert!(save(&folder, b"x").is_err() && save(&folder.join("no/file"), b"x").is_err());
        assert!(read(&folder).is_err() && read(Path::new("/dev/zero")).is_err());
        assert_eq!(full(&folder.join("./new.txt")), fs::canonicalize(&folder).unwrap().join("new.txt"));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn tells_code_from_text() {
        let is = |name: &str| is_code(Some(Path::new(name)), "");
        assert!(["/a/b.rs", "Cargo.TOML", "Makefile", "/root/.profile", "/etc/passwd"].into_iter().all(is));
        assert!(!["/a/trip.txt", "plan.md", "notes", "a.b"].into_iter().any(is));
        assert!(is_code(None, "#!/bin/sh") && !is_code(None, "Dear"));
    }
}
