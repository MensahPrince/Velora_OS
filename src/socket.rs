// ============================================================
// socket.rs
// Unix-domain sockets (AF_UNIX), as Linux has them (net/unix/af_unix.c,
// net/socket.c, net/core/scm.c): processes on one machine talking to each
// other, which Neovim's server and plugin channels, libuv's child-process
// pipes and many daemons are built on. There's no network yet, so other
// families are EAFNOSUPPORT.
//
// A socket is an open file (`file::Object::Socket`) holding a `Core`: its
// receive queue, its name, and what it's connected to. Three kinds:
//
// - SOCK_STREAM: a byte stream, like a pipe each way.
// - SOCK_DGRAM: messages that keep their boundaries, sent to a name or to
//   the socket connected to.
// - SOCK_SEQPACKET: messages that keep their boundaries, over a connection.
//
// Names are paths (a socket file is made there, whose inode number the
// socket is then found by) or abstract names (starting with a NUL byte, in no
// filesystem). `connect` on a stream or seqpacket socket completes at
// once, as on Linux: the server's end is made then and waits in the
// listener's queue for `accept`, and the client can write to it already.
//
// Flow control is Linux's: what a socket has sent and the other end
// hasn't read yet counts against its send buffer (SO_SNDBUF, 208 KiB),
// and a datagram receiver holds at most 11 messages from sockets not
// connected to it (net.unix.max_dgram_qlen, 10).
//
// Messages can carry descriptors (SCM_RIGHTS) and credentials
// (SCM_CREDENTIALS). Linux collects descriptors that only reach
// themselves through sockets in flight; Velora doesn't, so a socket sent
// over itself and then closed stays allocated.
//
// Rules this code keeps: the heap (every `Core`, `Packet` and `Arc`) is
// touched only under the kernel's page table, and user memory only
// outside it, through a stack buffer; no thread holds two sockets' locks
// at once; and nothing that could free a socket is dropped while a lock
// is held, since freeing one locks its peer.
// ============================================================

use crate::cred;
use crate::file::{self, EventCounts, Handle, PollStatus};
use crate::personality::linux::{kernel, ERESTARTSYS};
use crate::process;
use crate::scheduler::{self, with_kernel_page_table, Channel};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Mutex;

const EPERM: i64 = 1;
const ENOENT: i64 = 2;
const EBADF: i64 = 9;
const EAGAIN: i64 = 11;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const EPIPE: i64 = 32;
const EMSGSIZE: i64 = 90;
const EPROTOTYPE: i64 = 91;
const ENOPROTOOPT: i64 = 92;
const EPROTONOSUPPORT: i64 = 93;
const ESOCKTNOSUPPORT: i64 = 94;
const EOPNOTSUPP: i64 = 95;
const EAFNOSUPPORT: i64 = 97;
const EADDRINUSE: i64 = 98;
const ENOBUFS: i64 = 105;
const ECONNRESET: i64 = 104;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ECONNREFUSED: i64 = 111;

const AF_UNSPEC: u16 = 0;
const AF_UNIX: u16 = 1;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_RAW: u64 = 3;
const SOCK_SEQPACKET: u64 = 5;
const SOCK_TYPE_MASK: u64 = 0xf;
const SOCK_MAX: u64 = 11;
const SOCK_NONBLOCK: u64 = file::O_NONBLOCK;
const SOCK_CLOEXEC: u64 = file::O_CLOEXEC;

const MSG_OOB: u64 = 0x1;
const MSG_PEEK: u64 = 0x2;
const MSG_CTRUNC: u32 = 0x8;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_NOSIGNAL: u64 = 0x4000;
const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;

const SOL_SOCKET: u64 = 1;
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
/// The most descriptors one message carries.
const SCM_MAX_FD: usize = 253;

const SO_REUSEADDR: u64 = 2;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_BROADCAST: u64 = 6;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_KEEPALIVE: u64 = 9;
const SO_OOBINLINE: u64 = 10;
const SO_LINGER: u64 = 13;
const SO_PASSCRED: u64 = 16;
const SO_PEERCRED: u64 = 17;
const SO_RCVLOWAT: u64 = 18;
const SO_SNDLOWAT: u64 = 19;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_ACCEPTCONN: u64 = 30;
const SO_PASSSEC: u64 = 34;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;

/// Linux's defaults and limits for socket buffers (net.core.wmem_default,
/// wmem_max, rmem_*), and the least they can be set to.
const BUFFER_DEFAULT: usize = 212_992;
const BUFFER_MAX: usize = 212_992;
const SNDBUF_MIN: usize = 4608;
const RCVBUF_MIN: usize = 2304;

/// net.unix.max_dgram_qlen.
const MAX_DGRAM_QLEN: usize = 10;
/// net.core.somaxconn: the most a backlog can be.
const SOMAXCONN: u32 = 4096;
/// The longest address: sun_family and 108 bytes of sun_path.
const ADDRESS_MAX: usize = 110;
/// How many iovecs one call may name (UIO_MAXIOV).
const IOV_MAX: u64 = 1024;
/// The most control data one sendmsg may carry (net.core.optmem_max).
const CONTROL_MAX: usize = 131_072;

// sk_shutdown's bits.
const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Stream,
    Dgram,
    SeqPacket,
}

impl Kind {
    fn number(self) -> u64 {
        match self {
            Kind::Stream => SOCK_STREAM,
            Kind::Dgram => SOCK_DGRAM,
            Kind::SeqPacket => SOCK_SEQPACKET,
        }
    }

    fn connection_based(self) -> bool {
        self != Kind::Dgram
    }
}

/// A process's credentials as a socket passes them: `struct ucred`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Cred {
    pid: i32,
    uid: u32,
    gid: u32,
}

impl Cred {
    fn current() -> Cred {
        let who = cred::current();
        Cred { pid: scheduler::current_tgid() as i32, uid: who.user.effective, gid: who.group.effective }
    }

    /// What SO_PEERCRED gives with no peer: pid 0, and the overflow ids.
    const NONE: Cred = Cred { pid: 0, uid: 65534, gid: 65534 };

    fn bytes(&self) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0..4].copy_from_slice(&self.pid.to_le_bytes());
        out[4..8].copy_from_slice(&self.uid.to_le_bytes());
        out[8..12].copy_from_slice(&self.gid.to_le_bytes());
        out
    }
}

/// A socket's name.
#[derive(Clone, PartialEq, Eq)]
enum Name {
    /// A path, as given (`getsockname` gives it back so). Once bound, the
    /// inode number of the socket file made there, which the table of names
    /// goes by; 0 before.
    Path { given: Vec<u8>, file: u32 },
    /// An abstract name: sun_path's bytes, the leading NUL included.
    Abstract(Vec<u8>),
}

impl Name {
    /// As a `struct sockaddr_un` (only as long as it needs to be): a path
    /// with its NUL, an abstract name as it is.
    fn address(&self) -> Vec<u8> {
        let mut out = Vec::from(AF_UNIX.to_le_bytes());
        match self {
            Name::Path { given, .. } => {
                out.extend_from_slice(given);
                out.push(0);
            }
            Name::Abstract(bytes) => out.extend_from_slice(bytes),
        }
        out
    }
}

/// One message, or one piece of a stream, in a receive queue.
struct Packet {
    data: Vec<u8>,
    /// How much of a stream piece has been read.
    offset: usize,
    fds: Vec<Handle>,
    cred: Cred,
    /// The sender: what it sent counts against its buffer until read.
    from: Weak<Core>,
    /// The sender's name, for `recvfrom` on a datagram.
    from_name: Option<Name>,
}

impl Packet {
    fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }
}

enum Conn {
    None,
    Listening { backlog: usize, pending: VecDeque<Arc<Core>> },
    /// Connected (a datagram socket: to the one it sends to by default).
    /// The peer's name is kept, as Linux keeps the peer itself, so
    /// `getpeername` still answers after it's closed.
    Connected { peer: Weak<Core>, peer_name: Option<Name> },
}

struct State {
    name: Option<Name>,
    conn: Conn,
    queue: VecDeque<Packet>,
    /// sk_shutdown: RCV_SHUTDOWN and SEND_SHUTDOWN.
    shutdown: u8,
    /// SO_ERROR: set by a peer that went away without reading what it was
    /// sent (ECONNRESET); taken by the next read or SO_ERROR.
    error: i64,
    /// What this socket has sent that hasn't been read yet (Linux's
    /// sk_wmem_alloc, without its per-buffer overhead).
    in_flight: usize,
    sndbuf: usize,
    rcvbuf: usize,
    pass_cred: bool,
    /// SO_PEERCRED: the peer's credentials when it connected (or when it
    /// listened, for a client).
    peer_cred: Cred,
    /// A listener's own credentials, from `listen`, for clients.
    listen_cred: Cred,
    /// False for a server end still waiting for `accept`: closing it
    /// then resets the client.
    accepted: bool,
    /// Options that are kept and read back, and change nothing here.
    options: [u64; 8],
    events: EventCounts,
}

pub struct Core {
    kind: Kind,
    state: Mutex<State>,
}

/// Every AF_UNIX socket, for /proc/net/unix.
static SOCKETS: Mutex<Vec<Weak<Core>>> = Mutex::new(Vec::new());

/// /proc/net/unix. The state is Linux's SS_UNCONNECTED (1) or SS_CONNECTED
/// (3); a listener has the flag __SO_ACCEPTCON.
pub fn proc_unix() -> String {
    let mut out = String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
    let sockets: Vec<Arc<Core>> = SOCKETS.lock().iter().filter_map(Weak::upgrade).collect();
    for core in sockets {
        let state = core.state.lock();
        let (count, flags, phase) = match &state.conn {
            Conn::None => (2, 0, 1),
            Conn::Listening { .. } => (2, 0x10000, 1),
            Conn::Connected { .. } => (3, 0, 3),
        };
        let kind = match core.kind {
            Kind::Stream => SOCK_STREAM,
            Kind::Dgram => SOCK_DGRAM,
            Kind::SeqPacket => SOCK_SEQPACKET,
        };
        out.push_str(&alloc::format!("0000000000000000: {count:08X} 00000000 {flags:08X} {kind:04X} {phase:02X} {:5}", 0));
        let path = match &state.name {
            None => &[][..],
            Some(Name::Path { given, .. }) => &given[..],
            Some(Name::Abstract(bytes)) => &bytes[..],
        };
        if !path.is_empty() {
            out.push(' ');
            // An abstract name's NULs are shown as @.
            let shown: Vec<u8> = path.iter().map(|&b| if b == 0 { b'@' } else { b }).collect();
            out.push_str(&String::from_utf8_lossy(&shown));
        }
        out.push('\n');
    }
    out
}

