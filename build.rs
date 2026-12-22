// ============================================================
// build.rs
// Builds the second virtual disk (`fs.img`) that src/fs.rs's FAT16 driver
// reads from: assembles and links every program in disk/ (see
// DISK_PROGRAMS below) into real, freestanding ELF64 executables with the
// host toolchain (`as`/`ld` — cross-compiling *for the host*, not this
// kernel's own custom target, since this code never runs inside the
// kernel itself), then packs them onto a freshly formatted FAT16 image
// using `mkfs.fat` and `mtools` — real, independent tools building the
// filesystem's on-disk bytes, the same "check against something that
// isn't this kernel's own code" reasoning src/ata.rs's own top-of-file
// comment already lays out for the boot disk itself.
//
// `fs.img` is written straight into the crate root (not `OUT_DIR`)
// because `Cargo.toml`'s `[package.metadata.bootimage] run-args` needs a
// stable, fixed path to hand QEMU as a second `-drive` — an `OUT_DIR`
// path changes with the build hash. It's a generated artifact, not
// source, so it's `.gitignore`d and rebuilt here on every build (assuming
// disk/echo.s or disk/link.ld changed) rather than being checked in.
//
// This step is deliberately non-fatal if the host is missing `as`/`ld`
// (essentially never, since they ship with any Rust toolchain's linker)
// or `mkfs.fat`/`mtools` (plausible — they're not a normal Rust
// dependency): `cargo test`'s QEMU invocation never attaches the second
// drive at all (see Cargo.toml's `test-args` vs `run-args`), so tests
// must keep working with no `fs.img` present. `cargo run` does attach it
// unconditionally, so a placeholder (unformatted, all-zero) image is
// still written even when the real toolchain is missing — QEMU needs
// *a* file to exist there regardless, and src/fs.rs already treats an
// unrecognized boot sector as "no filesystem found" rather than panicking
// (see `BiosParameterBlock::parse`).
// ============================================================

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 16 MiB: comfortably large enough for `mkfs.fat -F16` to accept without
/// falling back to FAT12 (which has a much smaller volume-size ceiling),
/// while staying small enough that formatting and copying a single small
/// test binary onto it is effectively instant on every build.
const FS_IMAGE_SIZE_BYTES: u64 = 16 * 1024 * 1024;
/// With git, or with Neovim on it (8 MiB of program and 28 MiB of runtime files in
/// some 2200 files, most smaller than a cluster), the image is bigger.
const FS_IMAGE_SIZE_LARGE: u64 = 128 * 1024 * 1024;

/// Every disk-resident assembly program this kernel ships, as (source file
/// stem, 8.3 name to give it on `fs.img`) — all built the same way (`as`,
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
/// They run on Velora through its Linux syscall interface (src/linux.rs).
/// Skipped, with a warning, if `musl-gcc` isn't installed.
const C_PROGRAMS: &[(&str, &str)] = &[("hello", "hello"), ("memtest", "memtest"), ("filetest", "filetest"), ("mmaptest", "mmaptest"), ("threadtest", "threadtest"), ("sigtest", "sigtest"), ("nxtest", "nxtest"), ("crashtest", "crashtest"), ("polltest", "polltest"), ("signaltest", "signaltest"), ("vmtest", "vmtest"), ("fstest", "fstest"), ("proctest", "proctest"), ("ttytest", "ttytest"), ("elftest", "elftest"), ("bigbss", "bigbss"), ("epolltest", "epolltest"), ("sockettest", "sockettest"), ("fdtest", "fdtest"), ("randomtest", "randomtest"), ("nettest", "nettest"), ("udptest", "udptest"), ("tcptest", "tcptest"), ("iftest", "iftest"), ("nltest", "nltest"), ("timetest", "timetest")];

/// C programs built the same way but without a C library (`-nostdlib`):
/// they start at their own `_start` and make raw syscalls. `bare` is what
/// `proctest` execs to see what `execve` leaves behind, which a C library
/// starting up would hide.
const BARE_PROGRAMS: &[(&str, &str)] = &[("bare", "bare")];

