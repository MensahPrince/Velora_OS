// ============================================================
// build.rs
// Builds the second virtual disk (`fs.img`), the ext2 volume src/fs.rs
// mounts: compiles every program in disk/ (see DISK_PROGRAMS and
// C_PROGRAMS below) with the host toolchain (cross-compiling *for the
// host*, not this kernel's own custom target, since this code never runs
// inside the kernel itself), lays them out in a directory along with the
// rest of what belongs on the disk, and has `mke2fs` make a filesystem of
// that. `debugfs` then makes it all root's and adds the device files, which
// takes no privileges this way. These are real, independent tools, so the
// kernel's own code is checked against something else's idea of ext2.
//
// `fs.img` is written straight into the crate root (not `OUT_DIR`)
// because `Cargo.toml`'s `[package.metadata.bootimage] run-args` needs a
// stable, fixed path to hand QEMU as a second `-drive` — an `OUT_DIR`
// path changes with the build hash. It's a generated artifact, not
// source, so it's `.gitignore`d and rebuilt here whenever something that
// goes on it changes, rather than being checked in.
//
// This step is deliberately non-fatal if the host is missing `as`/`ld`
// (essentially never, since they ship with any Rust toolchain's linker)
// or `mke2fs`/`debugfs` (e2fsprogs): `cargo test`'s QEMU invocation never
// attaches the second drive at all (see Cargo.toml's `test-args` vs
// `run-args`), so tests must keep working with no `fs.img` present.
// `cargo run` does attach it unconditionally, so if there's no image from
// before, a placeholder (unformatted, all-zero) is still written even when
// the real toolchain is missing — QEMU needs *a* file to exist there
// regardless, and src/fs.rs treats a drive without an ext2 superblock as
// having no files rather than panicking. An image that's there stays as it
// is when a new one can't be made.
// ============================================================

use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// How big the volume is. The image is a sparse file: it takes only as much
/// room on this machine as what's on it.
const FS_IMAGE_SIZE_BYTES: u64 = 256 * 1024 * 1024;
/// An untouched copy of it, for scripts/make-disk.sh (see `main`).
const FRESH_IMAGE: &str = "target/fs-fresh.img";
/// How many files it can hold: a big source tree's worth.
const FS_INODES: u32 = 32768;

/// The device files in /dev: name, permissions, major and minor number, as
/// Linux numbers them. The four `tty`s and `console` are all the terminal.
const DEVICES: &[(&str, u32, u32, u32)] = &[
    ("null", 0o666, 1, 3),
    ("zero", 0o666, 1, 5),
    ("random", 0o666, 1, 8),
    ("urandom", 0o666, 1, 9),
    ("wifi", 0o644, 10, 240),
    ("tty0", 0o620, 4, 0),
    ("tty1", 0o620, 4, 1),
    ("tty", 0o666, 5, 0),
    ("ptmx", 0o666, 5, 2),
    ("console", 0o600, 5, 1),
    // The screen's pixels, the keyboard, the mouse and what points at places
    // (src/display.rs, src/input.rs), for programs that draw their own
    // windows.
    ("fb0", 0o600, 29, 0),
    ("input/event0", 0o600, 13, 64),
    ("input/event1", 0o600, 13, 65),
    ("input/event2", 0o600, 13, 66),
];

/// Every disk-resident assembly program this kernel ships, as (source file
/// stem, name to give it on `fs.img`) — all built the same way (`as`,
/// then `ld` against the shared `disk/link.ld`), just for different actual
/// programs, so `build_fs_image` just loops over this rather than
/// hand-duplicating the same six lines once per program.
const DISK_PROGRAMS: &[(&str, &str)] = &[
    ("echo", "ECHO.ELF"),
    ("greet", "GREET.ELF"),
    ("shell", "SHELL.ELF"),
    ("fault", "FAULT.ELF"),
];

/// C programs under `disk/` (source file stem, name on `fs.img`), built as
/// real static Linux executables with `musl-gcc` (the musl C library's gcc
/// wrapper; on Fedora: `dnf install musl-gcc musl-devel musl-libc-static`).
/// They run on Velora through its Linux syscall interface (src/personality/linux/mod.rs).
/// Skipped, with a warning, if `musl-gcc` isn't installed.
const C_PROGRAMS: &[(&str, &str)] = &[("hello", "hello"), ("memtest", "memtest"), ("filetest", "filetest"), ("mmaptest", "mmaptest"), ("threadtest", "threadtest"), ("sigtest", "sigtest"), ("nxtest", "nxtest"), ("crashtest", "crashtest"), ("polltest", "polltest"), ("signaltest", "signaltest"), ("vmtest", "vmtest"), ("fstest", "fstest"), ("proctest", "proctest"), ("ttytest", "ttytest"), ("elftest", "elftest"), ("bigbss", "bigbss"), ("epolltest", "epolltest"), ("sockettest", "sockettest"), ("fdtest", "fdtest"), ("randomtest", "randomtest"), ("nettest", "nettest"), ("udptest", "udptest"), ("tcptest", "tcptest"), ("iftest", "iftest"), ("nltest", "nltest"), ("timetest", "timetest"), ("exttest", "exttest"), ("usertest", "usertest"), ("ptytest", "ptytest"), ("locktest", "locktest"), ("inotifytest", "inotifytest"), ("coretest", "coretest"), ("inputtest", "inputtest"), ("sharetest", "sharetest"), ("hometest", "hometest"), ("timertest", "timertest"), ("lazytest", "lazytest")];

/// C programs built the same way but without a C library (`-nostdlib`):
/// they start at their own `_start` and make raw syscalls. `bare` is what
/// `proctest` execs to see what `execve` leaves behind, which a C library
/// starting up would hide.
const BARE_PROGRAMS: &[(&str, &str)] = &[("bare", "bare")];

/// musl's dynamic linker on the build machine, copied to `/lib` on
/// `fs.img` so dynamically linked programs run (it's also musl's libc.so).
/// The dynamic test programs are skipped if it isn't there.
const MUSL_INTERPRETER: &str = "/lib/ld-musl-x86_64.so.1";