impl Core {
    /// A new socket, listed with the others.
    fn register(kind: Kind) -> Arc<Core> {
        let core = Arc::new(Core::new(kind));
        let mut sockets = SOCKETS.lock();
        sockets.retain(|weak| weak.strong_count() > 0);
        sockets.push(Arc::downgrade(&core));
        core
    }

    fn new(kind: Kind) -> Core {
        Core {
            kind,
            state: Mutex::new(State {
                name: None,
                conn: Conn::None,
                queue: VecDeque::new(),
                shutdown: 0,
                error: 0,
                in_flight: 0,
                sndbuf: BUFFER_DEFAULT,
                rcvbuf: BUFFER_DEFAULT,
                pass_cred: false,
                peer_cred: Cred::NONE,
                listen_cred: Cred::NONE,
                accepted: true,
                options: [0; 8],
                events: EventCounts::default(),
            }),
        }
    }

    /// What its readers, and its senders waiting for room, sleep on.
    fn channel(&self) -> Channel {
        self as *const Core as Channel
    }

    /// What sockets waiting for room in its queue (datagram senders) or
    /// its backlog (`connect`) sleep on.
    fn room_channel(&self) -> Channel {
        self.channel() + 1
    }
}

impl State {
    /// A server end `accept` couldn't give a descriptor: back to the
    /// front of the listener's queue, unaccepted.
    fn accepted_back(&mut self, server: Arc<Core>) {
        server.state.lock().accepted = false;
        if let Conn::Listening { pending, .. } = &mut self.conn {
            pending.push_front(server);
        }
    }
}

impl Drop for Core {
    /// The last descriptor for it closed (or, for a server end never
    /// accepted, its listener). As Linux's `unix_release_sock`: a peer
    /// connected to it sees both directions shut, and ECONNRESET too if
    /// this end left data unread or was never accepted; what it was sent
    /// stops counting against its senders.
    fn drop(&mut self) {
        // Nobody else can reach it now: the lock is free.
        let (packets, reset, name, conn) = {
            let mut state = self.state.lock();
            let packets = core::mem::take(&mut state.queue);
            let reset = !packets.is_empty() || !state.accepted;
            (packets, reset, state.name.take(), core::mem::replace(&mut state.conn, Conn::None))
        };
        if let Some(name) = name {
            unregister(&name, self as *const Core);
        }
        if let Conn::Connected { peer, .. } = &conn {
            if self.kind.connection_based() {
                if let Some(peer) = peer.upgrade() {
                    {
                        let mut other = peer.state.lock();
                        other.shutdown = SHUTDOWN_MASK;
                        if reset {
                            other.error = ECONNRESET;
                        }
                        other.events.input += 1;
                        other.events.output += 1;
                    }
                    scheduler::wake(peer.channel());
                }
            }
        }
        drop(conn); // a listener's waiting connections: each resets its client
        for packet in packets {
            release(&packet.from, packet.data.len());
        }
    }
}

/// What `from` sent, `len` bytes, has been read (or dropped): it no longer
/// counts against its send buffer.
fn release(from: &Weak<Core>, len: usize) {
    if let Some(sender) = from.upgrade() {
        {
            let mut state = sender.state.lock();
            state.in_flight = state.in_flight.saturating_sub(len);
            state.events.output += 1;
        }
        scheduler::wake(sender.channel());
    }
}

// ------------------------------------------------------------------
// Names.
// ------------------------------------------------------------------

/// Every bound name: abstract names with their kind (each kind has its
/// own), paths by the inode number of the file there.
static NAMES: Mutex<Vec<(Key, Weak<Core>)>> = Mutex::new(Vec::new());

#[derive(PartialEq, Eq)]
enum Key {
    File(u32),
    Abstract(Vec<u8>, Kind),
}

fn key_of(name: &Name, kind: Kind) -> Key {
    match name {
        Name::Path { file, .. } => Key::File(*file),
        Name::Abstract(bytes) => Key::Abstract(bytes.clone(), kind),
    }
}

/// The live socket bound to `key`. The `Arc` is made after the table's
/// lock is let go of, in case it's the last one.
fn lookup(key: &Key) -> Option<Arc<Core>> {
    let weak = NAMES.lock().iter().find(|(k, w)| k == key && w.strong_count() > 0).map(|(_, w)| w.clone())?;
    weak.upgrade()
}

fn unregister(name: &Name, core: *const Core) {
    let mut names = NAMES.lock();
    names.retain(|(_, weak)| !core::ptr::eq(weak.as_ptr(), core) && weak.strong_count() > 0);
    let _ = name;
}

/// The socket file that is inode `number` was removed: a socket bound there
/// can't be found by it any more, as on Linux (it stays bound and
/// listening).
pub fn forget_file(number: u32) {
    NAMES.lock().retain(|(key, _)| !matches!(key, Key::File(file) if *file == number));
}

/// A `struct sockaddr_un` read from the program.
enum Address {
    /// sun_family alone (2 bytes): bind's "make up a name".
    Unnamed,
    /// AF_UNSPEC: a datagram `connect`'s "disconnect".
    Unspecified,
    Named(Name),
}

/// Read the address at `ptr` (`len` bytes), as Linux's
/// `move_addr_to_kernel` and `unix_validate_addr`: EINVAL for a length
/// past 128 bytes, or one that leaves no room for a name, or past
/// sockaddr_un, or a family not AF_UNIX.
fn read_address(ptr: u64, len: u64) -> Result<Address, i64> {
    let len = len as i32;
    if !(0..=128).contains(&len) {
        return Err(EINVAL);
    }
    let len = len as usize;
    let mut raw = [0u8; 128];
    if len > 0 {
        if !user_range_ok(ptr, len, false) {
            return Err(EFAULT);
        }
        copy_from_user(ptr, &mut raw[..len]);
    }
    let family = if len >= 2 { u16::from_le_bytes([raw[0], raw[1]]) } else { u16::MAX };
    if len >= 2 && family == AF_UNSPEC {
        return Ok(Address::Unspecified);
    }
    if len == 2 && family == AF_UNIX {
        return Ok(Address::Unnamed);
    }
    if len <= 2 || len > ADDRESS_MAX || family != AF_UNIX {
        return Err(EINVAL);
    }
    // The name goes on the heap: made under the kernel's page table.
    let path = &raw[2..len];
    if path[0] == 0 {
        return Ok(Address::Named(with_kernel_page_table(|| Name::Abstract(path.to_vec()))));
    }
    let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let text = core::str::from_utf8(&path[..end]).map_err(|_| ENOENT)?;
    Ok(Address::Named(with_kernel_page_table(|| Name::Path { given: text.as_bytes().to_vec(), file: 0 })))
}

/// The name an address gives: EINVAL for a bare family or AF_UNSPEC.
fn named(address: Address) -> Result<Name, i64> {
    match address {
        Address::Named(name) => Ok(name),
        _ => Err(EINVAL),
    }
}

/// Give an address back to the program, as Linux's `move_addr_to_user`:
/// as much as fits at `ptr`, and its real length at `len_ptr`. EINVAL
/// for a negative length.
pub(crate) fn write_address(ptr: u64, len_ptr: u64, address: &[u8]) -> Result<(), i64> {
    if ptr == 0 {
        return Ok(());
    }
    if !user_range_ok(len_ptr, 4, true) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 4];
    copy_from_user(len_ptr, &mut raw);
    let room = i32::from_le_bytes(raw);
    if room < 0 {
        return Err(EINVAL);
    }
    let count = address.len().min(room as usize);
    if count > 0 {
        if !user_range_ok(ptr, count, true) {
            return Err(EFAULT);
        }
        copy_to_user(ptr, &address[..count]);
    }
    copy_to_user(len_ptr, &(address.len() as u32).to_le_bytes());
    Ok(())
}

/// The path a name was given as. (It was read as a string: `read_address`.)
fn path_of(given: &[u8]) -> &str {
    core::str::from_utf8(given).unwrap_or("")
}

/// Make the socket file at a path a socket binds to: its inode number.
/// EADDRINUSE if something's there already.
fn make_socket_file(path: &str) -> Result<u32, i64> {
    file::mknod(path, crate::ext2::S_IFSOCK as u64 | 0o777, 0).map_err(|errno| if errno == file::EEXIST { EADDRINUSE } else { errno })
}

// ------------------------------------------------------------------
// The socket behind a descriptor, kept alive across page-table switches.
// ------------------------------------------------------------------

/// A socket held by a syscall. The `Core` lives on the heap, which the
/// program's page table doesn't map: only `core()`'s address may be used
/// outside the kernel's (as a wait channel), and its kind is copied here.
struct Held {
    core: Option<Arc<Core>>,
    kind: Kind,
}

impl Held {
    fn new(core: Arc<Core>) -> Held {
        let kind = with_kernel_page_table(|| core.kind);
        Held { core: Some(core), kind }
    }

    fn core(&self) -> &Arc<Core> {
        self.core.as_ref().unwrap()
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let core = self.core.take();
        with_kernel_page_table(|| drop(core));
    }
}

/// The socket descriptor `fd` refers to: EBADF if it isn't open,
/// ENOTSOCK if it isn't a socket.
fn held(fd: u64) -> Result<Held, i64> {
    let fd = fd as i32;
    if fd < 0 {
        return Err(EBADF);
    }
    with_kernel_page_table(|| file::socket_of(fd as u64)).map(|core| Held::new(core))
}

