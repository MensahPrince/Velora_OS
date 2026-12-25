//! Programs from elsewhere (see apps.md). Each source has a directory of its
//! own in `/apps`, and its programs run with that as their root, so they find
//! their own libraries and can't overwrite Velora's files. The kernel lets
//! them see a person's files, the devices and `/tmp` all the same.
//!
//! There's one source so far: Alpine Linux, whose own `apk` does the work.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, chroot, symlink};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus};

pub const APPS: &str = "/apps";
pub const ALPINE: &str = "/apps/alpine";
/// The program that's all this, for people and for the menu.
pub const PROGRAM: &str = "/bin/apps";
/// A link to it for each command there is, to be typed by its name.
const LINKS: &str = "/apps/bin";
/// The commands that came with the source itself, which nobody asked for. It's
/// written last when the source is set up, so without it that isn't done.
const OWN: &str = "/apps/alpine/.velora-own";

const APK: &str = "/usr/libexec/apk";
const KEYS: &str = "/usr/share/apk/keys";
const CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";
const REPOSITORIES: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.25/main\nhttps://dl-cdn.alpinelinux.org/alpine/v3.25/community\n";
/// What's there from the start: the directories, a shell for the packages'
/// own scripts, and what's needed to reach the network safely.
pub const BASE: [&str; 4] = ["alpine-baselayout", "busybox", "busybox-binsh", "ca-certificates-bundle"];

/// Where a source has its commands, as its programs look for them.
const PLACES: [&str; 6] = ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"];
const VELORAS: [&str; 6] = ["/bin", "/", "/usr/bin", "/usr/sbin", "/usr/local/bin", "/sbin"];

/// Whether there's anything at `path`, be it a link to nothing: a link of the
/// source's is meant for its own root.
fn is_there(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|about| about.is_symlink() || about.is_file() && about.permissions().mode() & 0o111 != 0)
}

/// Where the command `name` is, from its source's root.
pub fn find(name: &str) -> Option<String> {
    if name.contains('/') {
        return (name.starts_with('/') && is_there(&format!("{ALPINE}{name}"))).then(|| name.to_string());
    }
    PLACES.iter().map(|place| format!("{place}/{name}")).find(|path| !name.is_empty() && is_there(&format!("{ALPINE}{path}")))
}

/// Go on as the program `name`. Comes back only if that fails.
pub fn run(name: &str, words: &[String]) -> io::Error {
    let Some(program) = find(name) else { return io::Error::other("it isn't installed") };
    let place = std::env::current_dir().ok();
    if let Err(error) = chroot(ALPINE) {
        let root_only = error.kind() == io::ErrorKind::PermissionDenied;
        return if root_only { io::Error::other("only root can run apps so far") } else { error };
    }
    // Where one is, if it's seen from there too: a person's files are.
    if !place.is_some_and(|place| std::env::set_current_dir(place).is_ok()) {
        let _ = std::env::set_current_dir("/");
    }
    let mut command = Command::new(program);
    command.arg0(name).args(words).env("PATH", PLACES.join(":"));
    // GTK would draw with the graphics card, for which there's no driver.
    if std::env::var_os("GSK_RENDERER").is_none() {
        command.env("GSK_RENDERER", "cairo");
    }
    command.exec()
}

/// Have `apk` do something to the source. What it says is for the person.
pub fn apk(words: &[&str]) -> io::Result<ExitStatus> {
    Command::new(APK).args(["--root", ALPINE]).args(words).env("SSL_CERT_FILE", CERTIFICATES).status()
}

pub fn is_set_up() -> bool {
    Path::new(OWN).exists()
}

/// Make the source's directory, with the little that every app needs. If it
/// was interrupted before, it goes on from there.
pub fn set_up() -> io::Result<()> {
    let at = |path: &str| format!("{ALPINE}{path}");
    fs::create_dir_all(at("/etc/apk/keys"))?;
    for key in fs::read_dir(KEYS)?.flatten() {
        fs::copy(key.path(), Path::new(&at("/etc/apk/keys")).join(key.file_name()))?;
    }
    fs::write(at("/etc/apk/repositories"), REPOSITORIES)?;
    let words: Vec<&str> = ["--initdb", "--update-cache", "add"].into_iter().chain(BASE).collect();
    if !apk(&words)?.success() {
        return Err(io::Error::other("Alpine's first packages couldn't be installed: is there a network?"));
    }
    // To be seen in a list of the root, like the rest of what's shared.
    fs::create_dir_all(at("/usb"))?;
    let own: Vec<String> = commands().into_iter().collect();
    fs::write(at("/.velora-new"), own.join("\n"))?;
    fs::rename(at("/.velora-new"), OWN)
}

/// Every command the source has, but those that BusyBox does: Velora has it.
fn commands() -> BTreeSet<String> {
    let entries = PLACES.iter().filter_map(|place| fs::read_dir(format!("{ALPINE}{place}")).ok()).flatten().flatten();
    entries
        .filter(|entry| is_there(&entry.path().to_string_lossy()))
        .filter(|entry| !fs::read_link(entry.path()).is_ok_and(|to| to.ends_with("busybox")))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// Have a link for each command that was installed, and no others. Velora's
/// own go first, so there's none for a command that it has.
pub fn link_commands() -> io::Result<()> {
    let own: BTreeSet<String> = fs::read_to_string(OWN)?.lines().map(String::from).collect();
    let veloras = |name: &str| VELORAS.iter().any(|place| Path::new(place).join(name).is_file());
    let wanted: BTreeSet<String> = commands().into_iter().filter(|name| !own.contains(name) && !veloras(name)).collect();
    fs::create_dir_all(LINKS)?;
    let there: BTreeSet<String> = fs::read_dir(LINKS)?.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect();
    for name in there.difference(&wanted) {
        fs::remove_file(Path::new(LINKS).join(name))?;
    }
    for name in wanted.difference(&there) {
        symlink(PROGRAM, Path::new(LINKS).join(name))?;
    }
    // The desktop looks at this directory, and then for what's in the menu.
    fs::write(Path::new(APPS).join("changed"), "")
}