/// Where the sources of what's for Windows programs are.
const WINDOWS: &str = "disk/windows";
/// Velora's own Windows DLLs, crates in `disk/windows/dlls`. They go in
/// /windows/system32.
const WINDOWS_DLLS: &[&str] = &["ntdll", "kernel32", "msvcrt"];
/// Where they're built. It isn't in `OUT_DIR`, of which there are several:
/// Rust's own library is built for Windows as well, once, and that takes 20
/// seconds.
const WINDOWS_TARGET: &str = "target/windows-dlls";
/// The DLLs `wintest` uses. They ask for the same place, on purpose.
const WINDOWS_TEST_DLLS: &[(&str, &[&str], &str)] = &[("wintwo", &[], "0x180000000"), ("winone", &["wintwo"], "0x180000000"), ("winlocal", &["kernel32", "wintwo"], "0x180000000")];
/// Windows programs, each with the DLLs it uses, by their import libraries.
/// `winmissing` is there to be refused.
const WINDOWS_PROGRAMS: &[(&str, &[&str])] =
    &[("winhello", &["kernel32"]), ("wintest", &["kernel32", "ntdll", "winone", "wintwo"]), ("winmemory", &["kernel32", "ntdll"]), ("wininput", &["kernel32", "ntdll"]), ("winlocals", &["kernel32", "ntdll", "winlocal", "wintwo"]), ("winmissing", &["winmissing"])];
/// Windows programs that MinGW builds, as people build theirs: with its
/// startup code, and the C library in `msvcrt.dll`.
const MINGW_PROGRAMS: &[&str] = &["wincrt", "winwords", "winfile", "winthread", "winpthread"];
const MINGW: &str = "x86_64-w64-mingw32-gcc";
/// Velocity, the desktop (see velocity.md): a crate of its own, and its
/// programs, which go in /bin.
const VELOCITY: &str = "disk/velocity";
const VELOCITY_PROGRAMS: &[&str] = &["apps", "drawpad", "equinox", "meridian", "pointer", "settings", "terminal", "velocity", "velofetch"];

/// A prebuilt static BusyBox, copied onto `fs.img` as `busybox` if it's
/// there. It isn't built here (that takes a download and a minute of
/// compiling); `scripts/build-busybox.sh` builds it and puts it here.
const BUSYBOX: &str = "disk/busybox";
/// The firmware for the Wi-Fi cards in src/net/wifi/mod.rs, copied from
/// this PC's /lib/firmware: it's the makers', so it isn't in Velora's
/// source. The licence allows passing it on, unchanged and with itself.
const FIRMWARE: &[&str] = &["intel/iwlwifi/iwlwifi-8265-36.ucode", "intel/iwlwifi/iwlwifi-8000C-36.ucode"];
const FIRMWARE_LICENCE: &[(&str, &str)] =
    &[("/usr/share/licenses/iwlwifi-mvm-firmware/LICENCE.iwlwifi_firmware", "lib/firmware/LICENCE.iwlwifi_firmware")];

/// Shell scripts in `disk/` that go in `/bin` on `fs.img`, with BusyBox.
const SCRIPTS: &[&str] = &["cores", "shutdown", "usb", "wifi"];
/// A prebuilt Neovim, its runtime files and its tree-sitter parsers,
/// copied onto `fs.img` as `/bin/nvim`, `/usr/local/share/nvim/runtime`
/// and `/usr/local/lib/nvim/parser` (where it looks for them) if they're
/// there. `scripts/build-neovim.sh` builds them. It's linked against musl
/// dynamically, so it also needs MUSL_INTERPRETER.
const NEOVIM: &str = "disk/nvim";
const NEOVIM_RUNTIME: &str = "disk/nvim-runtime";
const NEOVIM_PARSERS: &str = "disk/nvim-parser";
/// A prebuilt static curl with TLS, copied onto `fs.img` as `/bin/curl` if
/// it's there, and the certificates it trusts, as
/// `/etc/ssl/certs/ca-certificates.crt`; `scripts/build-curl.sh` puts both
/// here.
const CURL: &str = "disk/curl";
const CERTIFICATES: &str = "disk/cacert.pem";
/// A prebuilt static git, copied onto `fs.img` as `/bin/git` if it's there,
/// and the program it runs for http and https, in its own directory, with
/// what `git submodule` is made of; `scripts/build-git.sh` puts them here.
const GIT: &str = "disk/git";
const GIT_REMOTE: &str = "disk/git-remote-https";
const GIT_SUBMODULE: &str = "disk/git-core";
/// Where git looks for the programs it's made of. Most are git itself
/// under other names: links to it.
const GIT_CORE: &str = "usr/local/libexec/git-core";
const GIT_LINKS: &[&str] = &["git", "git-upload-pack", "git-receive-pack", "git-upload-archive"];

/// Alpine's package manager, for `apps` (apps.md), and the keys that Alpine's
/// packages are signed with; `scripts/get-apk.sh` puts both here.
const APK: &str = "disk/apk";
const APK_KEYS: &str = "disk/apk-keys";

/// A prebuilt static tmux, copied onto `fs.img` as `/bin/tmux` if it's
/// there, and descriptions of the terminals it may meet, as
/// `/usr/share/terminfo`; `scripts/build-tmux.sh` puts both here.
const TMUX: &str = "disk/tmux";
const TERMINFO: &str = "disk/terminfo";
/// Prebuilt static OpenSSH programs, each at (name in `disk/ssh`, directory
/// on `fs.img`) if they're there; `scripts/build-ssh.sh` puts them here.
const SSH: &str = "disk/ssh";
const SSH_PROGRAMS: &[(&str, &str)] = &[
    ("ssh", "bin"),
    ("ssh-keygen", "bin"),
    ("ssh-add", "bin"),
    ("ssh-agent", "bin"),
    ("ssh-keyscan", "bin"),
    ("scp", "bin"),
    ("sftp", "bin"),
    ("sshd", "usr/sbin"),
    ("sshd-session", "usr/libexec"),
    ("sshd-auth", "usr/libexec"),
    ("sftp-server", "usr/libexec"),
];
/// `/bin/sshd` starts the server, making this machine's keys the first
/// time. It isn't started at boot.
const SSHD_SCRIPT: &str = "\
#!/bin/sh
[ -f /etc/ssh/ssh_host_ed25519_key ] || ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/ssh_host_ed25519_key || exit 1
exec /usr/sbin/sshd \"$@\"
";
/// Root may log in with a key, not a password (sshd's default), and nobody
/// can with an empty or missing password.
const SSHD_CONFIG: &str = "\
HostKey /etc/ssh/ssh_host_ed25519_key
ListenAddress 0.0.0.0
Subsystem sftp /usr/libexec/sftp-server
SetEnv LANG=C.UTF-8
";