/// Run `f` on the socket's state, under its lock and the kernel's page
/// table.
fn with_state<R>(held: &Held, f: impl FnOnce(&mut State) -> R) -> R {
    with_kernel_page_table(|| f(&mut held.core().state.lock()))
}

/// Install `core` as a new descriptor.
fn install(core: Arc<Core>, flags: u64) -> Result<u64, i64> {
    let handle = file::socket(core, flags);
    scheduler::fd_install(handle, flags & SOCK_CLOEXEC != 0, 0).ok_or(EMFILE)
}

/// Wait on `channels` until `attempt` gives something, as `scheduler::
/// Wait`'s pattern: EAGAIN at once if `nonblocking`, ERESTARTSYS (EINTR,
/// or the call made again under SA_RESTART) on a signal.
pub(crate) fn blocking<T>(channels: &[Channel], nonblocking: bool, mut attempt: impl FnMut() -> Option<Result<T, i64>>) -> Result<T, i64> {
    let wait = scheduler::Wait::new(channels, None);
    loop {
        if let Some(done) = attempt() {
            return done;
        }
        if nonblocking {
            return Err(EAGAIN);
        }
        if process::interrupted() {
            return Err(ERESTARTSYS);
        }
        wait.sleep();
    }
}

pub(crate) fn nonblocking(fd: u64) -> bool {
    with_kernel_page_table(|| file::nonblocking(fd))
}

/// Raise SIGPIPE on the calling thread, as a write to a closed socket
/// does unless MSG_NOSIGNAL.
pub(crate) fn raise_sigpipe() {
    let info = crate::signal::SigInfo::from_process(crate::signal::SI_USER, scheduler::current_tgid(), cred::current().user.real);
    scheduler::send_to_thread(0, scheduler::current_pid(), crate::signal::SIGPIPE, info);
}

// ------------------------------------------------------------------
// Making sockets.
// ------------------------------------------------------------------

/// The kind a `socket`/`socketpair` type names, with its flags; checked
/// as Linux's `__sys_socket_create` and `unix_create`.
fn kind_of(family: u64, kind: u64, protocol: u64) -> Result<(Kind, u64), i64> {
    let flags = kind & !SOCK_TYPE_MASK;
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    let kind = kind & SOCK_TYPE_MASK;
    if family as i32 != AF_UNIX as i32 {
        return Err(EAFNOSUPPORT);
    }
    if kind >= SOCK_MAX {
        return Err(EINVAL);
    }
    let protocol = protocol as i32;
    if protocol != 0 && protocol != AF_UNIX as i32 {
        return Err(EPROTONOSUPPORT);
    }
    let kind = match kind {
        SOCK_STREAM => Kind::Stream,
        SOCK_DGRAM | SOCK_RAW => Kind::Dgram,
        SOCK_SEQPACKET => Kind::SeqPacket,
        _ => return Err(ESOCKTNOSUPPORT),
    };
    Ok((kind, flags))
}

/// socket(family, type, protocol).
pub fn socket(family: u64, kind: u64, protocol: u64) -> i64 {
    if family as i32 == crate::net::inet::AF_INET as i32 {
        return crate::net::inet::socket(kind, protocol);
    }
    if family as i32 == crate::net::packet::AF_PACKET as i32 {
        return crate::net::inet::packet_socket(kind, protocol);
    }
    if family as i32 == crate::net::netlink::AF_NETLINK as i32 {
        return crate::net::inet::netlink_socket(kind, protocol);
    }
    let (kind, flags) = match kind_of(family, kind as u32 as u64, protocol) {
        Ok(found) => found,
        Err(errno) => return -errno,
    };
    kernel(|| install(Core::register(kind), flags).map(|fd| fd as i64))
}

/// socketpair(family, type, protocol, sv): two sockets connected to each
/// other.
pub fn socketpair(family: u64, kind: u64, protocol: u64, sv: u64) -> i64 {
    if family as i32 == crate::net::inet::AF_INET as i32 {
        return crate::net::inet::socketpair(kind, protocol);
    }
    let (kind, flags) = match kind_of(family, kind as u32 as u64, protocol) {
        Ok(found) => found,
        Err(errno) => return -errno,
    };
    if !user_range_ok(sv, 8, true) {
        return -EFAULT;
    }
    let fds = kernel(|| {
        let a = Core::register(kind);
        let b = Core::register(kind);
        let cred = Cred::current();
        for (one, other) in [(&a, &b), (&b, &a)] {
            let mut state = one.state.lock();
            state.conn = Conn::Connected { peer: Arc::downgrade(other), peer_name: None };
            state.peer_cred = cred;
        }
        let first = install(a, flags)?;
        match install(b, flags) {
            Ok(second) => Ok(((second as i64) << 32) | first as i64),
            Err(errno) => {
                drop(scheduler::fd_take(first));
                Err(errno)
            }
        }
    });
    if fds < 0 {
        return fds;
    }
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&((fds & 0xFFFF_FFFF) as i32).to_le_bytes());
    out[4..8].copy_from_slice(&((fds >> 32) as i32).to_le_bytes());
    copy_to_user(sv, &out);
    0
}

// ------------------------------------------------------------------
// bind, listen, connect, accept.
// ------------------------------------------------------------------

/// bind(fd, addr, len). With just a family, a name is made up (Linux's
/// autobind): an abstract name of five hex digits.
pub fn bind(fd: u64, addr: u64, len: u64) -> i64 {
    if let Some(result) = crate::net::inet::bind(fd, addr, len) {
        return result;
    }
    // The descriptor first, as Linux: a name read already would be on the
    // heap, which can't be freed here, outside the kernel's page table.
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let address = match read_address(addr, len) {
        Ok(Address::Unspecified) => return -EINVAL,
        Ok(address) => address,
        Err(errno) => return -errno,
    };
    kernel(|| {
        let core = held.core();
        let name = match address {
            Address::Unnamed => {
                if core.state.lock().name.is_some() {
                    return Ok(0);
                }
                autoname(core.kind)?
            }
            Address::Named(name) => name,
            Address::Unspecified => unreachable!(),
        };
        let mut name = name;
        if let Name::Path { given, file } = &mut name {
            // As Linux: the file first (EADDRINUSE if it's there), then
            // whether the socket already has a name.
            *file = make_socket_file(path_of(given))?;
            if core.state.lock().name.is_some() {
                let _ = file::remove(path_of(given), false);
                return Err(EINVAL);
            }
        } else if core.state.lock().name.is_some() {
            return Err(EINVAL);
        }
        let key = key_of(&name, core.kind);
        let mut names = NAMES.lock();
        names.retain(|(_, weak)| weak.strong_count() > 0);
        if matches!(key, Key::Abstract(..)) && names.iter().any(|(k, _)| *k == key) {
            return Err(EADDRINUSE);
        }
        names.retain(|(k, _)| *k != key); // a path whose file was removed
        names.push((key, Arc::downgrade(core)));
        drop(names);
        core.state.lock().name = Some(name);
        Ok(0)
    })
}

/// A free abstract name of five hex digits, as Linux's `unix_autobind`.
fn autoname(kind: Kind) -> Result<Name, i64> {
    static NEXT: Mutex<u32> = Mutex::new(0);
    let mut next = NEXT.lock();
    if *next == 0 {
        *next = (crate::time::uptime_nanos() as u32) & 0xFFFFF;
    }
    for _ in 0..=0xFFFFF {
        *next = (*next + 1) & 0xFFFFF;
        let mut bytes = Vec::from([0u8]);
        for shift in [16, 12, 8, 4, 0] {
            bytes.push(b"0123456789abcdef"[((*next >> shift) & 0xF) as usize]);
        }
        let name = Name::Abstract(bytes);
        if lookup(&key_of(&name, kind)).is_none() {
            return Ok(name);
        }
    }
    Err(crate::file::ENOMEM)
}

