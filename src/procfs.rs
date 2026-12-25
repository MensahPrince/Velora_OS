// ============================================================
// procfs.rs
// /proc: files that describe the running system, made up fresh each time
// one is opened. This is what `ps`, `top`, `free`, `df`, `pidof` and
// `uptime` read.
//
//   /proc/<pid>/   stat, status, statm, cmdline, comm   one per process
//   /proc/<pid>/exe, cwd   links to its program and its directory
//   /proc/self/    the same, for whoever is asking
//   /proc/meminfo, stat, uptime, loadavg, mounts, cpuinfo, version,
//   filesystems
//   /proc/<pid>/fd/   a link per descriptor, to what it was opened as
//   /proc/net/     dev, route (src/net/iface.rs)
//   /proc/cores    the processor's cores, for `cores` (Linux has none)
//   /proc/usb      what's plugged in by USB, for `usb` (Linux has none)
//
// And /dev/pts, which has a terminal for each pty (src/pty.rs): it's looked
// up the same way. So is /dev/usb, with the sticks (src/usb/storage.rs), and
// /usb, with the files on them (src/usb/files.rs), and /sys (src/sysfs.rs).
//
// The formats are the ones documented in proc(5), so programs written for
// Linux parse them unchanged. Times are in clock ticks of 1/100 s (what
// `sysconf(_SC_CLK_TCK)` reports), sizes in pages or kB as the man page
// says. Everything is read-only.
// ============================================================

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::fs::DirEntry;
use crate::error::Error;
use crate::usb::files;
use crate::usb::storage::Place;
use crate::scheduler::{self, Pid, ProcessInfo};
use crate::tty::{self, Terminal};

/// Clock ticks per second, as Linux reports to programs.
const USER_HZ: u64 = 100;
const NANOS_PER_TICK: u64 = 1_000_000_000 / USER_HZ;

/// What a path under /proc is.
pub enum Node {
    Dir(Vec<DirEntry>),
    File(Vec<u8>),
    /// A symbolic link, to this.
    Link(String),
    /// /dev/pts/N.
    Terminal(Arc<Terminal>),
    /// /dev/usb/sda and so on.
    Disk(Place),
    /// A file or directory in /usb.
    Stick(files::Found),
}

impl Node {
    pub fn is_dir(&self) -> bool {
        match self {
            Node::Dir(_) => true,
            Node::Stick(found) => found.item.is_dir,
            _ => false,
        }
    }
}

/// Where the ptys are.
pub const PTS: &str = "/dev/pts";

/// Pty number `index`'s inode number in /dev/pts, numbered as Linux does.
pub fn pty_inode(index: u32) -> u32 {
    index + 3
}

pub fn pty_path(terminal: &Terminal) -> String {
    format!("{PTS}/{}", terminal.pty().map_or(0, |pty| pty.index))
}

/// Look up `rest` in /dev/usb: the sticks, and their partitions.
fn lookup_stick(rest: &str) -> Option<Node> {
    let places = crate::usb::storage::disks().into_iter().flat_map(|disk| disk.places());
    let name = rest.trim_matches('/');
    if name.is_empty() {
        return Some(Node::Dir(places.map(|(name, _)| DirEntry { name, inode: 0, kind: crate::ext2::S_IFBLK }).collect()));
    }
    let mut places = places;
    places.find(|(place, _)| place == name).map(|(_, place)| Node::Disk(place))
}

/// Look up `rest` in /dev/pts.
fn lookup_pty(rest: &str) -> Option<Node> {
    let name = rest.trim_matches('/');
    if name.is_empty() {
        let entry = |terminal: Arc<Terminal>| {
            let index = terminal.pty()?.index;
            Some(DirEntry { name: index.to_string(), inode: pty_inode(index) as u64, kind: crate::ext2::S_IFCHR })
        };
        return Some(Node::Dir(crate::pty::all().into_iter().filter_map(entry).collect()));
    }
    let index: u32 = name.parse().ok()?;
    if index.to_string() != name {
        return None; // 007
    }
    crate::pty::find(index).map(Node::Terminal)
}