/// What the desktop's menu has, as files in `/usr/share/applications`: a name,
/// the command, whether it needs a terminal, and its icon. It leaves out those whose
/// program isn't there.
const MENU: &[(&str, &str, &str, bool, &str)] = &[
    ("equinox", "Equinox", "/bin/equinox", false, "equinox"),
    ("meridian", "Meridian", "/bin/meridian", false, "meridian"),
    ("terminal", "Terminal", "/bin/terminal", false, "terminal"),
    ("nvim", "Neovim", "/bin/nvim", true, "nvim"),
    ("drawpad", "Drawing", "/bin/drawpad", false, "drawing"),
    ("settings", "Settings", "/bin/settings", false, "settings"),
    ("top", "What's running", "/bin/top", true, "activity"),
    ("velofetch", "About this PC", "/bin/sh -c \"velofetch; echo 'Enter closes this.'; read -r line\"", true, "computer"),
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let link_script = manifest_dir.join("disk/link.ld");
    let fs_image = manifest_dir.join("fs.img");

    // Deliberately NOT watching `fs.img` itself here (only the real
    // inputs): `mke2fs` gives the volume a fresh random UUID on
    // every run, so its mtime changes every time this script writes it —
    // watching it would make Cargo see its own output as "changed" after
    // every single build and rerun this script (and recompile the kernel
    // crate right along with it) forever, on every build, even when
    // nothing real changed. The tradeoff: if `fs.img` is ever deleted by
    // hand without touching a `disk/*.s` source, it won't come back on its
    // own until something else invalidates the build (e.g. `touch
    // disk/echo.s`, or a clean build) — an acceptable gap for a file
    // nothing but this script is expected to ever remove.
    for (stem, _) in DISK_PROGRAMS {
        println!(
            "cargo:rerun-if-changed={}",
            manifest_dir.join("disk").join(format!("{stem}.s")).display()
        );
    }
    for stem in ["dyntest", "vt", "vt2"] {
        println!("cargo:rerun-if-changed={}", manifest_dir.join("disk").join(format!("{stem}.c")).display());
    }
    for (stem, _) in C_PROGRAMS.iter().chain(BARE_PROGRAMS) {
        println!(
            "cargo:rerun-if-changed={}",
            manifest_dir.join("disk").join(format!("{stem}.c")).display()
        );
    }
    println!("cargo:rerun-if-changed={}", link_script.display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(WINDOWS).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(VELOCITY).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join("font").display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(BUSYBOX).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(NEOVIM).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(CURL).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(CERTIFICATES).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(GIT).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(GIT_REMOTE).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(GIT_SUBMODULE).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(SSH).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(TMUX).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(APK).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(TERMINFO).display());
    for script in SCRIPTS {
        println!("cargo:rerun-if-changed={}", manifest_dir.join("disk").join(script).display());
    }
    println!("cargo:rerun-if-changed=build.rs");

    if let Err(reason) = build_fs_image(&manifest_dir, &link_script, &out_dir, &fs_image) {
        println!(
            "cargo:warning=fs.img: couldn't make a new disk image, so {} ({})",
            if fs_image.exists() { "the OLD one stays, without what has changed" } else { "it's blank" },
            // A warning is one line.
            reason.replace('\n', " | ")
        );
        if !fs_image.exists() {
            write_image(&fs_image);
        }
        return;
    }
    // A copy that nobody runs, and so changes: what scripts/make-disk.sh
    // puts on a disk for somewhere else.
    let fresh = manifest_dir.join(FRESH_IMAGE);
    let copied = std::fs::create_dir_all(fresh.parent().unwrap()).map_err(|e| e.to_string()).and_then(|()| {
        run(Command::new("cp").args(["--reflink=auto", "--sparse=always"]).arg(&fs_image).arg(&fresh))
    });
    if let Err(reason) = copied {
        println!("cargo:warning=fs.img: no copy for scripts/make-disk.sh ({reason})");
    }
}

/// What goes on the disk, laid out in a directory on this machine.
struct Tree {
    root: PathBuf,
}

impl Tree {
    /// An empty one at `root`, replacing what an earlier build left there.
    fn new(root: PathBuf) -> Result<Tree, String> {
        if root.exists() {
            std::fs::remove_dir_all(&root).map_err(|e| format!("failed to clear {}: {e}", root.display()))?;
        }
        let tree = Tree { root };
        tree.dir("")?;
        Ok(tree)
    }

    /// Directory `path`, made along with those above it.
    fn dir(&self, path: &str) -> Result<PathBuf, String> {
        let full = self.root.join(path);
        std::fs::create_dir_all(&full).map_err(|e| format!("failed to make {}: {e}", full.display()))?;
        let mut above = full.as_path();
        while above.starts_with(&self.root) {
            set_mode(above, 0o755)?;
            above = above.parent().unwrap();
        }
        Ok(full)
    }

    /// Where file `path` goes, its directory made.
    fn place(&self, path: &str) -> Result<PathBuf, String> {
        if let Some((dir, _)) = path.rsplit_once('/') {
            self.dir(dir)?;
        }
        Ok(self.root.join(path))
    }

    /// A copy of the program (or library) at `from`.
    fn program(&self, from: &Path, path: &str) -> Result<(), String> {
        self.copy(from, path, 0o755)
    }

    fn copy(&self, from: &Path, path: &str, mode: u32) -> Result<(), String> {
        let to = self.place(path)?;
        std::fs::copy(from, &to).map_err(|e| format!("failed to copy {}: {e}", from.display()))?;
        set_mode(&to, mode)
    }

    fn write(&self, path: &str, contents: &[u8], mode: u32) -> Result<(), String> {
        let to = self.place(path)?;
        std::fs::write(&to, contents).map_err(|e| format!("failed to write {}: {e}", to.display()))?;
        set_mode(&to, mode)
    }

    /// A symbolic link at `path` to `target`.
    fn link(&self, target: &str, path: &str) -> Result<(), String> {
        let at = self.place(path)?;
        std::os::unix::fs::symlink(target, &at).map_err(|e| format!("failed to link {}: {e}", at.display()))
    }