/// musl's dynamic linker on the build machine, copied to `/lib` on
/// `fs.img` so dynamically linked programs run (it's also musl's libc.so).
/// The dynamic test programs are skipped if it isn't there.
const MUSL_INTERPRETER: &str = "/lib/ld-musl-x86_64.so.1";

/// A prebuilt static BusyBox, copied onto `fs.img` as `busybox` if it's
/// there. It isn't built here (that takes a download and a minute of
/// compiling); `scripts/build-busybox.sh` builds it and puts it here.
const BUSYBOX: &str = "disk/busybox";
/// Shell scripts in `disk/` that go in `/bin` on `fs.img`, with BusyBox.
const SCRIPTS: &[&str] = &["shutdown", "less", "vi"];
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
/// and the program it runs for http and https, in its own directory;
/// `scripts/build-git.sh` puts both here.
const GIT: &str = "disk/git";
const GIT_REMOTE: &str = "disk/git-remote-https";
/// Where git looks for the programs it's made of. Most are git itself
/// under other names; FAT has no links, so those are scripts.
const GIT_CORE: &str = "usr/local/libexec/git-core";
const GIT_SCRIPTS: &[(&str, &str)] = &[
    ("git-remote-http", "#!/bin/sh\nexec /usr/local/libexec/git-core/git-remote-https \"$@\"\n"),
    ("git-upload-pack", "#!/bin/sh\nexec git upload-pack \"$@\"\n"),
    ("git-receive-pack", "#!/bin/sh\nexec git receive-pack \"$@\"\n"),
    ("git-upload-archive", "#!/bin/sh\nexec git upload-archive \"$@\"\n"),
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let link_script = manifest_dir.join("disk/link.ld");
    let fs_image = manifest_dir.join("fs.img");

    // Deliberately NOT watching `fs.img` itself here (only the real
    // inputs): `mkfs.fat` gives the volume a fresh random serial number on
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
    println!("cargo:rerun-if-changed={}", manifest_dir.join(BUSYBOX).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(NEOVIM).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(CURL).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(CERTIFICATES).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(GIT).display());
    println!("cargo:rerun-if-changed={}", manifest_dir.join(GIT_REMOTE).display());
    for script in SCRIPTS {
        println!("cargo:rerun-if-changed={}", manifest_dir.join("disk").join(script).display());
    }
    println!("cargo:rerun-if-changed=build.rs");

    if let Err(reason) = build_fs_image(&manifest_dir, &link_script, &out_dir, &fs_image) {
        println!(
            "cargo:warning=fs.img: skipping FAT16 disk image build ({reason}); \
             writing a blank placeholder instead. Install `as`/`ld` (binutils) \
             and `mkfs.fat`/`mcopy`/`mmd` (dosfstools + mtools) and rebuild to get a \
             real filesystem `cargo run` can load from (see src/fs.rs)."
        );
        write_placeholder_image(&fs_image);
    }
}