/// Where the link at `path` leads, if it's one: a descriptor of a process, its
/// program or its directory. The caller's own processes', or anyone's to root.
pub fn link(path: &str) -> Option<String> {
    let mut parts = path.strip_prefix("/proc/")?.split('/');
    let (process, what, descriptor, None) = (parts.next()?, parts.next()?, parts.next(), parts.next()) else { return None };
    if !matches!((what, descriptor), ("fd", Some(_)) | ("exe" | "cwd", None)) {
        return None;
    }
    let pid = parse_pid(process).filter(|&pid| may_look_into(pid))?;
    if let Some(descriptor) = descriptor {
        return scheduler::descriptor_name(pid, descriptor.parse().ok()?);
    }
    let process = scheduler::processes().into_iter().find(|p| p.pid == pid && p.page_table.is_some())?;
    match what {
        "exe" => Some(process.exe).filter(|exe| !exe.is_empty()),
        _ if process.cwd.is_empty() => Some(String::from("/")),
        _ => Some(process.cwd),
    }
}

/// Whether the caller may see what process `pid` has open.
fn may_look_into(pid: Pid) -> bool {
    let who = crate::cred::current();
    pid == scheduler::current_tgid()
        || who.capable(crate::cred::CAP_SYS_PTRACE)
        || scheduler::dumpable_of(pid) && scheduler::credentials_of(pid).is_some_and(|other| {
            [other.user.real, other.user.effective, other.user.saved].iter().all(|&id| id == who.user.file)
        })
}

const SYSTEM_FILES: [&str; 10] = ["meminfo", "stat", "uptime", "loadavg", "mounts", "cpuinfo", "version", "filesystems", "usb", "cores"];
const NET_FILES: [&str; 11] = ["arp", "dev", "raw", "raw6", "route", "tcp", "tcp6", "udp", "udp6", "unix", "wireless"];
/// What the ones for IPv6 have, of which there are no sockets.
const NO_SOCKETS: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
const PROCESS_FILES: [&str; 5] = ["stat", "status", "statm", "cmdline", "comm"];

/// Look up `path` (/proc, or a path inside it: see `fs::Walk::proc`), producing its listing
/// or contents. NotFound if it doesn't exist. Allocates: call under the
/// kernel's page table.
pub fn lookup(path: &str) -> Result<Node, Error> {
    match path.strip_prefix(files::PATH) {
        Some(rest) => Ok(match files::look(rest)? {
            files::Look::Volumes(volumes) => Node::Dir(volumes),
            files::Look::Found(found) => Node::Stick(found),
        }),
        None => made_up(path).ok_or(Error::NotFound),
    }
}