    /// A copy of the directory `from` and everything in it.
    fn copy_dir(&self, from: &Path, path: &str) -> Result<(), String> {
        self.dir(path)?;
        let failed = |e: std::io::Error| format!("failed to read {}: {e}", from.display());
        for entry in std::fs::read_dir(from).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name().into_string().map_err(|name| format!("{name:?} isn't UTF-8"))?;
            let to = format!("{path}/{name}");
            let meta = std::fs::metadata(entry.path()).map_err(failed)?;
            if meta.is_dir() {
                self.copy_dir(&entry.path(), &to)?;
            } else {
                let run = meta.permissions().mode() & 0o100 != 0;
                self.copy(&entry.path(), &to, if run { 0o755 } else { 0o644 })?;
            }
        }
        Ok(())
    }

    /// How many files, directories and links there are.
    fn count(dir: &Path) -> usize {
        std::fs::read_dir(dir).into_iter().flatten().flatten().fold(0, |count, entry| {
            count + 1 + if entry.file_type().is_ok_and(|t| t.is_dir()) { Tree::count(&entry.path()) } else { 0 }
        })
    }

    /// Make a volume of it in `image`.
    fn make_volume(&self, image: &Path, out_dir: &Path) -> Result<(), String> {
        write_image(image);
        run(Command::new("mke2fs")
            .args(["-q", "-F", "-t", "ext2", "-L", "velora", "-b", "4096", "-I", "256", "-m", "0"])
            .args(["-O", "none,filetype,sparse_super,large_file", "-E", "root_owner=0:0", "-N"])
            .arg(FS_INODES.to_string())
            .arg("-d")
            .arg(&self.root)
            .arg(image))?;
        // Everything belongs to whoever ran the build: make it root's. A
        // new volume's inodes are given out in order, from 11.
        let mut commands = String::new();
        for inode in 11..=11 + Tree::count(&self.root) {
            commands += &format!("set_inode_field <{inode}> uid 0\nset_inode_field <{inode}> gid 0\n");
        }
        let (home, uid, gid) = HOME;
        commands += &format!("set_inode_field /{home} uid {uid}\nset_inode_field /{home} gid {gid}\n");
        for (name, mode, major, minor) in DEVICES {
            let (dir, name) = name.rsplit_once('/').unwrap_or(("", name));
            commands += &format!("cd /dev/{dir}\n");
            commands += &format!("mknod {name} c {major} {minor}\nset_inode_field {name} mode 0{:o}\n", 0o020000 | mode);
        }
        let script = out_dir.join("debugfs.commands");
        std::fs::write(&script, commands).map_err(|e| format!("failed to write {}: {e}", script.display()))?;
        run(Command::new("debugfs").arg("-w").arg("-f").arg(&script).arg(image))
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("failed to set the mode of {}: {e}", path.display()))
}

/// Say in an ELF file that it's a Velora program, not a Linux one, as
/// src/personality/velora.rs looks for: a 'V' for the system it's for.
fn mark_as_velora(elf: &Path) -> Result<(), String> {
    const EI_OSABI: usize = 7;
    let failed = |e| format!("failed to mark {}: {e}", elf.display());
    let mut bytes = std::fs::read(elf).map_err(failed)?;
    bytes[EI_OSABI] = b'V';
    std::fs::write(elf, bytes).map_err(failed)
}