fn build_fs_image(
    manifest_dir: &Path,
    link_script: &Path,
    out_dir: &Path,
    fs_image: &Path,
) -> Result<(), String> {
    for tool in ["as", "ld", "mkfs.fat", "mcopy", "mmd"] {
        which(tool).ok_or_else(|| format!("`{tool}` not found on PATH"))?;
    }

    let neovim = manifest_dir.join(NEOVIM);
    let neovim_runtime = manifest_dir.join(NEOVIM_RUNTIME);
    let neovim_parsers = manifest_dir.join(NEOVIM_PARSERS);
    let with_neovim = neovim.exists() && neovim_runtime.is_dir() && neovim_parsers.is_dir();
    if neovim.exists() && !Path::new(MUSL_INTERPRETER).exists() {
        println!("cargo:warning=fs.img: Neovim won't run: it needs {MUSL_INTERPRETER}, which isn't there.");
    }
    let git = manifest_dir.join(GIT);
    let git_remote = manifest_dir.join(GIT_REMOTE);
    let with_git = git.exists() && git_remote.exists();
    write_image(fs_image, if with_neovim || with_git { FS_IMAGE_SIZE_LARGE } else { FS_IMAGE_SIZE_BYTES });
    run(Command::new("mkfs.fat")
        .args(["-F", "16", "-n", "VELORAFS"])
        .arg(fs_image))?;

    for (stem, fat_name) in DISK_PROGRAMS {
        let asm_src = manifest_dir.join("disk").join(format!("{stem}.s"));
        let object = out_dir.join(format!("{stem}.o"));
        let elf = out_dir.join(format!("{stem}.elf"));

        run(Command::new("as").args(["--64", "-o"]).arg(&object).arg(&asm_src))?;
        run(Command::new("ld")
            .args(["-static", "-nostdlib", "-T"])
            .arg(link_script)
            .arg("-o")
            .arg(&elf)
            .arg(&object))?;
        run(Command::new("mcopy")
            .arg("-i")
            .arg(fs_image)
            .arg(&elf)
            .arg(format!("::{fat_name}")))?;
    }

    // A plain-text file — for `userspace::spawn_open_read_demo`
    // (src/userspace.rs) to open and read back through a real ring-3
    // syscall::SYS_OPEN/SYS_READ round trip and print, proving that path
    // end to end with genuinely printable output. ECHO.ELF itself would
    // technically work too (fs::read_file doesn't care what kind of file
    // it's handed), but its bytes are machine code, not valid UTF-8 —
    // sys_write would just report "invalid utf-8" instead of anything a
    // human can actually read as confirmation.
    let hello_txt = out_dir.join("hello.txt");
    std::fs::write(&hello_txt, HELLO_TXT_CONTENTS)
        .map_err(|e| format!("failed to write {}: {e}", hello_txt.display()))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(fs_image)
        .arg(&hello_txt)
        .arg("::HELLO.TXT"))?;

    // A subdirectory holding a file with a long (non-8.3) name, both made
    // by mtools rather than the kernel: the boot self-check in main.rs
    // reads it back to prove src/fs.rs handles subdirectories and long
    // filenames on a volume an independent FAT implementation wrote.
    run(Command::new("mmd").arg("-i").arg(fs_image).arg("::docs"))?;
    let long_name_txt = out_dir.join("long-name.txt");
    std::fs::write(&long_name_txt, LONG_NAME_TXT_CONTENTS)
        .map_err(|e| format!("failed to write {}: {e}", long_name_txt.display()))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(fs_image)
        .arg(&long_name_txt)
        .arg(format!("::docs/{LONG_NAME_TXT_NAME}")))?;

    // Velora's own names, and the scripts that set the network up by DHCP
    // (which write /etc/resolv.conf).
    run(Command::new("mmd").arg("-i").arg(fs_image).arg("::etc"))?;
    for (name, contents) in ETC_FILES {
        let file = out_dir.join(format!("etc-{name}"));
        std::fs::write(&file, contents).map_err(|e| format!("failed to write {}: {e}", file.display()))?;
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&file).arg(format!("::etc/{name}")))?;
    }
    for dir in ["::usr", "::usr/share", "::usr/share/udhcpc"] {
        run(Command::new("mmd").arg("-i").arg(fs_image).arg(dir))?;
    }
    let script = out_dir.join("udhcpc.script");
    std::fs::write(&script, UDHCPC_SCRIPT).map_err(|e| format!("failed to write {}: {e}", script.display()))?;
    run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&script).arg("::usr/share/udhcpc/default.script"))?;

    match which("musl-gcc") {
        Some(_) => {
            for (stem, disk_name) in C_PROGRAMS {
                let elf = build_c_program(manifest_dir, out_dir, stem)?;
                run(Command::new("mcopy")
                    .arg("-i")
                    .arg(fs_image)
                    .arg(&elf)
                    .arg(format!("::{disk_name}")))?;
            }
            for (stem, disk_name) in BARE_PROGRAMS {
                let elf = build_bare_program(manifest_dir, out_dir, stem)?;
                run(Command::new("mcopy")
                    .arg("-i")
                    .arg(fs_image)
                    .arg(&elf)
                    .arg(format!("::{disk_name}")))?;
            }
            build_pie_and_dynamic(manifest_dir, out_dir, fs_image)?;
        }
        None => println!(
            "cargo:warning=fs.img: skipping the C programs (`musl-gcc` not found). \
             Install musl's gcc wrapper, headers and static library to get them \
             (Fedora: `dnf install musl-gcc musl-devel musl-libc-static`)."
        ),
    }

    let busybox = manifest_dir.join(BUSYBOX);
    if busybox.exists() {
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&busybox).arg("::busybox"))?;
        // Commands that are scripts rather than BusyBox applets, in /bin
        // (on the shell's PATH): `shutdown`, which BusyBox doesn't have.
        run(Command::new("mmd").arg("-i").arg(fs_image).arg("::bin"))?;
        for script in SCRIPTS {
            run(Command::new("mcopy")
                .arg("-i")
                .arg(fs_image)
                .arg(manifest_dir.join("disk").join(script))
                .arg(format!("::bin/{script}")))?;
        }
        // And /bin/sh, which programs run commands with (`system`,
        // `popen`, Neovim's `:!`): BusyBox again, as `sh` (its name picks
        // the applet). FAT has no links, so it's a second copy.
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&busybox).arg("::bin/sh"))?;
    }

    let curl = manifest_dir.join(CURL);
    if !busybox.exists() && (with_neovim || curl.exists() || with_git) {
        run(Command::new("mmd").arg("-i").arg(fs_image).arg("::bin"))?; // BusyBox's block makes it otherwise
    }
    if curl.exists() {
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&curl).arg("::bin/curl"))?;
    }
    let certificates = manifest_dir.join(CERTIFICATES);
    if certificates.exists() {
        for dir in ["::etc/ssl", "::etc/ssl/certs"] {
            run(Command::new("mmd").arg("-i").arg(fs_image).arg(dir))?;
        }
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&certificates).arg("::etc/ssl/certs/ca-certificates.crt"))?;
    }

    if with_neovim || with_git {
        run(Command::new("mmd").arg("-i").arg(fs_image).arg("::usr/local"))?;
        run(Command::new("mmd").arg("-i").arg(fs_image).arg("::usr/local/share"))?;
    }
    if with_git {
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&git).arg("::bin/git"))?;
        // It warns if there are no templates; an empty directory will do.
        for dir in ["usr/local/libexec", GIT_CORE, "usr/local/share/git-core", "usr/local/share/git-core/templates"] {
            run(Command::new("mmd").arg("-i").arg(fs_image).arg(format!("::{dir}")))?;
        }
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&git_remote).arg(format!("::{GIT_CORE}/git-remote-https")))?;
        for (name, contents) in GIT_SCRIPTS {
            let file = out_dir.join(name);
            std::fs::write(&file, contents).map_err(|e| format!("failed to write {}: {e}", file.display()))?;
            run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&file).arg(format!("::{GIT_CORE}/{name}")))?;
        }
    }

    if with_neovim {
        run(Command::new("mcopy").arg("-i").arg(fs_image).arg(&neovim).arg("::bin/nvim"))?;
        for dir in ["usr/local/share/nvim", "usr/local/lib", "usr/local/lib/nvim"] {
            run(Command::new("mmd").arg("-i").arg(fs_image).arg(format!("::{dir}")))?;
        }
        for (from, to) in [(&neovim_runtime, "usr/local/share/nvim/runtime"), (&neovim_parsers, "usr/local/lib/nvim/parser")] {
            run(Command::new("mcopy").arg("-i").arg(fs_image).arg("-s").arg(from).arg(format!("::{to}")))?;
        }
    }

    Ok(())
}