fn made_up(path: &str) -> Option<Node> {
    if let Some(rest) = path.strip_prefix(PTS) {
        return lookup_pty(rest);
    }
    if let Some(rest) = path.strip_prefix("/dev/usb") {
        return lookup_stick(rest);
    }
    if let Some(rest) = path.strip_prefix("/sys") {
        return crate::sysfs::lookup(rest);
    }
    let rest = path.strip_prefix("/proc").unwrap_or("").trim_start_matches('/');
    let mut parts = rest.split('/').filter(|p| !p.is_empty());
    let Some(first) = parts.next() else { return Some(Node::Dir(root_listing())) };
    let second = parts.next();
    let third = parts.next();
    if parts.next().is_some() || (third.is_some() && second != Some("fd")) {
        return None;
    }

    if let Some(pid) = parse_pid(first) {
        let process = scheduler::processes().into_iter().find(|p| p.pid == pid)?;
        return match second {
            None => Some(Node::Dir(PROCESS_FILES.iter().map(|name| file_entry(name)).chain([dir_entry("fd"), link_entry("exe"), link_entry("cwd")]).collect())),
            Some("fd") if third.is_some() => link(path).map(Node::Link),
            Some("exe" | "cwd") => link(path).map(Node::Link),
            Some("fd") => {
                let descriptors = if may_look_into(pid) { scheduler::descriptors(pid) } else { Vec::new() };
                Some(Node::Dir(descriptors.into_iter().map(|fd| link_entry(&fd.to_string())).collect()))
            }
            Some(name) => process_file(&process, name).map(Node::File),
        };
    }
    if first == "net" {
        return match second {
            None => Some(Node::Dir(NET_FILES.iter().map(|name| file_entry(name)).collect())),
            Some("arp") => Some(Node::File(crate::net::iface::proc_arp().into_bytes())),
            Some("dev") => Some(Node::File(crate::net::iface::proc_dev().into_bytes())),
            Some("raw") => Some(Node::File(crate::net::inet::proc_datagrams(crate::net::inet::Kind::Raw).into_bytes())),
            Some("route") => Some(Node::File(crate::net::iface::proc_route().into_bytes())),
            Some("tcp") => Some(Node::File(crate::net::inet::proc_tcp().into_bytes())),
            Some("udp") => Some(Node::File(crate::net::inet::proc_datagrams(crate::net::inet::Kind::Udp).into_bytes())),
            Some("tcp6" | "udp6" | "raw6") => Some(Node::File(NO_SOCKETS.as_bytes().to_vec())),
            Some("unix") => Some(Node::File(crate::socket::proc_unix().into_bytes())),
            Some("wireless") => Some(Node::File(crate::net::iface::proc_wireless().into_bytes())),
            Some(_) => None,
        };
    }
    if second.is_some() {
        return None;
    }
    let text = match first {
        "meminfo" => meminfo(),
        "stat" => system_stat(),
        "uptime" => uptime(),
        "loadavg" => loadavg(),
        "mounts" => alloc::format!("/dev/{} / ext2 rw,noatime 0 0\nproc /proc proc rw 0 0\nsysfs /sys sysfs ro 0 0\ndevpts /dev/pts devpts rw,gid=5,mode=620 0 0\n{}", crate::fs::device_name(), files::mounts()),
        "cpuinfo" => cpuinfo(),
        "version" => format!("Velora OS version {} (rustc, no_std)\n", env!("CARGO_PKG_VERSION")),
        "filesystems" => String::from("\text2\n\tvfat\n\texfat\nnodev\tproc\nnodev\tdevpts\nnodev\tsysfs\n"),
        "usb" => crate::usb::list(),
        "cores" => crate::cores::list(),
        _ => return None,
    };
    Some(Node::File(text.into_bytes()))
}

/// A pid directory's name: digits, or `self` for the caller.
fn parse_pid(name: &str) -> Option<Pid> {
    if name == "self" {
        return Some(scheduler::current_tgid());
    }
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    name.parse().ok()
}

/// Who `path` in /proc belongs to: a process's files, to who it runs as;
/// the rest, to root.
pub fn owner(path: &str) -> (u32, u32) {
    let name = path.split('/').nth(2).unwrap_or("");
    let who = parse_pid(name).and_then(scheduler::credentials_of);
    who.map_or((0, 0), |who| (who.user.effective, who.group.effective))
}

/// `inode` is filled in by src/file.rs, which knows the whole path.
pub fn file_entry(name: &str) -> DirEntry {
    DirEntry { name: name.to_string(), inode: 0, kind: crate::ext2::S_IFREG }
}

pub fn dir_entry(name: &str) -> DirEntry {
    DirEntry { name: name.to_string(), inode: 0, kind: crate::ext2::S_IFDIR }
}

fn link_entry(name: &str) -> DirEntry {
    DirEntry { name: name.to_string(), inode: 0, kind: crate::ext2::S_IFLNK }
}

fn root_listing() -> Vec<DirEntry> {
    let mut entries: Vec<DirEntry> = scheduler::processes()
        .iter()
        .map(|p| dir_entry(&p.pid.to_string()))
        .collect();
    entries.push(dir_entry("self"));
    entries.push(dir_entry("net"));
    entries.extend(SYSTEM_FILES.iter().map(|name| file_entry(name)));
    entries
}

/// The name `ps` shows: the program's, or for a kernel thread that never
/// got one, "kthread".
fn name_of(process: &ProcessInfo) -> String {
    let name = process.identity.name();
    if name.is_empty() {
        String::from("kthread")
    } else {
        String::from_utf8_lossy(name).into_owned()
    }
}