fn build_fs_image(
    manifest_dir: &Path,
    link_script: &Path,
    out_dir: &Path,
    fs_image: &Path,
) -> Result<(), String> {
    for tool in ["as", "ld", "mke2fs", "debugfs"] {
        which(tool).ok_or_else(|| format!("`{tool}` not found on PATH"))?;
    }
    let tree = Tree::new(out_dir.join("root"))?;
    let disk = manifest_dir.join("disk");

    // /proc is the kernel's; the directory is where it appears. The device
    // files are added to /dev at the end.
    for dir in ["dev", "proc", "tmp", "bin", "etc"] {
        tree.dir(dir)?;
    }
    set_mode(&tree.root.join("tmp"), 0o1777)?;
    set_mode(&tree.dir(HOME.0)?, 0o700)?;
    for name in ["Documents", "Downloads", "Pictures"] {
        tree.dir(&format!("{ROOT_HOME}/{name}"))?;
    }
    set_mode(&tree.root.join(ROOT_HOME), 0o700)?;
    tree.dir("dev/pts")?; // the kernel fills it in (src/pty.rs)
    tree.dir("dev/input")?;
    tree.dir("dev/usb")?; // and this (src/usb/storage.rs)
    tree.dir("usb")?; // and this (src/usb/files.rs)
    tree.dir("sys")?; // and this (src/sysfs.rs)

    for (stem, name) in DISK_PROGRAMS {
        let object = out_dir.join(format!("{stem}.o"));
        let elf = out_dir.join(format!("{stem}.elf"));
        run(Command::new("as").args(["--64", "-o"]).arg(&object).arg(disk.join(format!("{stem}.s"))))?;
        run(Command::new("ld")
            .args(["-static", "-nostdlib", "-T"])
            .arg(link_script)
            .arg("-o")
            .arg(&elf)
            .arg(&object))?;
        mark_as_velora(&elf)?;
        tree.program(&elf, name)?;
    }

    // A plain-text file — for `userspace::spawn_open_read_demo`
    // (src/userspace.rs) to open and read back through a real ring-3
    // syscall::SYS_OPEN/SYS_READ round trip and print, proving that path
    // end to end with genuinely printable output. ECHO.ELF itself would
    // technically work too (fs::read_file doesn't care what kind of file
    // it's handed), but its bytes are machine code, not valid UTF-8 —
    // sys_write would just report "invalid utf-8" instead of anything a
    // human can actually read as confirmation.
    tree.write("HELLO.TXT", HELLO_TXT_CONTENTS, 0o644)?;
    // The boot self-check in main.rs reads this back.
    tree.write(&format!("docs/{LONG_NAME_TXT_NAME}"), LONG_NAME_TXT_CONTENTS, 0o644)?;

    // Velora's own names, and the scripts that set the network up by DHCP
    // (which write /etc/resolv.conf).
    for (name, contents, mode) in ETC_FILES {
        tree.write(&format!("etc/{name}"), contents.as_bytes(), *mode)?;
    }
    for (file, name, command, terminal, icon) in MENU {
        let text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={command}\nTerminal={terminal}\nIcon={icon}\n");
        tree.write(&format!("usr/share/applications/{file}.desktop"), text.as_bytes(), 0o644)?;
    }
    tree.write("bin/netcheck", NETCHECK_SCRIPT.as_bytes(), 0o755)?;
    tree.write("usr/share/udhcpc/default.script", UDHCPC_SCRIPT.as_bytes(), 0o755)?;

    for name in FIRMWARE {
        copy_firmware(&tree, name)?;
    }
    if FIRMWARE_LICENCE.iter().all(|(from, _)| !Path::new(from).exists()) {
        println!("cargo:warning=fs.img: no licence found for the Wi-Fi firmware: don't give this disk to others.");
    }
    for (from, to) in FIRMWARE_LICENCE {
        if Path::new(from).exists() {
            tree.copy(Path::new(from), to, 0o644)?;
        }
    }

    match which("musl-gcc") {
        Some(_) => {
            for (stem, name) in C_PROGRAMS {
                tree.program(&build_c_program(manifest_dir, out_dir, stem)?, name)?;
            }
            for (stem, name) in BARE_PROGRAMS {
                tree.program(&build_bare_program(manifest_dir, out_dir, stem)?, name)?;
            }
            build_pie_and_dynamic(manifest_dir, out_dir, &tree)?;
        }
        None => println!(
            "cargo:warning=fs.img: skipping the C programs (`musl-gcc` not found). \
             Install musl's gcc wrapper, headers and static library to get them \
             (Fedora: `dnf install musl-gcc musl-devel musl-libc-static`)."
        ),
    }

    match rust_lld() {
        Some(linker) => {
            let libraries = build_windows_dlls(manifest_dir, &linker, &tree)?;
            match which("clang") {
                Some(_) => build_windows_programs(&disk.join("windows"), out_dir, &linker, &libraries, &tree)?,
                None => println!("cargo:warning=fs.img: skipping the Windows test programs (`clang` not found)."),
            }
            match which(MINGW) {
                Some(_) => {
                    for stem in MINGW_PROGRAMS {
                        let program = out_dir.join(format!("{stem}.exe"));
                        run(Command::new(MINGW)
                            .args(["-std=gnu11", "-O2", "-Wall", "-Wextra", "-Werror", "-s", "-Wl,--no-insert-timestamp"])
                            .arg(disk.join("windows").join(format!("{stem}.c")))
                            .arg("-o")
                            .arg(&program)
                            // For threads as on Unix it has a library of its own, in the program.
                            .args(["-static", "-lpthread"]))?;
                        tree.program(&program, &format!("{stem}.exe"))?;
                    }
                }
                None => println!(
                    "cargo:warning=fs.img: skipping the Windows programs with a C library (`{MINGW}` not found). \
                     On Fedora: `dnf install mingw64-gcc`."
                ),
            }
        }
        None => println!("cargo:warning=fs.img: skipping Windows' DLLs and programs (rustup's `rust-lld` not found)."),
    }

    if sysroot().is_some_and(|root| root.join("lib/rustlib/x86_64-unknown-linux-musl/lib").exists()) {
        build_velocity(manifest_dir, &tree)?;
    } else {
        println!(
            "cargo:warning=fs.img: skipping Velocity's programs (Rust's library for them isn't here: \
             `rustup target add x86_64-unknown-linux-musl`)."
        );
    }

    let busybox = manifest_dir.join(BUSYBOX);
    if busybox.exists() {
        // Set-user-ID root, for `su`, `passwd` and the like. The commands
        // that don't need it give it up as they start.
        tree.copy(&busybox, "busybox", 0o4755)?;
        // Commands that BusyBox doesn't have, as scripts.
        for script in SCRIPTS {
            tree.program(&disk.join(script), &format!("bin/{script}"))?;
        }
        // And every command it does have, as a link to it: it goes by the
        // name it's run under. The shell knows them all by itself, but other
        // programs look for files (/bin/sh above all).
        for applet in busybox_applets(&busybox)? {
            if applet != "busybox" && !SCRIPTS.contains(&applet.as_str()) {
                tree.link("/busybox", &format!("bin/{applet}"))?;
            }
        }
    }

    let curl = manifest_dir.join(CURL);
    if curl.exists() {
        tree.program(&curl, "bin/curl")?;
    }
    let certificates = manifest_dir.join(CERTIFICATES);
    if certificates.exists() {
        tree.copy(&certificates, "etc/ssl/certs/ca-certificates.crt", 0o644)?;
    }

    let git = manifest_dir.join(GIT);
    let git_remote = manifest_dir.join(GIT_REMOTE);
    if git.exists() && git_remote.exists() {
        tree.program(&git, "bin/git")?;
        tree.program(&git_remote, &format!("{GIT_CORE}/git-remote-https"))?;
        tree.link("git-remote-https", &format!("{GIT_CORE}/git-remote-http"))?;
        for name in GIT_LINKS {
            tree.link("/bin/git", &format!("{GIT_CORE}/{name}"))?;
        }
        for entry in std::fs::read_dir(manifest_dir.join(GIT_SUBMODULE)).into_iter().flatten().flatten() {
            tree.program(&entry.path(), &format!("{GIT_CORE}/{}", entry.file_name().to_string_lossy()))?;
        }
        // What a git elsewhere runs here, over ssh.
        for name in &GIT_LINKS[1..] {
            tree.link("git", &format!("bin/{name}"))?;
        }
        // It warns if there are no templates; an empty directory will do.
        tree.dir("usr/local/share/git-core/templates")?;
    }

    let (apk, keys) = (manifest_dir.join(APK), manifest_dir.join(APK_KEYS));
    if apk.exists() && keys.is_dir() {
        tree.program(&apk, "usr/libexec/apk")?;
        tree.copy_dir(&keys, "usr/share/apk/keys")?;
    }

    let ssh = manifest_dir.join(SSH);
    if SSH_PROGRAMS.iter().all(|(name, _)| ssh.join(name).exists()) {
        for (name, directory) in SSH_PROGRAMS {
            tree.program(&ssh.join(name), &format!("{directory}/{name}"))?;
        }
        tree.write("bin/sshd", SSHD_SCRIPT.as_bytes(), 0o755)?;
        tree.write("etc/ssh/sshd_config", SSHD_CONFIG.as_bytes(), 0o600)?;
        tree.dir("var/empty")?; // the root of the server's unprivileged part
        tree.dir("var/run")?;
    }

    let tmux = manifest_dir.join(TMUX);
    let terminfo = manifest_dir.join(TERMINFO);
    if tmux.exists() && terminfo.is_dir() {
        tree.program(&tmux, "bin/tmux")?;
        tree.copy_dir(&terminfo, "usr/share/terminfo")?;
    }

    let neovim = manifest_dir.join(NEOVIM);
    let neovim_runtime = manifest_dir.join(NEOVIM_RUNTIME);
    let neovim_parsers = manifest_dir.join(NEOVIM_PARSERS);
    if neovim.exists() && neovim_runtime.is_dir() && neovim_parsers.is_dir() {
        if !Path::new(MUSL_INTERPRETER).exists() {
            println!("cargo:warning=fs.img: Neovim won't run: it needs {MUSL_INTERPRETER}, which isn't there.");
        }
        tree.program(&neovim, "usr/local/bin/nvim")?;
        tree.link("/usr/local/bin/nvim", "bin/nvim")?;
        tree.copy_dir(&neovim_runtime, "usr/local/share/nvim/runtime")?;
        tree.copy_dir(&neovim_parsers, "usr/local/lib/nvim/parser")?;
    }

    // Made elsewhere first: whatever fails, there's a whole image there.
    let new = manifest_dir.join("target/fs-new.img");
    tree.make_volume(&new, out_dir)?;
    std::fs::rename(&new, fs_image).map_err(|e| format!("failed to put {} in its place: {e}", new.display()))
}