/// `disk/dyntest.c` three ways, to check the kernel's loading of
/// position-independent and dynamically linked programs: `piestatic`
/// (static-PIE, with `disk/vt.c` linked in) always; and, if musl's dynamic
/// linker is installed, `dyntest` (dynamic, fixed address) and `dynpie`
/// (dynamic PIE), linked against `libvt.so`, with `libvt2.so` for them to
/// `dlopen`, and the dynamic linker itself, all in `/lib`.
fn build_pie_and_dynamic(manifest_dir: &Path, out_dir: &Path, fs_image: &Path) -> Result<(), String> {
    let disk = manifest_dir.join("disk");
    let source = disk.join("dyntest.c");
    let copy = |from: &Path, to: &str| run(Command::new("mcopy").arg("-i").arg(fs_image).arg(from).arg(format!("::{to}")));

    let piestatic = out_dir.join("piestatic");
    run(Command::new("musl-gcc")
        .args(["-static-pie", "-fPIE", "-O2", "-Wall", "-s", "-DKIND=\"piestatic\"", "-DPIE", "-DSTATIC", "-o"])
        .arg(&piestatic)
        .arg(&source)
        .arg(disk.join("vt.c")))?;
    copy(&piestatic, "piestatic")?;

    let interpreter = Path::new(MUSL_INTERPRETER);
    if !interpreter.exists() {
        println!("cargo:warning=fs.img: skipping the dynamic test programs ({MUSL_INTERPRETER} not found).");
        return Ok(());
    }
    run(Command::new("mmd").arg("-i").arg(fs_image).arg("::lib"))?;
    copy(interpreter, "lib/ld-musl-x86_64.so.1")?;
    for lib in ["vt", "vt2"] {
        let so = out_dir.join(format!("lib{lib}.so"));
        run(Command::new("musl-gcc")
            .args(["-shared", "-fPIC", "-O2", "-Wall", "-s", "-o"])
            .arg(&so)
            .arg(disk.join(format!("{lib}.c"))))?;
        copy(&so, &format!("lib/lib{lib}.so"))?;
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
        copy(&elf, name)?;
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

/// Kept in sync with `userspace::OPEN_READ_DEMO_READ_LEN` (src/userspace.rs)
/// — that demo's read buffer must be at least this long, or its one read()
/// call won't come back with the whole message.
const HELLO_TXT_CONTENTS: &[u8] = b"hello from the on-disk filesystem, opened via sys_open\n";

/// Kept in sync with the boot self-check in src/main.rs, which reads this
/// file back by path and compares it byte for byte.
const LONG_NAME_TXT_NAME: &str = "a long file name.txt";
const LONG_NAME_TXT_CONTENTS: &[u8] = b"read from a subdirectory, by its long name\n";

/// The files in /etc, as (name, contents).
/// What init runs at boot if there's a network card: `udhcpc` asks for an
/// address by DHCP, and keeps asking in the background if nobody answers.
const NETWORK_SCRIPT: &str = "\
#!/bin/sh
# Run at boot: bring the network card up and get an address by DHCP.
ifconfig eth0 up
exec udhcpc -i eth0 -b -x hostname:velora >/dev/null 2>&1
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
        for gateway in $router; do
            route add default gw $gateway dev $interface && break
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

const ETC_FILES: &[(&str, &str)] = &[
    ("hosts", "127.0.0.1\tlocalhost velora\n"),
    ("network", NETWORK_SCRIPT),
];

/// A fixed-size, all-zero file — not a valid FAT16 volume (its "boot
/// sector" reads back as `bytes_per_sector == 0`), but enough for QEMU to
/// attach as a `-drive` without erroring, and the starting point
/// `mkfs.fat` itself formats in place.
fn write_placeholder_image(path: &Path) {
    write_image(path, FS_IMAGE_SIZE_BYTES);
}

/// A fixed-size, all-zero file of `size` bytes, for `mkfs.fat` to format.
fn write_image(path: &Path, size: u64) {
    let file = std::fs::File::create(path)
        .unwrap_or_else(|e| panic!("fs.img: failed to create {}: {e}", path.display()));
    file.set_len(size)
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