/// How many pages the process has mapped (all of them resident).
fn pages_of(process: &ProcessInfo) -> u64 {
    scheduler::mapped_pages(process.pid)
}

fn process_file(process: &ProcessInfo, name: &str) -> Option<Vec<u8>> {
    let text = match name {
        "cmdline" => return Some(process.identity.cmdline().to_vec()),
        "comm" => format!("{}\n", name_of(process)),
        "stat" => process_stat(process),
        "status" => process_status(process),
        "statm" => {
            let pages = pages_of(process);
            format!("{pages} {pages} 0 0 0 {pages} 0\n")
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

/// /proc/<pid>/stat: one line of 52 fields (proc(5)).
fn process_stat(p: &ProcessInfo) -> String {
    let pages = pages_of(p);
    let user = p.page_table.is_some();
    // Its controlling terminal and the group in its foreground, or 0, -1.
    let (tty, tpgid) = match tty::controlling(p.sid) {
        Some(terminal) if user => (terminal.device(), terminal.foreground_group() as i64),
        _ => (0, -1),
    };
    let flags: u64 = if user { 0 } else { 0x0020_0000 }; // PF_KTHREAD
    let utime = p.cpu_nanos / NANOS_PER_TICK;
    let start = p.started_nanos / NANOS_PER_TICK;
    let memory = &p.user_memory;
    let mut line = String::new();
    let _ = write!(
        line,
        "{pid} ({name}) {state} {ppid} {pgrp} {sid} {tty} {tpgid} {flags} 0 0 0 0 {utime} 0 0 0 20 0 1 0 {start} {vsize} {pages} \
         18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 {brk_start} 0 0 0 0 0\n",
        pid = p.pid,
        name = name_of(p),
        state = p.state as char,
        ppid = p.parent,
        pgrp = p.pgid,
        sid = p.sid,
        vsize = pages * 4096,
        brk_start = memory.brk_start,
    );
    line
}

/// /proc/<pid>/status: the same facts, one per line, for people.
fn process_status(p: &ProcessInfo) -> String {
    let kb = pages_of(p) * 4;
    let state = if p.state == b'S' { "S (sleeping)" } else { "R (running)" };
    let mut text = String::new();
    let _ = write!(
        text,
        "Name:\t{}\nState:\t{}\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t{}\n",
        name_of(p),
        state,
        p.parent,
        pid = p.pid,
    );
    let who = &p.credentials;
    for (name, ids) in [("Uid", who.user), ("Gid", who.group)] {
        let _ = writeln!(text, "{name}:\t{}\t{}\t{}\t{}", ids.real, ids.effective, ids.saved, ids.file);
    }
    text.push_str("Groups:\t");
    for group in who.groups() {
        let _ = write!(text, "{group} ");
    }
    text.push('\n');
    if p.page_table.is_some() {
        let _ = write!(text, "VmSize:\t{kb:8} kB\nVmRSS:\t{kb:8} kB\n");
    }
    let cwd = if p.cwd.is_empty() { "/" } else { &p.cwd };
    let _ = write!(text, "Threads:\t{}\nCwd:\t{cwd}\n", p.threads);
    for (name, set) in [("Inh", who.inheritable), ("Prm", who.permitted), ("Eff", who.effective), ("Bnd", who.bounding), ("Amb", 0)] {
        let _ = writeln!(text, "Cap{name}:\t{set:016x}");
    }
    let _ = writeln!(text, "NoNewPrivs:\t{}", who.no_new_privileges as u8);
    text
}

fn meminfo() -> String {
    let (total, free) = crate::memory::memory_stats();
    // The page cache gives memory back when it's needed, so it counts as
    // available, as on Linux.
    let cached = crate::cache::cached_bytes() / 1024;
    let (total, free) = (total / 1024, free / 1024);
    let mut text = String::new();
    for (name, value) in [
        ("MemTotal", total),
        ("MemFree", free),
        ("MemAvailable", free + cached),
        ("Buffers", 0),
        ("Cached", cached),
        ("SwapCached", 0),
        ("SwapTotal", 0),
        ("SwapFree", 0),
        ("Shmem", 0),
        ("SReclaimable", 0),
    ] {
        let _ = writeln!(text, "{:<16}{value:8} kB", format!("{name}:"));
    }
    text
}

/// /proc/stat: CPU time since boot in ticks (user, nice, system, idle, and
/// six more Velora doesn't distinguish), and a few counters.
fn system_stat() -> String {
    // A line for all the cores together, and one for each.
    let line = |[user, system, idle]: [u64; 3]| {
        format!("{} 0 {} {} 0 0 0 0 0 0\n", user / NANOS_PER_TICK, system / NANOS_PER_TICK, idle / NANOS_PER_TICK)
    };
    let mut total = [0; 3];
    let mut each = String::new();
    for (core, times) in scheduler::cpu_times() {
        total = core::array::from_fn(|i| total[i] + times[i]);
        let _ = write!(each, "cpu{core} {}", line(times));
    }
    let (switches, created) = scheduler::counters();
    let processes = scheduler::processes();
    let running = processes.iter().filter(|p| p.state == b'R' && p.page_table.is_some()).count();
    let blocked = 0;
    format!(
        "cpu  {}{each}intr 0\nctxt {switches}\nbtime {}\nprocesses {created}\nprocs_running {running}\nprocs_blocked {blocked}\n",
        line(total),
        crate::time::boot_epoch_seconds(),
    )
}

/// Seconds since boot, and seconds spent idle, to the hundredth.
fn uptime() -> String {
    let up = crate::time::uptime_nanos() / NANOS_PER_TICK;
    // (Of all the cores together, as on Linux.)
    let idle = scheduler::cpu_times().map(|(_, times)| times[2]).sum::<u64>() / NANOS_PER_TICK;
    format!("{}.{:02} {}.{:02}\n", up / 100, up % 100, idle / 100, idle % 100)
}

/// Load averages over 1, 5 and 15 minutes, runnable/total processes, and
/// the newest pid.
fn loadavg() -> String {
    let loads = scheduler::load_averages();
    let processes = scheduler::processes();
    let running = processes.iter().filter(|p| p.state == b'R' && p.page_table.is_some()).count();
    let newest = processes.iter().map(|p| p.pid).max().unwrap_or(0);
    let mut text = String::new();
    for load in loads {
        // Fixed point with 11 fraction bits; two decimal places.
        let hundredths = (load * 100 + (1 << 10)) >> 11;
        let _ = write!(text, "{}.{:02} ", hundredths / 100, hundredths % 100);
    }
    let _ = writeln!(text, "{running}/{} {newest}", processes.len());
    text
}

/// Each core's description, from CPUID: they're all alike.
fn cpuinfo() -> String {
    use core::arch::x86_64::__cpuid;
    let leaf0 = __cpuid(0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

    let mut model = String::from("unknown");
    if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
        let mut brand = [0u8; 48];
        for (i, leaf) in (0x8000_0002u32..=0x8000_0004).enumerate() {
            let r = __cpuid(leaf);
            for (j, reg) in [r.eax, r.ebx, r.ecx, r.edx].iter().enumerate() {
                brand[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&reg.to_le_bytes());
            }
        }
        let end = brand.iter().position(|&b| b == 0).unwrap_or(48);
        model = String::from_utf8_lossy(&brand[..end]).trim().to_string();
    }
    let leaf1 = __cpuid(1);
    let family = (leaf1.eax >> 8) & 0xF;
    let model_number = (leaf1.eax >> 4) & 0xF;
    let mhz = crate::time::tsc_hz() / 1_000_000;
    let vendor = String::from_utf8_lossy(&vendor);
    let used = crate::this_core::used();
    let count = used.count_ones();
    crate::this_core::numbers(used)
        .map(|core| {
            format!(
                "processor\t: {core}\nvendor_id\t: {vendor}\ncpu family\t: {family}\nmodel\t\t: {model_number}\nmodel name\t: {model}\ncpu MHz\t\t: {mhz}.000\nsiblings\t: {count}\ncore id\t\t: {core}\ncpu cores\t: {count}\n\n"
            )
        })
        .collect()
}