/// The commands the BusyBox at `busybox` has, by its own account: it's a
/// static Linux program, so it runs on this machine too.
fn busybox_applets(busybox: &Path) -> Result<Vec<String>, String> {
    let output = Command::new(busybox).arg("--list").output().map_err(|e| format!("failed to run {}: {e}", busybox.display()))?;
    if !output.status.success() {
        return Err(format!("{} --list failed", busybox.display()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().map(String::from).collect())
}

/// `disk/dyntest.c` three ways, to check the kernel's loading of
/// position-independent and dynamically linked programs: `piestatic`
/// (static-PIE, with `disk/vt.c` linked in) always; and, if musl's dynamic
/// linker is installed, `dyntest` (dynamic, fixed address) and `dynpie`
/// (dynamic PIE), linked against `libvt.so`, with `libvt2.so` for them to
/// `dlopen`, and the dynamic linker itself, all in `/lib`.
fn build_pie_and_dynamic(manifest_dir: &Path, out_dir: &Path, tree: &Tree) -> Result<(), String> {
    let disk = manifest_dir.join("disk");
    let source = disk.join("dyntest.c");

    let piestatic = out_dir.join("piestatic");
    run(Command::new("musl-gcc")
        .args(["-static-pie", "-fPIE", "-O2", "-Wall", "-s", "-DKIND=\"piestatic\"", "-DPIE", "-DSTATIC", "-o"])
        .arg(&piestatic)
        .arg(&source)
        .arg(disk.join("vt.c")))?;
    tree.program(&piestatic, "piestatic")?;

    let interpreter = Path::new(MUSL_INTERPRETER);
    if !interpreter.exists() {
        println!("cargo:warning=fs.img: skipping the dynamic test programs ({MUSL_INTERPRETER} not found).");
        return Ok(());
    }
    tree.program(interpreter, "lib/ld-musl-x86_64.so.1")?;
    for lib in ["vt", "vt2"] {
        let so = out_dir.join(format!("lib{lib}.so"));
        run(Command::new("musl-gcc")
            .args(["-shared", "-fPIC", "-O2", "-Wall", "-s", "-o"])
            .arg(&so)
            .arg(disk.join(format!("{lib}.c"))))?;
        tree.program(&so, &format!("lib/lib{lib}.so"))?;
    }
    for (name, pie) in [("dyntest", false), ("dynpie", true)] {
        let elf = out_dir.join(name);
        let mut command = Command::new("musl-gcc");
        command.args(if pie { ["-fPIE", "-pie"] } else { ["-fno-PIE", "-no-pie"] });
        command.args(["-O2", "-Wall", "-s"]).arg(format!("-DKIND=\"{name}\""));
        if pie {
            command.arg("-DPIE");
        }
        command.arg("-o").arg(&elf).arg(&source).arg("-L").arg(out_dir).arg("-lvt");
        run(&mut command)?;
        tree.program(&elf, name)?;
    }
    Ok(())
}

/// Compile and link `disk/{stem}.c` into a static, non-PIE Linux executable
/// with `musl-gcc`. (Velora runs PIE and dynamically linked programs too:
/// see `build_pie_and_dynamic`. These stay static so they don't depend on
/// anything else on the disk.)
fn build_c_program(manifest_dir: &Path, out_dir: &Path, stem: &str) -> Result<PathBuf, String> {
    let source = manifest_dir.join("disk").join(format!("{stem}.c"));
    let elf = out_dir.join(stem);
    run(Command::new("musl-gcc")
        .args(["-static", "-no-pie", "-O2", "-Wall", "-s", "-o"])
        .arg(&elf)
        .arg(&source)
        // For linux/*.h, which musl doesn't have; its own come first.
        .args(["-idirafter", "/usr/include"]))?;
    Ok(elf)
}

/// One of `BARE_PROGRAMS`: static, with no C library or startup code.
fn build_bare_program(manifest_dir: &Path, out_dir: &Path, stem: &str) -> Result<PathBuf, String> {
    let source = manifest_dir.join("disk").join(format!("{stem}.c"));
    let elf = out_dir.join(stem);
    run(Command::new("musl-gcc")
        .args(["-static", "-no-pie", "-O2", "-Wall", "-s", "-nostdlib", "-ffreestanding", "-fno-stack-protector", "-o"])
        .arg(&elf)
        .arg(&source))?;
    Ok(elf)
}

/// Where the Rust that builds this is.
fn sysroot() -> Option<PathBuf> {
    let output = Command::new(env::var_os("RUSTC")?).args(["--print", "sysroot"]).output().ok()?;
    Some(PathBuf::from(String::from_utf8(output.stdout).ok()?.trim()))
}

/// The linker that comes with rustc. It makes Windows files as well.
fn rust_lld() -> Option<PathBuf> {
    let linker = sysroot()?.join("lib/rustlib").join(env::var("HOST").ok()?).join("bin/rust-lld");
    linker.is_file().then_some(linker)
}

/// Velocity's programs, with musl's C library, which comes with Rust's own
/// for that target (`rustup target add x86_64-unknown-linux-musl`).
fn build_velocity(manifest_dir: &Path, tree: &Tree) -> Result<(), String> {
    const TARGET: &str = "x86_64-unknown-linux-musl";
    let target_dir = manifest_dir.join("target/velocity");
    let mut cargo = nested_cargo()?;
    // From outside this repository, whose .cargo/config.toml is for the kernel.
    run(cargo
        .current_dir("/")
        .args(["build", "--release", "--locked", "--target", TARGET, "--manifest-path"])
        .arg(manifest_dir.join(VELOCITY).join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir))?;
    for name in VELOCITY_PROGRAMS {
        tree.program(&target_dir.join(TARGET).join("release").join(name), &format!("bin/{name}"))?;
    }
    // What's read into memory as Velora starts (`preloader` in src/fs.rs):
    // the desktop first, and what's in its dock.
    let preload: String = ["velocity", "terminal", "equinox", "meridian", "settings"].iter().map(|name| format!("/bin/{name}\n")).collect();
    tree.write("etc/preload", preload.as_bytes(), 0o644)?;
    Ok(())
}

/// Cargo, to build something that isn't the kernel.
fn nested_cargo() -> Result<Command, String> {
    let mut cargo = Command::new(env::var_os("CARGO").ok_or("CARGO isn't set")?);
    // Cargo has set these for building the kernel.
    for (name, _) in env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("CARGO_PROFILE_") || ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET"].contains(&&*text) {
            cargo.env_remove(&name);
        }
    }
    Ok(cargo)
}