/// listen(fd, backlog): EOPNOTSUPP for a datagram socket, EINVAL if it
/// has no name or is connected. The backlog is at most SOMAXCONN.
pub fn listen(fd: u64, backlog: u64) -> i64 {
    if let Some(result) = crate::net::inet::listen(fd, backlog) {
        return result;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let backlog = (backlog as u32).min(SOMAXCONN) as usize;
    kernel(|| {
        let core = held.core();
        if !core.kind.connection_based() {
            return Err(EOPNOTSUPP);
        }
        let grew;
        {
            let mut state = core.state.lock();
            if state.name.is_none() {
                return Err(EINVAL);
            }
            match &mut state.conn {
                Conn::None => grew = true,
                Conn::Listening { backlog: old, .. } => {
                    grew = backlog > *old;
                    *old = backlog;
                }
                Conn::Connected { .. } => return Err(EINVAL),
            }
            if matches!(state.conn, Conn::None) {
                state.conn = Conn::Listening { backlog, pending: VecDeque::new() };
            }
            state.listen_cred = Cred::current();
            state.peer_cred = state.listen_cred;
        }
        if grew {
            scheduler::wake(core.room_channel());
        }
        Ok(0)
    })
}

/// The socket bound to `name`, of kind `kind`. For a path: ENOENT if
/// there's no file, ECONNREFUSED if it isn't a socket's; for an abstract
/// name, ECONNREFUSED if nothing has it. EPROTOTYPE for another kind.
fn find(name: &Name, kind: Kind) -> Result<Arc<Core>, i64> {
    match name {
        Name::Path { given, .. } => {
            let found = lookup(&Key::File(file::socket_file(path_of(given))?)).ok_or(ECONNREFUSED)?;
            if found.kind != kind {
                return Err(EPROTOTYPE);
            }
            Ok(found)
        }
        Name::Abstract(_) => lookup(&key_of(name, kind)).ok_or(ECONNREFUSED),
    }
}

/// connect(fd, addr, len).
pub fn connect(fd: u64, addr: u64, len: u64) -> i64 {
    if let Some(result) = crate::net::inet::connect(fd, addr, len) {
        return result;
    }
    // The descriptor first, as Linux: a name read already would be on the
    // heap, which can't be freed here, outside the kernel's page table.
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let address = match read_address(addr, len) {
        Ok(address) => address,
        Err(errno) => return -errno,
    };
    let kind = held.kind;
    if kind == Kind::Dgram {
        return kernel(|| connect_dgram(held.core(), address));
    }
    let name = match address {
        Address::Named(name) => name,
        _ => return -EINVAL,
    };
    let nonblocking = nonblocking(fd);
    let listener = match with_kernel_page_table(|| {
        let found = find(&name, kind);
        drop(name);
        found
    }) {
        Ok(listener) => Held::new(listener),
        Err(errno) => return -errno,
    };
    let channels = with_kernel_page_table(|| [listener.core().room_channel()]);
    let result = blocking(&channels, nonblocking, || {
        Some(with_kernel_page_table(|| try_connect(held.core(), listener.core())).transpose()?)
    });
    match result {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// One try at connecting `client` to `listener`: `Ok(None)` if its
/// backlog is full, to wait. As Linux's `unix_stream_connect`, the
/// listener is checked before the client's own state. One lock at a time.
fn try_connect(client: &Arc<Core>, listener: &Arc<Core>) -> Result<Option<()>, i64> {
    let listening = |state: &State| state.shutdown & RCV_SHUTDOWN == 0 && matches!(state.conn, Conn::Listening { .. });
    let full = |state: &State| matches!(&state.conn, Conn::Listening { backlog, pending } if pending.len() > *backlog);
    let (listener_name, listener_cred) = {
        let state = listener.state.lock();
        if !listening(&state) {
            return Err(ECONNREFUSED);
        }
        if full(&state) {
            return Ok(None);
        }
        (state.name.clone(), state.listen_cred)
    };
    let client_name = {
        let state = client.state.lock();
        match state.conn {
            Conn::Connected { .. } => return Err(EISCONN),
            Conn::Listening { .. } => return Err(EINVAL),
            Conn::None => {}
        }
        state.name.clone()
    };
    // The server's end, made now, as on Linux. Nobody else can see it
    // yet, so locking it under the listener's lock is safe.
    let server = Core::register(client.kind);
    {
        let mut state = listener.state.lock();
        if !listening(&state) {
            return Err(ECONNREFUSED);
        }
        if full(&state) {
            drop(state);
            drop(server); // not connected to anyone yet: resets nobody
            return Ok(None);
        }
        {
            let mut server_state = server.state.lock();
            server_state.name = listener_name.clone();
            server_state.conn = Conn::Connected { peer: Arc::downgrade(client), peer_name: client_name };
            server_state.peer_cred = Cred::current();
            server_state.accepted = false;
        }
        let server_weak = Arc::downgrade(&server);
        if let Conn::Listening { pending, .. } = &mut state.conn {
            pending.push_back(server);
        }
        state.events.input += 1;
        drop(state);
        let mut client_state = client.state.lock();
        client_state.conn = Conn::Connected { peer: server_weak, peer_name: listener_name };
        client_state.peer_cred = listener_cred;
    }
    scheduler::wake(listener.channel());
    Ok(Some(()))
}

/// connect on a datagram socket: the socket it sends to by default, and
/// the only one it receives from. AF_UNSPEC disconnects.
fn connect_dgram(core: &Arc<Core>, address: Address) -> Result<i64, i64> {
    let peer = match address {
        Address::Unspecified => None,
        Address::Unnamed => return Err(EINVAL),
        Address::Named(name) => Some((find(&name, Kind::Dgram)?, name)),
    };
    let mut state = core.state.lock();
    state.conn = match &peer {
        Some((peer, name)) => Conn::Connected { peer: Arc::downgrade(peer), peer_name: Some(name.clone()) },
        None => Conn::None,
    };
    drop(state);
    drop(peer);
    Ok(0)
}

/// accept4(fd, addr, len, flags).
pub fn accept(fd: u64, addr: u64, len_ptr: u64, flags: u64) -> i64 {
    if let Some(result) = crate::net::inet::accept(fd, addr, len_ptr, flags) {
        return result;
    }
    let flags = flags as u32 as u64;
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return -EINVAL;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let checked = kernel(|| {
        let core = held.core();
        if !core.kind.connection_based() {
            return Err(EOPNOTSUPP);
        }
        match core.state.lock().conn {
            Conn::Listening { .. } => Ok(0),
            _ => Err(EINVAL),
        }
    });
    if checked < 0 {
        return checked;
    }
    let nonblocking = nonblocking(fd);
    let channels = with_kernel_page_table(|| [held.core().channel()]);
    let result = blocking(&channels, nonblocking, || {
        with_kernel_page_table(|| {
            let core = held.core();
            let mut state = core.state.lock();
            let shut = state.shutdown & RCV_SHUTDOWN != 0;
            let Conn::Listening { pending, .. } = &mut state.conn else { return Some(Err(EINVAL)) };
            match pending.pop_front() {
                Some(server) => Some(Ok(Held::new(server))),
                None if shut => Some(Err(EINVAL)),
                None => None,
            }
        })
    });
    let server = match result {
        Ok(server) => server,
        Err(errno) => return -errno,
    };
    let mut address_raw = [0u8; ADDRESS_MAX + 1];
    let mut address_len = 0;
    let installed = with_kernel_page_table(|| {
        let core = held.core();
        scheduler::wake(core.room_channel()); // room in the backlog
        let server_core = server.core().clone();
        {
            let mut state = server_core.state.lock();
            state.accepted = true;
            let address = match &state.conn {
                Conn::Connected { peer_name: Some(name), .. } => name.address(),
                _ => Vec::from(AF_UNIX.to_le_bytes()),
            };
            address_raw[..address.len()].copy_from_slice(&address);
            address_len = address.len();
        }
        match install(server_core, flags) {
            Ok(fd) => Ok(fd),
            Err(errno) => {
                // Back to the front of the queue, for the next accept.
                let mut state = core.state.lock();
                state.accepted_back(server.core().clone());
                Err(errno)
            }
        }
    });
    drop(server);
    let fd = match installed {
        Ok(fd) => fd,
        Err(errno) => return -errno,
    };
    // Linux has already accepted when it writes the address: a fault
    // there loses nothing but the address.
    match write_address(addr, len_ptr, &address_raw[..address_len]) {
        Ok(()) => fd as i64,
        Err(errno) => -errno,
    }
}

/// getsockname / getpeername(fd, addr, len).
pub fn name(fd: u64, addr: u64, len_ptr: u64, peer: bool) -> i64 {
    if let Some(result) = crate::net::inet::name(fd, addr, len_ptr, peer) {
        return result;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let mut raw = [0u8; ADDRESS_MAX + 1];
    let found = with_state(&held, |state| {
        let name = if peer {
            match &state.conn {
                Conn::Connected { peer_name, .. } => peer_name.as_ref(),
                _ => return Err(ENOTCONN),
            }
        } else {
            state.name.as_ref()
        };
        let address = name.map_or_else(|| Vec::from(AF_UNIX.to_le_bytes()), Name::address);
        raw[..address.len()].copy_from_slice(&address);
        Ok(address.len())
    });
    let len = match found {
        Ok(len) => len,
        Err(errno) => return -errno,
    };
    if !user_range_ok(len_ptr, 4, true) {
        return -EFAULT;
    }
    match write_address(addr, len_ptr, &raw[..len]) {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

/// shutdown(fd, how), as Linux's `unix_shutdown`: shutting one's own
/// reading shuts the peer's writing and the other way round. Allowed
/// whether or not it's connected.
pub fn shutdown(fd: u64, how: u64) -> i64 {
    if let Some(result) = crate::net::inet::shutdown(fd, how) {
        return result;
    }
    let how = how as i32;
    if !(0..=2).contains(&how) {
        return -EINVAL;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let mode = ((how + 1) as u8) & SHUTDOWN_MASK;
    kernel(|| {
        let core = held.core();
        let peer = {
            let mut state = core.state.lock();
            state.shutdown |= mode;
            state.events.input += 1;
            match &state.conn {
                Conn::Connected { peer, .. } if core.kind.connection_based() => peer.upgrade(),
                _ => None,
            }
        };
        scheduler::wake(core.channel());
        if let Some(peer) = &peer {
            let mut peer_mode = 0;
            if mode & RCV_SHUTDOWN != 0 {
                peer_mode |= SEND_SHUTDOWN;
            }
            if mode & SEND_SHUTDOWN != 0 {
                peer_mode |= RCV_SHUTDOWN;
            }
            {
                let mut state = peer.state.lock();
                state.shutdown |= peer_mode;
                state.events.input += 1;
            }
            scheduler::wake(peer.channel());
        }
        drop(peer);
        Ok(0)
    })
}

// ------------------------------------------------------------------
// Options.
// ------------------------------------------------------------------

/// Which slot of `State::options` keeps an option that's only read back.
fn kept_option(name: u64) -> Option<usize> {
    [SO_REUSEADDR, SO_BROADCAST, SO_KEEPALIVE, SO_OOBINLINE, SO_PASSSEC, SO_RCVLOWAT, SO_SNDLOWAT]
        .iter()
        .position(|&option| option == name)
}

/// getsockopt(fd, level, name, value, len).
pub fn getsockopt(fd: u64, level: u64, name: u64, value: u64, len_ptr: u64) -> i64 {
    if let Some(result) = crate::net::inet::getsockopt(fd, level, name, value, len_ptr) {
        return result;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    if level as i32 != SOL_SOCKET as i32 {
        return -EOPNOTSUPP;
    }
    if !user_range_ok(len_ptr, 4, true) {
        return -EFAULT;
    }
    let mut raw = [0u8; 4];
    copy_from_user(len_ptr, &mut raw);
    let room = i32::from_le_bytes(raw);
    if room < 0 {
        return -EINVAL;
    }
    let kind = held.kind;
    let answer: Result<[u8; 16], i64> = with_state(&held, |state| {
        let int = |value: i64| {
            let mut out = [0u8; 16];
            out[0..4].copy_from_slice(&(value as i32).to_le_bytes());
            out
        };
        Ok(match name as u32 as u64 {
            SO_TYPE => int(kind.number() as i64),
            SO_ERROR => int(core::mem::take(&mut state.error)),
            SO_SNDBUF => int(state.sndbuf as i64),
            SO_RCVBUF => int(state.rcvbuf as i64),
            SO_PASSCRED => int(state.pass_cred as i64),
            SO_ACCEPTCONN => int(matches!(state.conn, Conn::Listening { .. }) as i64),
            SO_PROTOCOL => int(0),
            SO_DOMAIN => int(AF_UNIX as i64),
            SO_PEERCRED => {
                let mut out = [0u8; 16];
                out[..12].copy_from_slice(&state.peer_cred.bytes());
                out
            }
            SO_LINGER | SO_RCVTIMEO | SO_SNDTIMEO => [0u8; 16],
            other => match kept_option(other) {
                Some(slot) => int(state.options[slot] as i64),
                None => return Err(ENOPROTOOPT),
            },
        })
    });
    let answer = match answer {
        Ok(answer) => answer,
        Err(errno) => return -errno,
    };
    let size = match name as u32 as u64 {
        SO_PEERCRED => 12,
        SO_LINGER => 8,
        SO_RCVTIMEO | SO_SNDTIMEO => 16,
        _ => 4,
    };
    let count = size.min(room as usize);
    if count > 0 {
        if !user_range_ok(value, count, true) {
            return -EFAULT;
        }
        copy_to_user(value, &answer[..count]);
    }
    copy_to_user(len_ptr, &(count as u32).to_le_bytes());
    0
}

/// setsockopt(fd, level, name, value, len).
pub fn setsockopt(fd: u64, level: u64, name: u64, value: u64, len: u64) -> i64 {
    if let Some(result) = crate::net::inet::setsockopt(fd, level, name, value, len) {
        return result;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    if level as i32 != SOL_SOCKET as i32 {
        return -EOPNOTSUPP;
    }
    let name = name as u32 as u64;
    let len = len as i32;
    if len < 0 {
        return -EINVAL;
    }
    // Times and lingering take structs; everything else an int.
    if matches!(name, SO_RCVTIMEO | SO_SNDTIMEO | SO_LINGER) {
        return if user_range_ok(value, len as usize, false) { 0 } else { -EFAULT };
    }
    if (len as usize) < 4 {
        return -EINVAL;
    }
    if !user_range_ok(value, 4, false) {
        return -EFAULT;
    }
    let mut raw = [0u8; 4];
    copy_from_user(value, &mut raw);
    let int = i32::from_le_bytes(raw);
    let result = with_state(&held, |state| {
        match name {
            SO_SNDBUF => state.sndbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(SNDBUF_MIN),
            SO_RCVBUF => state.rcvbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(RCVBUF_MIN),
            SO_PASSCRED => state.pass_cred = int != 0,
            other => match kept_option(other) {
                Some(slot) => state.options[slot] = int as u64,
                None => return Err(ENOPROTOOPT),
            },
        }
        state.events.output += 1;
        Ok(())
    });
    with_kernel_page_table(|| scheduler::wake(held.core().channel()));
    match result {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

// ------------------------------------------------------------------
// poll, and the rest of what `file` asks.
// ------------------------------------------------------------------

/// For poll and epoll, as Linux's `unix_poll` and `unix_dgram_poll`.
pub fn poll_status(core: &Core) -> PollStatus {
    let state = core.state.lock();
    let mut status = PollStatus { events: state.events, ..PollStatus::default() };
    status.error = state.error != 0;
    if state.shutdown == SHUTDOWN_MASK {
        status.hung_up = true;
    }
    if state.shutdown & RCV_SHUTDOWN != 0 {
        status.read_hung_up = true;
        status.readable = true;
    }
    match &state.conn {
        Conn::Listening { pending, .. } => status.readable |= !pending.is_empty(),
        Conn::None if core.kind.connection_based() => status.hung_up = true,
        _ => {}
    }
    status.readable |= !state.queue.is_empty();
    let listening = matches!(state.conn, Conn::Listening { .. });
    status.writable = !listening && state.in_flight * 4 <= state.sndbuf;
    // A datagram socket connected to one that's full and not connected
    // back can't send.
    let peer = match &state.conn {
        Conn::Connected { peer, .. } if core.kind == Kind::Dgram => Some(peer.clone()),
        _ => None,
    };
    drop(state);
    if let Some(peer) = peer.and_then(|peer| peer.upgrade()) {
        let full = {
            let other = peer.state.lock();
            let ours = matches!(&other.conn, Conn::Connected { peer: p, .. } if core::ptr::eq(p.as_ptr(), core));
            !ours && other.queue.len() > MAX_DGRAM_QLEN
        };
        if full {
            status.writable = false;
        }
    }
    status
}

/// What a wait on the socket sleeps on: its own channel, and the room in
/// the one it's connected to.
pub fn channels(core: &Core, push: &mut dyn FnMut(Channel)) {
    push(core.channel());
    if let Conn::Connected { peer, .. } = &core.state.lock().conn {
        push(peer.as_ptr() as Channel + 1);
    }
}

/// FIONREAD: on a stream or seqpacket socket everything waiting; on a
/// datagram socket the size of the next message.
pub fn bytes_ready(core: &Core) -> usize {
    let state = core.state.lock();
    match core.kind {
        Kind::Dgram => state.queue.front().map_or(0, |packet| packet.data.len()),
        _ => state.queue.iter().map(Packet::remaining).sum(),
    }
}

// ------------------------------------------------------------------
// Buffers in the program's memory.
// ------------------------------------------------------------------

/// Where a send's bytes come from or a receive's go: one buffer, or an
/// array of iovecs in the program's memory.
#[derive(Clone, Copy)]
pub(crate) enum Buffers {
    Single(u64, usize),
    Vector { ptr: u64, count: usize },
}

impl Buffers {
    /// The `index`th piece: (address, length).
    fn piece(&self, index: usize) -> (u64, usize) {
        match *self {
            Buffers::Single(ptr, len) => (ptr, len),
            Buffers::Vector { ptr, .. } => {
                let mut raw = [0u8; 16];
                copy_from_user(ptr + index as u64 * 16, &mut raw);
                (u64::from_le_bytes(raw[0..8].try_into().unwrap()), u64::from_le_bytes(raw[8..16].try_into().unwrap()) as usize)
            }
        }
    }

    fn pieces(&self) -> usize {
        match *self {
            Buffers::Single(..) => 1,
            Buffers::Vector { count, .. } => count,
        }
    }

    /// Check the iovec array and add up the lengths: EFAULT for an array
    /// that isn't there, EINVAL for a length that's negative as a
    /// `ssize_t` or a total past it.
    pub(crate) fn total(&self) -> Result<usize, i64> {
        if let Buffers::Vector { ptr, count } = *self {
            if count > 0 && !user_range_ok(ptr, count * 16, false) {
                return Err(EFAULT);
            }
        }
        let mut total: u64 = 0;
        for i in 0..self.pieces() {
            let (_, len) = self.piece(i);
            if (len as i64) < 0 {
                return Err(EINVAL);
            }
            total = total.checked_add(len as u64).filter(|&t| t <= i64::MAX as u64).ok_or(EINVAL)?;
        }
        Ok(total as usize)
    }

    /// Visit the byte ranges [start, start + len) covers, piece by piece.
    fn ranges(&self, start: usize, len: usize, mut visit: impl FnMut(u64, usize, usize) -> Result<(), i64>) -> Result<(), i64> {
        let (mut skip, mut left, mut done) = (start, len, 0);
        for i in 0..self.pieces() {
            if left == 0 {
                break;
            }
            let (base, piece_len) = self.piece(i);
            if skip >= piece_len {
                skip -= piece_len;
                continue;
            }
            let n = (piece_len - skip).min(left);
            visit(base + skip as u64, n, done)?;
            done += n;
            left -= n;
            skip = 0;
        }
        Ok(())
    }

    /// Bytes [start, start + len) of what the program gave, into a new
    /// heap buffer. EFAULT if any of it isn't readable.
    pub(crate) fn gather(&self, start: usize, len: usize) -> Result<Vec<u8>, i64> {
        let mut out = with_kernel_page_table(|| Vec::with_capacity(len));
        let result = self.ranges(start, len, |base, n, _| {
            let mut stage = [0u8; 512];
            let mut at = 0;
            while at < n {
                let k = (n - at).min(stage.len());
                if !user_range_ok(base + at as u64, k, false) {
                    return Err(EFAULT);
                }
                copy_from_user(base + at as u64, &mut stage[..k]);
                with_kernel_page_table(|| out.extend_from_slice(&stage[..k]));
                at += k;
            }
            Ok(())
        });
        match result {
            Ok(()) => Ok(out),
            Err(errno) => {
                with_kernel_page_table(|| drop(out));
                Err(errno)
            }
        }
    }

    /// Whether the first `len` bytes from `start` can be written.
    pub(crate) fn writable(&self, start: usize, len: usize) -> bool {
        self.ranges(start, len, |base, n, _| if user_range_ok(base, n, true) { Ok(()) } else { Err(EFAULT) }).is_ok()
    }

    /// Copy `data` (on the heap) to the program, from byte `start` on.
    pub(crate) fn scatter(&self, start: usize, data: &Vec<u8>) {
        let len = with_kernel_page_table(|| data.len());
        let _ = self.ranges(start, len, |base, n, done| {
            let mut stage = [0u8; 512];
            let mut at = 0;
            while at < n {
                let k = (n - at).min(stage.len());
                with_kernel_page_table(|| stage[..k].copy_from_slice(&data[done + at..done + at + k]));
                if !user_range_ok(base + at as u64, k, true) {
                    return Err(EFAULT);
                }
                copy_to_user(base + at as u64, &stage[..k]);
                at += k;
            }
            Ok(())
        });
    }
}

// ------------------------------------------------------------------
// Sending.
// ------------------------------------------------------------------

/// What a sendmsg's control data carries.
#[derive(Default)]
struct Control {
    fds: Vec<Handle>,
    cred: Option<Cred>,
}

/// Parse sendmsg's control data (`len` bytes at `ptr`), as Linux's
/// `__scm_send`: SCM_RIGHTS (at most 253 descriptors, EBADF for one that
/// isn't open) and SCM_CREDENTIALS at SOL_SOCKET; EINVAL for any other
/// type there, or a malformed header. Other levels are skipped. Runs
/// under the kernel's page table; `raw` has the bytes.
fn parse_control(raw: &[u8]) -> Result<Control, i64> {
    let mut control = Control::default();
    let mut at = 0;
    while raw.len() - at >= 16 {
        let len = u64::from_le_bytes(raw[at..at + 8].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(raw[at + 8..at + 12].try_into().unwrap());
        let kind = i32::from_le_bytes(raw[at + 12..at + 16].try_into().unwrap());
        if len < 16 || len > raw.len() - at {
            return Err(EINVAL);
        }
        if level == SOL_SOCKET as i32 {
            let data = &raw[at + 16..at + len];
            match kind {
                SCM_RIGHTS => {
                    let count = data.len() / 4;
                    if control.fds.len() + count > SCM_MAX_FD {
                        return Err(EINVAL);
                    }
                    for i in 0..count {
                        let fd = i32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().unwrap());
                        let handle = (fd >= 0).then(|| scheduler::fd_get(fd as u64)).flatten().ok_or(EBADF)?;
                        control.fds.push(handle);
                    }
                }
                SCM_CREDENTIALS => {
                    if data.len() != 12 {
                        return Err(EINVAL);
                    }
                    let given = Cred {
                        pid: i32::from_le_bytes(data[0..4].try_into().unwrap()),
                        uid: u32::from_le_bytes(data[4..8].try_into().unwrap()),
                        gid: u32::from_le_bytes(data[8..12].try_into().unwrap()),
                    };
                    // One's own, or whatever root says (`scm_check_creds`).
                    let who = cred::current();
                    let has = |ids: cred::Ids, id: u32| [ids.real, ids.effective, ids.saved].contains(&id);
                    if (given.pid as u64 != scheduler::current_tgid() && !who.capable(cred::CAP_SYS_ADMIN))
                        || (!has(who.user, given.uid) && !who.capable(cred::CAP_SETUID))
                        || (!has(who.group, given.gid) && !who.capable(cred::CAP_SETGID))
                    {
                        return Err(EPERM);
                    }
                    control.cred = Some(given);
                }
                _ => return Err(EINVAL),
            }
        }
        at += (len + 7) & !7;
        if at > raw.len() {
            break;
        }
    }
    Ok(control)
}

/// Send what `buffers` holds on socket `fd`, to `dest` if given, with
/// `control` attached. As Linux's `unix_stream_sendmsg` and
/// `unix_dgram_sendmsg`.
fn send(fd: u64, buffers: Buffers, flags: u64, dest: Option<Name>, control: Control) -> i64 {
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => {
            with_kernel_page_table(|| drop((dest, control)));
            return -errno;
        }
    };
    let nonblocking = flags & MSG_DONTWAIT != 0 || nonblocking(fd);
    let result = match held.kind {
        Kind::Stream => send_stream(&held, buffers, flags, dest, control, nonblocking),
        kind => send_message(&held, kind, buffers, flags, dest, control, nonblocking),
    };
    match result {
        Ok(sent) => sent as i64,
        Err(EPIPE) => {
            if flags & MSG_NOSIGNAL == 0 {
                raise_sigpipe();
            }
            -EPIPE
        }
        Err(errno) => -errno,
    }
}

/// Drop `value` under the kernel's page table.
fn discard<T>(value: T) {
    with_kernel_page_table(|| drop(value));
}

fn send_stream(held: &Held, buffers: Buffers, flags: u64, dest: Option<Name>, control: Control, nonblocking: bool) -> Result<usize, i64> {
    let total = match buffers.total() {
        Ok(total) => total,
        Err(errno) => {
            discard((dest, control));
            return Err(errno);
        }
    };
    let checked = with_state(held, |state| {
        if flags & MSG_OOB != 0 {
            return Err(EOPNOTSUPP);
        }
        let connected = matches!(state.conn, Conn::Connected { .. });
        if dest.is_some() {
            return Err(if connected { EISCONN } else { EOPNOTSUPP });
        }
        if !connected {
            return Err(ENOTCONN);
        }
        if state.shutdown & SEND_SHUTDOWN != 0 {
            return Err(EPIPE);
        }
        Ok(())
    });
    discard(dest);
    if let Err(errno) = checked {
        discard(control);
        return Err(errno);
    }
    let mut control = Some(control);
    let mut sent = 0;
    let channels = with_kernel_page_table(|| [held.core().channel()]);
    while sent < total {
        // Room in the send buffer.
        let room = blocking(&channels, nonblocking, || {
            with_state(held, |state| {
                if state.shutdown & SEND_SHUTDOWN != 0 {
                    return Some(Err(EPIPE));
                }
                if state.error != 0 {
                    return Some(Err(core::mem::take(&mut state.error)));
                }
                (state.in_flight < state.sndbuf).then_some(Ok(state.sndbuf))
            })
        });
        let sndbuf = match room {
            Ok(sndbuf) => sndbuf,
            Err(errno) => {
                discard(control);
                return if sent > 0 { Ok(sent) } else { Err(errno) };
            }
        };
        let size = (total - sent).min((sndbuf / 2).saturating_sub(64).max(1));
        let data = match buffers.gather(sent, size) {
            Ok(data) => data,
            Err(errno) => {
                discard(control);
                return if sent > 0 { Ok(sent) } else { Err(errno) };
            }
        };
        let attached = control.take().unwrap_or_default();
        let pushed = with_kernel_page_table(|| push(held.core(), None, data, attached, true));
        if let Err(errno) = pushed {
            return if sent > 0 { Ok(sent) } else { Err(errno) };
        }
        sent += size;
    }
    discard(control);
    Ok(sent)
}

/// Put `data` in the receive queue of `to` (the peer, if `None`), from
/// `from`. For a stream (`stream`), EPIPE if the peer is gone or has
/// shut its reading. Charges the bytes to `from`'s send buffer.
fn push(from: &Arc<Core>, to: Option<&Arc<Core>>, data: Vec<u8>, control: Control, stream: bool) -> Result<(), i64> {
    let (peer, from_name) = {
        let mut state = from.state.lock();
        let peer = match (to, &state.conn) {
            (Some(to), _) => Some(to.clone()),
            (None, Conn::Connected { peer, .. }) => peer.upgrade(),
            (None, _) => None,
        };
        state.in_flight += data.len();
        (peer, if stream { None } else { state.name.clone() })
    };
    let len = data.len();
    let Some(peer) = peer else {
        release_quiet(from, len);
        drop((data, control, from_name));
        return Err(EPIPE);
    };
    let packet = Packet {
        data,
        offset: 0,
        fds: control.fds,
        // Without one given, it's the real ids, as `maybe_add_creds`.
        cred: control.cred.unwrap_or_else(|| {
            let who = cred::current();
            Cred { uid: who.user.real, gid: who.group.real, ..Cred::current() }
        }),
        from: Arc::downgrade(from),
        from_name,
    };
    let refused = {
        let mut state = peer.state.lock();
        if state.shutdown & RCV_SHUTDOWN != 0 {
            Some(packet)
        } else {
            state.queue.push_back(packet);
            state.events.input += 1;
            None
        }
    };
    if let Some(packet) = refused {
        release_quiet(from, len);
        drop(packet);
        drop(peer);
        return Err(EPIPE);
    }
    scheduler::wake(peer.channel());
    drop(peer);
    Ok(())
}

/// Take back `len` bytes charged to `core` that never went out.
fn release_quiet(core: &Arc<Core>, len: usize) {
    let mut state = core.state.lock();
    state.in_flight = state.in_flight.saturating_sub(len);
}

#[allow(clippy::too_many_arguments)]
fn send_message(held: &Held, kind: Kind, buffers: Buffers, flags: u64, dest: Option<Name>, control: Control, nonblocking: bool) -> Result<usize, i64> {
    let total = match buffers.total() {
        Ok(total) => total,
        Err(errno) => {
            discard((dest, control));
            return Err(errno);
        }
    };
    // A seqpacket socket sends only to its peer, whatever address it's
    // given.
    let dest = if kind == Kind::SeqPacket {
        discard(dest);
        None
    } else {
        dest
    };
    let target = with_kernel_page_table(|| -> Result<Arc<Core>, i64> {
        if flags & MSG_OOB != 0 {
            return Err(EOPNOTSUPP);
        }
        let core = held.core();
        let mut state = core.state.lock();
        if kind == Kind::SeqPacket && !matches!(state.conn, Conn::Connected { .. }) {
            return Err(ENOTCONN);
        }
        if total > state.sndbuf.saturating_sub(32) {
            return Err(EMSGSIZE);
        }
        if state.shutdown & SEND_SHUTDOWN != 0 {
            return Err(EPIPE);
        }
        match &dest {
            Some(name) => {
                drop(state);
                find(name, Kind::Dgram)
            }
            None => match &state.conn {
                Conn::Connected { peer, .. } => match peer.upgrade() {
                    Some(peer) => Ok(peer),
                    None if kind == Kind::SeqPacket => Err(EPIPE),
                    // The one it was connected to is gone: refused, and
                    // no longer connected.
                    None => {
                        state.conn = Conn::None;
                        Err(ECONNREFUSED)
                    }
                },
                _ => Err(ENOTCONN),
            },
        }
    });
    discard(dest);
    let target = match target {
        Ok(target) => Held::new(target),
        Err(errno) => {
            discard(control);
            return Err(errno);
        }
    };
    let data = match buffers.gather(0, total) {
        Ok(data) => data,
        Err(errno) => {
            discard(control);
            return Err(errno);
        }
    };
    let channels = with_kernel_page_table(|| [held.core().channel(), target.core().room_channel(), target.core().channel()]);
    let mut parcel = Some((data, control));
    let result = blocking(&channels, nonblocking, || {
        with_kernel_page_table(|| {
            let me = held.core();
            let to = target.core();
            if Arc::strong_count(to) == 1 {
                // Only this call holds it: its last descriptor closed.
                return Some(Err(if kind == Kind::SeqPacket { EPIPE } else { ECONNREFUSED }));
            }
            {
                let state = to.state.lock();
                if state.shutdown & RCV_SHUTDOWN != 0 {
                    return Some(Err(EPIPE));
                }
                let peer_of_target = match &state.conn {
                    Conn::Connected { peer, .. } => Some(peer.as_ptr()),
                    _ => None,
                };
                let ours = peer_of_target.is_some_and(|p| core::ptr::eq(p, Arc::as_ptr(me)));
                if peer_of_target.is_some() && !ours && kind == Kind::Dgram {
                    return Some(Err(EPERM));
                }
                if !ours && state.queue.len() > MAX_DGRAM_QLEN {
                    return None;
                }
            }
            {
                let state = me.state.lock();
                if state.in_flight >= state.sndbuf {
                    return None;
                }
            }
            let (data, control) = parcel.take().unwrap();
            Some(push(me, Some(to), data, control, false).map(|_| total))
        })
    });
    discard(parcel);
    result
}

// ------------------------------------------------------------------
// Receiving.
// ------------------------------------------------------------------

/// What a receive got besides the bytes.
struct Received {
    count: usize,
    flags: u32,
    from: Option<Name>,
    fds: Vec<Handle>,
    cred: Option<Cred>,
}

/// Receive into `buffers` from socket `fd`. As Linux's
/// `unix_stream_read_generic` and `__unix_dgram_recvmsg`.
fn receive(held: &Held, fd: u64, buffers: Buffers, flags: u64) -> Result<Received, i64> {
    let total = buffers.total()?;
    let nonblocking = flags & MSG_DONTWAIT != 0 || nonblocking(fd);
    match held.kind {
        Kind::Stream => receive_stream(held, buffers, total, flags, nonblocking),
        kind => receive_message(held, kind, buffers, total, flags, nonblocking),
    }
}

fn receive_stream(held: &Held, buffers: Buffers, total: usize, flags: u64, nonblocking: bool) -> Result<Received, i64> {
    if flags & MSG_OOB != 0 {
        return Err(EINVAL);
    }
    let pass_cred = with_state(held, |state| match state.conn {
        Conn::Connected { .. } => Ok(state.pass_cred),
        _ => Err(EINVAL),
    })?;
    let peek = flags & MSG_PEEK != 0;
    // Wait until this much has been read (Linux's sock_rcvlowat).
    let target = if flags & MSG_WAITALL != 0 { total } else { total.min(1) }.max(1);
    let mut received = Received { count: 0, flags: 0, from: None, fds: Vec::new(), cred: None };
    let channels = with_kernel_page_table(|| [held.core().channel()]);
    loop {
        // Something to read, or the end: `None` to stop.
        let available = blocking(&channels, nonblocking, || {
            with_state(held, |state| {
                let ready: usize = state.queue.iter().map(Packet::remaining).sum();
                if ready > 0 {
                    return Some(Ok(Some(ready)));
                }
                if received.count >= target {
                    return Some(Ok(None));
                }
                if state.error != 0 {
                    return Some(Err(core::mem::take(&mut state.error)));
                }
                if state.shutdown & RCV_SHUTDOWN != 0 {
                    return Some(Ok(None));
                }
                None
            })
        });
        let available = match available {
            Ok(Some(available)) => available,
            Ok(None) => break,
            // What was read before a signal, an error or EAGAIN counts.
            Err(_) if received.count > 0 => break,
            Err(errno) => return Err(errno),
        };
        let want = available.min(total - received.count);
        if !buffers.writable(received.count, want) {
            if received.count > 0 {
                break;
            }
            return Err(EFAULT);
        }
        // Take up to `want` bytes, stopping after a piece that carries
        // descriptors, or before one with other credentials.
        let mut released: Vec<(Weak<Core>, usize)> = Vec::new();
        let mut dropped: Vec<Packet> = Vec::new();
        let mut data = with_kernel_page_table(|| Vec::with_capacity(want));
        let got_fds = with_state(held, |state| {
            let mut taken = 0;
            let mut got_fds = false;
            let mut index = 0;
            while taken < want && index < state.queue.len() {
                let packet = &mut state.queue[index];
                if pass_cred {
                    match received.cred {
                        Some(cred) if cred != packet.cred => break,
                        None => received.cred = Some(packet.cred),
                        _ => {}
                    }
                }
                let n = packet.remaining().min(want - taken);
                data.extend_from_slice(&packet.data[packet.offset..packet.offset + n]);
                taken += n;
                if !packet.fds.is_empty() {
                    if peek {
                        received.fds.extend(packet.fds.iter().cloned());
                    } else {
                        received.fds.append(&mut packet.fds);
                    }
                    got_fds = true;
                }
                if peek {
                    index += 1;
                } else {
                    packet.offset += n;
                    if packet.remaining() > 0 {
                        break;
                    }
                    let packet = state.queue.pop_front().unwrap();
                    released.push((packet.from.clone(), packet.data.len()));
                    dropped.push(packet);
                }
                if got_fds {
                    break;
                }
            }
            got_fds
        });
        with_kernel_page_table(|| {
            drop(dropped);
            for (from, len) in released.drain(..) {
                release(&from, len);
            }
            drop(released);
        });
        buffers.scatter(received.count, &data);
        received.count += with_kernel_page_table(|| data.len());
        discard(data);
        if got_fds || peek || received.count >= total {
            break;
        }
    }
    Ok(received)
}

fn receive_message(held: &Held, kind: Kind, buffers: Buffers, total: usize, flags: u64, nonblocking: bool) -> Result<Received, i64> {
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    if kind == Kind::SeqPacket && !with_state(held, |state| matches!(state.conn, Conn::Connected { .. })) {
        return Err(ENOTCONN);
    }
    let peek = flags & MSG_PEEK != 0;
    let channels = with_kernel_page_table(|| [held.core().channel()]);
    // Wait for a message; how much of it will be copied.
    let size = blocking(&channels, nonblocking, || {
        with_state(held, |state| {
            if let Some(packet) = state.queue.front() {
                return Some(Ok(Some(packet.data.len())));
            }
            if state.error != 0 {
                return Some(Err(core::mem::take(&mut state.error)));
            }
            if state.shutdown & RCV_SHUTDOWN != 0 {
                return Some(Ok(None));
            }
            None
        })
    });
    let size = match size {
        Ok(Some(size)) => size,
        Ok(None) => return Ok(Received { count: 0, flags: 0, from: None, fds: Vec::new(), cred: None }),
        Err(errno) => return Err(errno),
    };
    if !buffers.writable(0, size.min(total)) {
        return Err(EFAULT);
    }
    let mut data = with_kernel_page_table(|| Vec::with_capacity(size.min(total)));
    let mut received = Received { count: 0, flags: 0, from: None, fds: Vec::new(), cred: None };
    let mut released = None;
    let taken = with_state(held, |state| {
        let packet = state.queue.front_mut()?;
        let n = packet.data.len().min(total);
        data.extend_from_slice(&packet.data[..n]);
        received.from = packet.from_name.clone();
        received.cred = Some(packet.cred);
        let len = packet.data.len();
        if peek {
            received.fds = packet.fds.clone();
            return Some((n, len, None));
        }
        let packet = state.queue.pop_front().unwrap();
        released = Some((packet.from.clone(), len));
        Some((n, len, Some(packet)))
    });
    let (n, len, packet) = match taken {
        Some(taken) => taken,
        None => {
            discard(data);
            return Ok(received);
        }
    };
    with_kernel_page_table(|| {
        if let Some(mut packet) = packet {
            received.fds = core::mem::take(&mut packet.fds);
            drop(packet);
        }
        if let Some((from, len)) = released.take() {
            release(&from, len);
        }
        // Room in its queue for a waiting sender.
        scheduler::wake(held.core().room_channel());
    });
    buffers.scatter(0, &data);
    discard(data);
    received.count = n;
    if len > total {
        received.flags |= MSG_TRUNC as u32;
        if flags & MSG_TRUNC != 0 {
            received.count = len;
        }
    }
    if !with_state(held, |state| state.pass_cred) {
        received.cred = None;
    }
    Ok(received)
}

/// Install received descriptors and write the control messages for them
/// (and the credentials) into `room` bytes at `ptr`, as Linux's
/// `scm_recv`: as many descriptors as fit, MSG_CTRUNC if any didn't (they
/// are closed). Returns how many bytes of control data were written.
fn deliver_control(ptr: u64, room: usize, received: &mut Received, cloexec: bool) -> usize {
    let mut out = [0u8; 16 + 16 + SCM_MAX_FD * 4 + 8];
    let mut used = 0;
    if let Some(cred) = received.cred {
        if room >= used + 16 + 12 {
            out[0..8].copy_from_slice(&28u64.to_le_bytes());
            out[8..12].copy_from_slice(&(SOL_SOCKET as i32).to_le_bytes());
            out[12..16].copy_from_slice(&SCM_CREDENTIALS.to_le_bytes());
            out[16..28].copy_from_slice(&cred.bytes());
            used = 32.min(room);
        } else {
            received.flags |= MSG_CTRUNC;
        }
    }
    let count = with_kernel_page_table(|| received.fds.len());
    if count > 0 {
        let fit = if room > used + 16 { (room - used - 16) / 4 } else { 0 };
        let mut installed = 0;
        let start = used;
        with_kernel_page_table(|| {
            let fds = core::mem::take(&mut received.fds);
            for handle in fds {
                // What doesn't fit, or finds no free descriptor, is closed.
                if installed < fit {
                    if let Some(fd) = scheduler::fd_install(handle, cloexec, 0) {
                        out[start + 16 + installed * 4..start + 20 + installed * 4].copy_from_slice(&(fd as i32).to_le_bytes());
                        installed += 1;
                        continue;
                    }
                } else {
                    drop(handle);
                }
                received.flags |= MSG_CTRUNC;
            }
        });
        if installed > 0 {
            let len = 16 + installed * 4;
            out[start..start + 8].copy_from_slice(&(len as u64).to_le_bytes());
            out[start + 8..start + 12].copy_from_slice(&(SOL_SOCKET as i32).to_le_bytes());
            out[start + 12..start + 16].copy_from_slice(&SCM_RIGHTS.to_le_bytes());
            used = (start + ((len + 7) & !7)).min(room);
        }
    }
    if used > 0 && user_range_ok(ptr, used, true) {
        copy_to_user(ptr, &out[..used]);
    }
    used
}

// ------------------------------------------------------------------
// The send and receive syscalls.
// ------------------------------------------------------------------

/// sendto(fd, buf, len, flags, addr, addrlen); send is sendto with no
/// address.
pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> i64 {
    if let Some(result) = crate::net::inet::sendto(fd, buf, len, flags, addr, addr_len) {
        return result;
    }
    let dest = if addr != 0 && addr_len != 0 {
        match read_address(addr, addr_len).and_then(named) {
            Ok(name) => Some(name),
            Err(errno) => return -errno,
        }
    } else {
        None
    };
    send(fd, Buffers::Single(buf, len as usize), flags as u32 as u64, dest, Control::default())
}

/// recvfrom(fd, buf, len, flags, addr, addrlen); recv is recvfrom with no
/// address.
pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, len_ptr: u64) -> i64 {
    if let Some(result) = crate::net::inet::recvfrom(fd, buf, len, flags, addr, len_ptr) {
        return result;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let received = receive(&held, fd, Buffers::Single(buf, len as usize), flags as u32 as u64);
    finish_receive(received, addr, len_ptr, |_| {})
}

/// Hand a receive's result back: the sender's address (`recvfrom`), and
/// `extra` for the rest (`recvmsg`'s control data and flags).
fn finish_receive(received: Result<Received, i64>, addr: u64, len_ptr: u64, extra: impl FnOnce(&mut Received)) -> i64 {
    let mut received = match received {
        Ok(received) => received,
        Err(errno) => return -errno,
    };
    let mut raw = [0u8; ADDRESS_MAX + 1];
    let name_len = with_kernel_page_table(|| match received.from.take() {
        Some(name) => {
            let address = name.address();
            raw[..address.len()].copy_from_slice(&address);
            address.len()
        }
        None => 0,
    });
    extra(&mut received);
    let count = received.count;
    discard(received);
    if addr != 0 {
        if let Err(errno) = write_address(addr, len_ptr, &raw[..name_len]) {
            return -errno;
        }
    }
    count as i64
}

/// A `struct msghdr` read from the program.
pub(crate) struct MessageHeader {
    pub(crate) name: u64,
    pub(crate) name_len: u64,
    pub(crate) buffers: Buffers,
    control: u64,
    control_len: usize,
}

pub(crate) fn read_header(ptr: u64) -> Result<MessageHeader, i64> {
    if !user_range_ok(ptr, 56, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 56];
    copy_from_user(ptr, &mut raw);
    let word = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
    let iov_count = word(24);
    if iov_count > IOV_MAX {
        return Err(EMSGSIZE);
    }
    let name_len = u32::from_le_bytes(raw[8..12].try_into().unwrap()) as i32;
    if name_len < 0 {
        return Err(EINVAL);
    }
    let control_len = word(40);
    if control_len > i32::MAX as u64 {
        return Err(ENOBUFS);
    }
    Ok(MessageHeader {
        name: word(0),
        name_len: (name_len as u64).min(128),
        buffers: Buffers::Vector { ptr: word(16), count: iov_count as usize },
        control: word(32),
        control_len: control_len as usize,
    })
}

/// sendmsg(fd, msg, flags).
pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> i64 {
    if let Some(result) = crate::net::inet::sendmsg(fd, msg, flags) {
        return result;
    }
    let header = match read_header(msg) {
        Ok(header) => header,
        Err(errno) => return -errno,
    };
    if let Err(errno) = held(fd) {
        return -errno;
    }
    let dest = if header.name != 0 && header.name_len != 0 {
        match read_address(header.name, header.name_len).and_then(named) {
            Ok(name) => Some(name),
            Err(errno) => return -errno,
        }
    } else {
        None
    };
    let control = if header.control_len >= 16 {
        if header.control_len > CONTROL_MAX {
            discard(dest);
            return -ENOBUFS;
        }
        if !user_range_ok(header.control, header.control_len, false) {
            discard(dest);
            return -EFAULT;
        }
        let mut raw = with_kernel_page_table(|| alloc::vec![0u8; header.control_len]);
        let mut stage = [0u8; 512];
        let mut at = 0;
        while at < header.control_len {
            let k = (header.control_len - at).min(stage.len());
            copy_from_user(header.control + at as u64, &mut stage[..k]);
            with_kernel_page_table(|| raw[at..at + k].copy_from_slice(&stage[..k]));
            at += k;
        }
        let parsed = with_kernel_page_table(|| {
            let parsed = parse_control(&raw);
            drop(raw);
            parsed
        });
        match parsed {
            Ok(control) => control,
            Err(errno) => {
                discard(dest);
                return -errno;
            }
        }
    } else {
        Control::default()
    };
    send(fd, header.buffers, flags as u32 as u64, dest, control)
}

/// recvmsg(fd, msg, flags).
pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> i64 {
    if let Some(result) = crate::net::inet::recvmsg(fd, msg, flags) {
        return result;
    }
    let flags = flags as u32 as u64;
    let header = match read_header(msg) {
        Ok(header) => header,
        Err(errno) => return -errno,
    };
    if !user_range_ok(msg, 56, true) {
        return -EFAULT;
    }
    let held = match held(fd) {
        Ok(held) => held,
        Err(errno) => return -errno,
    };
    let received = receive(&held, fd, header.buffers, flags);
    let mut out_flags = 0u32;
    let mut control_used = 0usize;
    let mut name_len = 0usize;
    let mut name_raw = [0u8; ADDRESS_MAX + 1];
    let received = received.map(|mut received| {
        name_len = with_kernel_page_table(|| match received.from.take() {
            Some(name) => {
                let address = name.address();
                name_raw[..address.len()].copy_from_slice(&address);
                address.len()
            }
            None => 0,
        });
        received
    });
    let result = finish_receive(received, 0, 0, |received| {
        let cloexec = flags & MSG_CMSG_CLOEXEC != 0;
        control_used = if header.control != 0 || with_kernel_page_table(|| !received.fds.is_empty()) || received.cred.is_some() {
            deliver_control(header.control, if header.control == 0 { 0 } else { header.control_len }, received, cloexec)
        } else {
            0
        };
        out_flags = received.flags;
    });
    if result < 0 {
        return result;
    }
    // The name (as much as fits), and the lengths and flags in the header.
    let mut name_out = 0u32;
    if header.name != 0 {
        let count = name_len.min(header.name_len as usize);
        if count > 0 && user_range_ok(header.name, count, true) {
            copy_to_user(header.name, &name_raw[..count]);
        }
        name_out = name_len as u32;
    }
    copy_to_user(msg + 8, &name_out.to_le_bytes());
    copy_to_user(msg + 40, &(control_used as u64).to_le_bytes());
    copy_to_user(msg + 48, &out_flags.to_le_bytes());
    result
}

/// read/write/readv/writev on a socket: recv and send with no flags.
/// `None` if `fd` isn't a socket.
pub fn read(fd: u64, buf: u64, count: u64) -> Option<i64> {
    if let Some(result) = crate::net::inet::read(fd, buf, count) {
        return Some(result);
    }
    with_kernel_page_table(|| file::socket_of(fd).ok()).map(|core| {
        let held = Held::new(core);
        let received = receive(&held, fd, Buffers::Single(buf, count as usize), 0);
        finish_receive(received, 0, 0, |_| {})
    })
}

pub fn write(fd: u64, buf: u64, count: u64) -> Option<i64> {
    if let Some(result) = crate::net::inet::write(fd, buf, count) {
        return Some(result);
    }
    let is_socket = with_kernel_page_table(|| file::socket_of(fd).map(drop).is_ok());
    is_socket.then(|| send(fd, Buffers::Single(buf, count as usize), 0, None, Control::default()))
}

pub fn readv(fd: u64, iov: u64, count: u64) -> Option<i64> {
    if let Some(result) = crate::net::inet::readv(fd, iov, count) {
        return Some(result);
    }
    let core = with_kernel_page_table(|| file::socket_of(fd).ok())?;
    let held = Held::new(core);
    if count > IOV_MAX {
        return Some(-EINVAL);
    }
    let received = receive(&held, fd, Buffers::Vector { ptr: iov, count: count as usize }, 0);
    Some(finish_receive(received, 0, 0, |_| {}))
}

pub fn writev(fd: u64, iov: u64, count: u64) -> Option<i64> {
    if let Some(result) = crate::net::inet::writev(fd, iov, count) {
        return Some(result);
    }
    let is_socket = with_kernel_page_table(|| file::socket_of(fd).map(drop).is_ok());
    if !is_socket {
        return None;
    }
    if count > IOV_MAX {
        return Some(-EINVAL);
    }
    Some(send(fd, Buffers::Vector { ptr: iov, count: count as usize }, 0, None, Control::default()))
}