/// Velora's own Windows DLLs. Returns the directory with them and their
/// import libraries, which say to a linker what's in each.
fn build_windows_dlls(manifest_dir: &Path, linker: &Path, tree: &Tree) -> Result<PathBuf, String> {
    const TARGET: &str = "x86_64-pc-windows-msvc";
    let target_dir = manifest_dir.join(WINDOWS_TARGET);
    let mut cargo = nested_cargo()?;
    // The core library's sources come with the toolchain: see build-std in
    // .cargo/config.toml, which counts here too.
    run(cargo
        .current_dir(manifest_dir.join(WINDOWS).join("dlls"))
        .args(["build", "--release", "--locked", "--target", TARGET, "--target-dir"])
        .arg(&target_dir)
        .env("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER", linker))?;
    let built = target_dir.join(TARGET).join("release");
    for name in WINDOWS_DLLS {
        tree.copy(&built.join(format!("{name}.dll")), &format!("windows/system32/{name}.dll"), 0o644)?;
    }
    Ok(built)
}

/// The Windows test programs, and the DLLs they use, from `sources`. They're
/// in C, as other people's programs are. Velora's own DLLs' import libraries
/// are in `velora`.
fn build_windows_programs(
    sources: &Path,
    out_dir: &Path,
    linker: &Path,
    velora: &Path,
    tree: &Tree,
) -> Result<(), String> {
    let out = out_dir.join("windows");
    std::fs::create_dir_all(&out).map_err(|e| format!("failed to make {}: {e}", out.display()))?;
    let link = || {
        let mut command = Command::new(linker);
        command.args(["-flavor", "link"]);
        command
    };
    let compile = |stem: &str| -> Result<PathBuf, String> {
        let object = out.join(format!("{stem}.obj"));
        // No C library, so nothing the compiler would want from one: no
        // stack checks and no floating-point marker.
        run(Command::new("clang")
            .args(["--target=x86_64-pc-windows-msvc", "-std=gnu11", "-O2", "-Wall", "-Wextra", "-Wno-unused-parameter", "-Werror"])
            .args(["-ffreestanding", "-fno-builtin", "-fno-stack-protector", "-c"])
            .arg(sources.join(format!("{stem}.c")))
            .arg("-o")
            .arg(&object))?;
        Ok(object)
    };
    let argument = |name: &str, path: &Path| format!("/{name}:{}", path.display());
    let library = |name: &&str| match WINDOWS_DLLS.contains(name) {
        true => velora.join(format!("{name}.dll.lib")),
        false => out.join(format!("{name}.lib")),
    };
    let libraries = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(library).collect() };

    for (stem, uses, base) in WINDOWS_TEST_DLLS {
        let dll = out.join(format!("{stem}.dll"));
        run(link()
            .args(["/dll", "/nodefaultlib", "/Brepro", "/entry:start"])
            .arg(format!("/base:{base}"))
            .arg(argument("def", &sources.join(format!("{stem}.def"))))
            .arg(argument("implib", &out.join(format!("{stem}.lib"))))
            .arg(argument("out", &dll))
            .arg(compile(stem)?)
            .args(libraries(uses)))?;
        tree.copy(&dll, &format!("{stem}.dll"), 0o644)?;
    }
    // For a function that isn't there: only its import library.
    run(link()
        .args(["/lib", "/machine:x64"])
        .arg(argument("def", &sources.join("winmissing.def")))
        .arg(argument("out", &out.join("winmissing.lib"))))?;
    for (stem, uses) in WINDOWS_PROGRAMS {
        let program = out.join(format!("{stem}.exe"));
        run(link()
            // As much stack as Velora gives every program. (Windows gives
            // what's asked here.)
            .args(["/entry:start", "/subsystem:console", "/nodefaultlib", "/Brepro", "/stack:0x800000"])
            .arg(argument("out", &program))
            .arg(compile(stem)?)
            .args(libraries(uses)))?;
        tree.program(&program, &format!("{stem}.exe"))?;
    }
    Ok(())
}

/// Kept in sync with `userspace::OPEN_READ_DEMO_READ_LEN` (src/userspace.rs)
/// — that demo's read buffer must be at least this long, or its one read()
/// call won't come back with the whole message.
const HELLO_TXT_CONTENTS: &[u8] = b"hello from the on-disk filesystem, opened via sys_open\n";

/// Kept in sync with the boot self-check in src/main.rs, which reads this
/// file back by path and compares it byte for byte.
const LONG_NAME_TXT_NAME: &str = "a long file name.txt";
const LONG_NAME_TXT_CONTENTS: &[u8] = b"read from a subdirectory, by its long name\n";

/// What init runs at boot if there's a network card: `udhcpc` asks for an
/// address by DHCP, and keeps asking in the background if nobody answers.
const NETWORK_SCRIPT: &str = "\
#!/bin/sh
# Run at boot: bring the network card up and get an address by DHCP.
ifconfig eth0 up
exec udhcpc -i eth0 -b -x hostname:velora >/dev/null 2>&1
";

/// `netcheck [ROUTER]`: whether the wired network works, on one screen, for
/// a photo. If nobody gives out an address and it's told the router's, it
/// takes one beside that.
const NETCHECK_SCRIPT: &str = "\
#!/bin/sh
killall udhcpc 2>/dev/null
echo '--- asking for an address (12 seconds)'
udhcpc -i eth0 -f -n -q -t 4 -T 3 2>&1 | tail -n 3
if ifconfig eth0 | grep -q 'inet addr'; then
    router=$(route -n | awk '$1 == \"0.0.0.0\" { print $2; exit }')
    dhcp=yes
elif [ -n \"$1\" ]; then
    router=$1
    echo \"--- nobody gave one: taking ${1%.*}.222\"
    ifconfig eth0 ${1%.*}.222 netmask 255.255.255.0
    route add default gw $1
fi
for to in $router 1.1.1.1; do
    echo \"--- ping $to\"
    ping -c 3 -W 2 $to 2>&1 | grep -E 'packet|round|unreach'
done
echo '--- who answered'
cat /proc/net/arp
ifconfig eth0 | grep -E 'inet|packets'
echo '--- the card'
dmesg | grep '^.net' | tail -n 20
[ -n \"$dhcp\" ] && udhcpc -i eth0 -b -x hostname:velora >/dev/null 2>&1
echo '--- done: take the photo'
";

/// What `udhcpc` runs when it gets, renews or loses its lease (its usual
/// place is /usr/share/udhcpc/default.script): sets what the server said,
/// in the variables udhcpc gives it.
const UDHCPC_SCRIPT: &str = "\
#!/bin/sh
# Called by udhcpc as: default.script deconfig|bound|renew|nak|leasefail
case \"$1\" in
deconfig)
    ifconfig $interface 0.0.0.0
    ;;
bound|renew)
    ifconfig $interface $ip netmask ${subnet:-255.255.255.0} ${broadcast:+broadcast $broadcast}
    if [ -n \"$router\" ]; then
        while route del default dev $interface 2>/dev/null; do :; done
        # A cable comes before Wi-Fi, if both lead out.
        case $interface in
        wlan*) metric=600 ;;
        *) metric=0 ;;
        esac
        for gateway in $router; do
            route add default gw $gateway metric $metric dev $interface && break
        done
    fi
    # Only written if it changed: every write goes to the disk.
    new=
    [ -n \"$domain\" ] && new=\"search $domain
\"
    for server in $dns; do
        new=\"${new}nameserver $server
\"
    done
    if [ -n \"$dns\" ] && [ \"$new\" != \"$(cat /etc/resolv.conf 2>/dev/null)
\" ]; then
        printf %s \"$new\" > /etc/resolv.conf
    fi
    ;;
esac
exit 0
";

/// Where the ordinary user in /etc/passwd lives, and its ids.
const HOME: (&str, u32, u32) = ("home/velora", 1000, 1000);

/// Where root lives: see DEFAULT_ENVIRONMENT in src/spawn.rs.
const ROOT_HOME: &str = "root";

/// The files in /etc, as (name, contents, permissions).
const ETC_FILES: &[(&str, &str, u32)] = &[
    ("hosts", "127.0.0.1\tlocalhost velora\n", 0o644),
    ("network", NETWORK_SCRIPT, 0o755),
    ("passwd", "root:x:0:0:root:/root:/bin/sh\nvelora:x:1000:1000:Velora:/home/velora:/bin/sh\nsshd:x:22:22:sshd:/var/empty:/bin/false\nnobody:x:65534:65534:nobody:/:/bin/false\n", 0o644),
    ("group", "root:x:0:\ntty:x:5:\nsshd:x:22:\nvelora:x:1000:\nnogroup:x:65534:\n", 0o644),
    // No passwords yet ("*": none fits): until `passwd` sets one, only root
    // can become another user, and nobody can become root. With "!", the
    // account is locked, and sshd wouldn't take a key for it either.
    ("shadow", "root:*:20000:0:99999:7:::\nvelora:*:20000:0:99999:7:::\nsshd:!:20000:0:99999:7:::\nnobody:!:20000:0:99999:7:::\n", 0o600),
    ("shells", "/bin/sh\n", 0o644),
];

/// Firmware file `name`, from this PC's own (in a package such as Fedora's
/// iwlwifi-mvm-firmware), unpacked if it's packed.
fn copy_firmware(tree: &Tree, name: &str) -> Result<(), String> {
    let to = format!("lib/firmware/{name}");
    let plain = Path::new("/lib/firmware").join(name);
    if plain.exists() {
        return tree.copy(&plain, &to, 0o644);
    }
    for (end, unpack) in [("xz", "xz"), ("zst", "zstd")] {
        let packed = PathBuf::from(format!("{}.{end}", plain.display()));
        if packed.exists() && which(unpack).is_some() {
            let output = Command::new(unpack).arg("-dc").arg(&packed).output().map_err(|e| format!("failed to run {unpack}: {e}"))?;
            if !output.status.success() {
                return Err(format!("{unpack} couldn't unpack {}", packed.display()));
            }
            return tree.write(&to, &output.stdout, 0o644);
        }
    }
    println!("cargo:warning=fs.img: no {name} in this PC's /lib/firmware: the Wi-Fi cards that need it won't start.");
    Ok(())
}

/// A fixed-size, all-zero file: for `mke2fs` to make a volume in, or just
/// for QEMU to attach as a `-drive` without erroring.
fn write_image(path: &Path) {
    let file = std::fs::File::create(path)
        .unwrap_or_else(|e| panic!("fs.img: failed to create {}: {e}", path.display()));
    file.set_len(FS_IMAGE_SIZE_BYTES)
        .unwrap_or_else(|e| panic!("fs.img: failed to size {}: {e}", path.display()));
}

fn which(tool: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(tool))
        .find(|candidate| candidate.is_file())
}

fn run(command: &mut Command) -> Result<(), String> {
    let output = command
        .output()
        .map_err(|e| format!("failed to run {command:?}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{command:?} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}
