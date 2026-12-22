// ============================================================
// net/inet.rs
// IPv4 sockets (AF_INET), as Linux has them (net/ipv4/af_inet.c, raw.c,
// ping.c, udp.c, ip_sockglue.c, datagram.c), and packet sockets (packet.rs)
// and netlink sockets (netlink.rs), which share this code. Four kinds of
// IPv4's:
//
// - TCP sockets (SOCK_STREAM): what's particular to them is in tcp.rs.
// - UDP sockets (SOCK_DGRAM): datagrams between ports. DNS, and so every
//   program that looks names up, uses them.
// - Raw sockets (SOCK_RAW, any protocol): what's sent is the protocol's
//   own header and data, and the kernel adds the IP header (or the
//   program gives that too, with IP_HDRINCL); what's received is every
//   packet of that protocol for Velora, IP header included. BusyBox's
//   `ping` uses one.
// - Ping sockets (SOCK_DGRAM, IPPROTO_ICMP): ICMP echo requests only, with
//   the kernel picking the identifier and filling in the checksum, and
//   only the replies to them received, without the IP header. They need
//   no privilege on Linux; Velora has no other user than root anyway.
//
// The rules of socket.rs hold here too: the heap only under the kernel's
// page table, user memory only outside it, through stack buffers.
// ============================================================

use crate::cred;
use super::tcp::{self, Tcb};
use super::{iface, netlink, packet, Ip};
use crate::file::{self, EventCounts, PollStatus};
use crate::personality::linux::kernel;
use crate::scheduler::{self, with_kernel_page_table, Channel};
use crate::socket::{blocking, nonblocking, read_header, write_address, Buffers};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

const EAGAIN: i64 = 11;
const EACCES: i64 = 13;
const EFAULT: i64 = 14;
const EINTR: i64 = 4;
const ENODEV: i64 = 19;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const EPIPE: i64 = 32;
const EDOM: i64 = 33;
const EPROTO: i64 = 71;
const ENOTSOCK: i64 = 88;
const EDESTADDRREQ: i64 = 89;
const EMSGSIZE: i64 = 90;
const ENOPROTOOPT: i64 = 92;
const EPROTONOSUPPORT: i64 = 93;
const ESOCKTNOSUPPORT: i64 = 94;
const EOPNOTSUPP: i64 = 95;
const EAFNOSUPPORT: i64 = 97;
const EADDRINUSE: i64 = 98;
const EADDRNOTAVAIL: i64 = 99;
const ENETUNREACH: i64 = 101;
const ENONET: i64 = 64;
const ENOTCONN: i64 = 107;
const ECONNREFUSED: i64 = 111;
const EHOSTDOWN: i64 = 112;
const EHOSTUNREACH: i64 = 113;

pub const AF_INET: u16 = 2;
const AF_UNSPEC: u16 = 0;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_RAW: u64 = 3;
const SOCK_TYPE_MASK: u64 = 0xF;
const SOCK_MAX: u64 = 11;
const SOCK_NONBLOCK: u64 = file::O_NONBLOCK;
const SOCK_CLOEXEC: u64 = file::O_CLOEXEC;

const IPPROTO_IP: i32 = 0;
const IPPROTO_ICMP: i32 = 1;
const IPPROTO_TCP: i32 = 6;
const IPPROTO_UDP: i32 = 17;
const IPPROTO_RAW: i32 = 255;
const IPPROTO_MAX: i32 = 263;

const MSG_OOB: u64 = 0x1;
const MSG_PEEK: u64 = 0x2;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_ERRQUEUE: u64 = 0x2000;
const MSG_MORE: u64 = 0x8000;

const SOL_SOCKET: i32 = 1;
const SOL_IP: i32 = 0;
const SOL_UDP: i32 = 17;
const SOL_NETLINK: i32 = 270;
const SOL_RAW: i32 = 255;

const SO_REUSEADDR: u64 = 2;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_DONTROUTE: u64 = 5;
const SO_BROADCAST: u64 = 6;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const SO_KEEPALIVE: u64 = 9;
const SO_OOBINLINE: u64 = 10;
const SO_NO_CHECK: u64 = 11;
const SO_PRIORITY: u64 = 12;
const SO_LINGER: u64 = 13;
const SO_BINDTODEVICE: u64 = 25;
const SO_REUSEPORT: u64 = 15;
const SO_RCVLOWAT: u64 = 18;
const SO_SNDLOWAT: u64 = 19;
const SO_RCVTIMEO: u64 = 20;
const SO_SNDTIMEO: u64 = 21;
const SO_TIMESTAMP: u64 = 29;
const SO_ACCEPTCONN: u64 = 30;
const SO_PROTOCOL: u64 = 38;
const SO_DOMAIN: u64 = 39;

const IP_TOS: u64 = 1;
const IP_TTL: u64 = 2;
const IP_HDRINCL: u64 = 3;
const IP_PKTINFO: u64 = 8;
const IP_MTU_DISCOVER: u64 = 10;
const IP_RECVERR: u64 = 11;
const IP_RECVTTL: u64 = 12;
const IP_RECVTOS: u64 = 13;
const IP_MULTICAST_TTL: u64 = 33;
const IP_MULTICAST_LOOP: u64 = 34;
const ICMP_FILTER: u64 = 1;
const UDP_CORK: u64 = 1;

/// Socket options that are kept and read back, and change nothing here.
const KEPT_SOCKET: [u64; 7] = [SO_DONTROUTE, SO_KEEPALIVE, SO_OOBINLINE, SO_PRIORITY, SO_RCVLOWAT, SO_SNDLOWAT, SO_TIMESTAMP];
/// Where two that do matter to TCP are among them.
const KEPT_KEEPALIVE: usize = 1;
const KEPT_RCVLOWAT: usize = 4;
const KEPT_IP: [u64; 4] = [IP_PKTINFO, IP_RECVTTL, IP_RECVTOS, IP_MULTICAST_LOOP];

const IP_PMTUDISC_DONT: i32 = 0;
const IP_PMTUDISC_WANT: i32 = 1;

/// net.ipv4.ip_local_port_range: the ports handed out for port 0.
const PORT_FIRST: u16 = 32768;
const PORT_LAST: u16 = 60999;
const UDP_HEADER: usize = 8;
/// The most data a UDP datagram carries: 65535 less the two headers.
const UDP_MAX: usize = 65535 - 20 - UDP_HEADER;

/// net.core.rmem_default/wmem_default and their maximums, as socket.rs.
const BUFFER_DEFAULT: usize = 212_992;
const BUFFER_MAX: usize = 212_992;
const SNDBUF_MIN: usize = 4608;
const RCVBUF_MIN: usize = 2304;
/// What a queued packet costs besides its bytes (roughly an sk_buff's).
const PACKET_OVERHEAD: usize = 256;

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = 3;

const ICMP_ECHO: u8 = 8;
const ICMP_EXT_ECHO: u8 = 42;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Raw,
    Ping,
    Udp,
    Tcp,
    /// AF_PACKET: see packet.rs.
    Packet,
    /// AF_NETLINK: see netlink.rs.
    Netlink,
}

/// One packet waiting in a socket's queue
/// (for UDP, what the datagram carries, without its header), and who
/// it's from.
pub(super) struct Datagram {
    pub(super) data: Vec<u8>,
    from: Name,
}

/// An address as programs have it: a sockaddr_in, a sockaddr_ll or a
/// sockaddr_nl.
#[derive(Clone, Copy)]
pub(super) struct Name {
    pub(super) raw: [u8; 20],
    pub(super) len: usize,
}

impl Name {
    fn inet(ip: Ip, port: u16) -> Name {
        let mut raw = [0u8; 20];
        raw[..16].copy_from_slice(&sockaddr(port, ip));
        Name { raw, len: 16 }
    }
}

/// A UDP datagram being put together by several sends (MSG_MORE,
/// UDP_CORK): where the first of them was going, and the data so far.
struct Corked {
    dst: Ip,
    port: u16,
    data: Vec<u8>,
}

pub struct State {
    pub(super) queue: VecDeque<Datagram>,
    /// What the queue holds, as it counts against SO_RCVBUF.
    pub(super) queued: usize,
    /// The address bound to (inet_rcv_saddr), and the source address to
    /// send from (inet_saddr; 0 for a broadcast or multicast bind).
    pub(super) rcv_saddr: Ip,
    pub(super) saddr: Ip,
    /// The port (inet_num): a UDP socket's, or a ping socket's
    /// identifier. 0 until bound.
    pub(super) port: u16,
    /// Whether `bind` gave the address and the port, so disconnecting
    /// keeps them (SOCK_BINDADDR_LOCK, SOCK_BINDPORT_LOCK).
    pub(super) address_locked: bool,
    pub(super) port_locked: bool,
    /// The address and port connected to, if any.
    pub(super) peer: Option<(Ip, u16)>,
    /// When it last got its port or address, for choosing between UDP
    /// sockets that match as well: the latest is first in Linux's hash
    /// chains.
    pub(super) bound_at: u64,
    corked: Option<Corked>,
    pub(super) cork: bool,
    pub(super) reuse_addr: bool,
    pub(super) reuse_port: bool,
    pub(super) no_check: bool,
    pub(super) shutdown: u8,
    pub(super) error: i64,
    pub(super) rcvbuf: usize,
    pub(super) sndbuf: usize,
    /// SO_RCVTIMEO and SO_SNDTIMEO in milliseconds (Linux's jiffies, at
    /// 1000 a second); None is no limit, 0 (from a negative one) not
    /// waiting at all.
    pub(super) receive_timeout: Option<u64>,
    pub(super) send_timeout: Option<u64>,
    pub(super) broadcast: bool,
    /// IP_TTL: -1 for the default.
    pub(super) ttl: i32,
    pub(super) multicast_ttl: i32,
    /// IP_MTU_DISCOVER: IP_PMTUDISC_DONT sends without DF.
    pub(super) pmtu_discover: i32,
    /// IP_RECVERR: report every ICMP error, connected or not.
    pub(super) receive_errors: bool,
    pub(super) tos: u8,
    pub(super) hdrincl: bool,
    /// ICMP_FILTER: ICMP types (below 32) a raw ICMP socket doesn't get.
    pub(super) filter: u32,
    pub(super) kept_socket: [i32; 7],
    pub(super) kept_ip: [i32; 4],
    pub(super) events: EventCounts,
    /// SO_BINDTODEVICE: the only interface it uses (0: any).
    pub(super) device: u32,
    /// What a packet socket is for.
    pub(super) link: packet::Link,
    /// A netlink socket's number, groups and options.
    pub(super) port_nl: netlink::Port,
    /// A TCP socket's connection.
    pub(super) tcp: Option<Box<Tcb>>,
}

pub struct Sock {
    pub(super) kind: Kind,
    /// The protocol (a raw socket's inet_num; ICMP for a ping socket).
    protocol: u16,
    pub(super) state: Mutex<State>,
}

impl Sock {
    pub(super) fn new(kind: Kind, protocol: u16) -> Sock {
        Sock {
            kind,
            protocol,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                queued: 0,
                rcv_saddr: super::ANY,
                saddr: super::ANY,
                port: 0,
                address_locked: false,
                port_locked: false,
                peer: None,
                bound_at: 0,
                corked: None,
                cork: false,
                // On for raw and ping sockets, as their
                // INET_PROTOSW_REUSE entries have it.
                reuse_addr: matches!(kind, Kind::Raw | Kind::Ping),
                reuse_port: false,
                no_check: false,
                shutdown: 0,
                error: 0,
                rcvbuf: if kind == Kind::Tcp { tcp::RCVBUF_DEFAULT } else { BUFFER_DEFAULT },
                sndbuf: if kind == Kind::Tcp { tcp::SNDBUF_DEFAULT } else { BUFFER_DEFAULT },
                receive_timeout: None,
                send_timeout: None,
                broadcast: false,
                ttl: -1,
                multicast_ttl: 1,
                pmtu_discover: IP_PMTUDISC_WANT,
                receive_errors: false,
                tos: 0,
                hdrincl: protocol as i32 == IPPROTO_RAW,
                filter: 0,
                kept_socket: [0; 7],
                kept_ip: [0, 0, 0, 1],
                events: EventCounts::default(),
                device: 0,
                link: packet::Link::default(),
                port_nl: netlink::Port::default(),
                tcp: (kind == Kind::Tcp).then(Tcb::new),
            }),
        }
    }

    pub fn is_stream(&self) -> bool {
        self.kind == Kind::Tcp
    }

    pub(super) fn channel(&self) -> Channel {
        self as *const Sock as Channel
    }
}

impl State {
    /// Whether it hears what comes in on interface `device`.
    fn hears(&self, device: u32) -> bool {
        self.device == 0 || self.device == device
    }

    /// The peer's or the socket's own address changed: it goes to the
    /// front of the choice (see `bound_at`).
    fn rehash(&mut self) {
        static CLOCK: AtomicU64 = AtomicU64::new(1);
        self.bound_at = CLOCK.fetch_add(1, Ordering::Relaxed);
    }

    /// Forget the peer, and what `connect` (or a send) chose rather than
    /// `bind`, as `__udp_disconnect`.
    pub(super) fn disconnect(&mut self) {
        self.peer = None;
        if !self.address_locked {
            self.saddr = super::ANY;
            self.rcv_saddr = super::ANY;
        }
        if !self.port_locked {
            self.port = 0;
        }
        self.rehash();
    }

    /// What an accepted socket has from its listener.
    pub(super) fn inherit(&mut self, from: &State) {
        self.rcvbuf = from.rcvbuf;
        self.sndbuf = from.sndbuf;
        self.receive_timeout = from.receive_timeout;
        self.send_timeout = from.send_timeout;
        self.reuse_addr = from.reuse_addr;
        self.reuse_port = from.reuse_port;
        self.broadcast = from.broadcast;
        self.ttl = from.ttl;
        self.tos = from.tos;
        self.pmtu_discover = from.pmtu_discover;
        self.receive_errors = from.receive_errors;
        self.kept_socket = from.kept_socket;
        self.kept_ip = from.kept_ip;
        self.device = from.device;
    }

    /// SO_KEEPALIVE.
    pub(super) fn keepalive(&self) -> bool {
        self.kept_socket[KEPT_KEEPALIVE] != 0
    }

    /// SO_RCVLOWAT: how much makes a socket readable (at least 1).
    pub(super) fn receive_least(&self) -> usize {
        self.kept_socket[KEPT_RCVLOWAT].max(1) as usize
    }

    /// The TTL of a packet to `dst`: multicast has its own option.
    pub(super) fn ttl_for(&self, dst: Ip) -> u8 {
        if super::is_multicast(dst) {
            self.multicast_ttl as u8
        } else if self.ttl < 0 {
            super::DEFAULT_TTL
        } else {
            self.ttl as u8
        }
    }

    /// What a send meets first: an error reported since the last call
    /// (told once), or the sending side shut (`sock_alloc_send_pskb`).
    fn send_error(&mut self) -> Result<(), i64> {
        if self.error != 0 {
            return Err(core::mem::take(&mut self.error));
        }
        if self.shutdown & SEND_SHUTDOWN != 0 {
            return Err(EPIPE);
        }
        Ok(())
    }
}

/// Every IPv4 socket, for handing packets out.
static SOCKETS: Mutex<Vec<Weak<Sock>>> = Mutex::new(Vec::new());

/// The sockets there are now, each held so it can't go meanwhile.
pub(super) fn all_sockets() -> Vec<Arc<Sock>> {
    SOCKETS.lock().iter().filter_map(Weak::upgrade).collect()
}

pub(super) fn register(sock: &Arc<Sock>) {
    let mut sockets = SOCKETS.lock();
    sockets.retain(|weak| weak.strong_count() > 0);
    sockets.push(Arc::downgrade(sock));
}

/// A socket as an open file has it. A TCP connection outlives its
/// descriptors, so it has to be told when the last one closes.
pub struct SockFile(Arc<Sock>);

impl SockFile {
    pub fn new(sock: Arc<Sock>) -> SockFile {
        SockFile(sock)
    }

    pub fn sock(&self) -> &Arc<Sock> {
        &self.0
    }
}

impl Drop for SockFile {
    fn drop(&mut self) {
        if self.0.kind == Kind::Tcp {
            return tcp::close(&self.0);
        }
        // Gone at once, its port free: the network thread may be holding
        // the socket for a moment yet.
        SOCKETS.lock().retain(|weak| !core::ptr::eq(weak.as_ptr(), Arc::as_ptr(&self.0)));
        if self.0.kind == Kind::Packet {
            packet::closed();
        }
    }
}

/// The socket behind a descriptor, held by a syscall: made and dropped
/// under the kernel's page table.
pub struct Held {
    sock: Option<Arc<SockFile>>,
    kind: Kind,
    protocol: u16,
}

impl Held {
    pub(super) fn sock(&self) -> &Arc<Sock> {
        self.sock.as_ref().unwrap().sock()
    }

    fn channel(&self) -> Channel {
        with_kernel_page_table(|| self.sock().channel())
    }

    /// Wait on the socket until `attempt` gives something: not at all if
    /// `nonblock`, and only so long with a timeout (EAGAIN either way).
    pub(super) fn wait<T>(&self, nonblock: bool, timeout: Option<u64>, attempt: impl FnMut() -> Option<Result<T, i64>>) -> Result<T, i64> {
        wait_for(self.channel(), nonblock || timeout == Some(0), deadline_of(timeout), attempt)
    }

    pub(super) fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        with_kernel_page_table(|| f(&mut self.sock().state.lock()))
    }

    pub(super) fn wake(&self) {
        let channel = self.channel();
        scheduler::wake(channel);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let sock = self.sock.take();
        with_kernel_page_table(|| drop(sock));
    }
}

/// The IPv4 socket `fd` refers to: None if it isn't one (or isn't open:
/// socket.rs then reports that).
fn held(fd: u64) -> Option<Held> {
    if (fd as i32) < 0 {
        return None;
    }
    with_kernel_page_table(|| file::inet_of(fd).map(|sock| {
        let (kind, protocol) = (sock.sock().kind, sock.sock().protocol);
        Held { sock: Some(sock), kind, protocol }
    }))
}

fn result(r: Result<i64, i64>) -> i64 {
    match r {
        Ok(value) => value,
        Err(errno) => -errno,
    }
}

// ------------------------------------------------------------------
// Addresses.
// ------------------------------------------------------------------

/// A struct sockaddr_in read from the program: (family, port, address).
/// EINVAL if shorter than one (16 bytes), as the IPv4 calls want.
fn read_sockaddr(ptr: u64, len: u64) -> Result<(u16, u16, Ip), i64> {
    let len = len as i32;
    if !(0..=128).contains(&len) {
        return Err(EINVAL);
    }
    if (len as usize) < 16 {
        return Err(EINVAL);
    }
    if !user_range_ok(ptr, 16, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 16];
    copy_from_user(ptr, &mut raw);
    Ok((u16::from_le_bytes([raw[0], raw[1]]), u16::from_be_bytes([raw[2], raw[3]]), [raw[4], raw[5], raw[6], raw[7]]))
}

fn sockaddr(port: u16, addr: Ip) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..2].copy_from_slice(&AF_INET.to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&addr);
    out
}

// ------------------------------------------------------------------
// Making sockets.
// ------------------------------------------------------------------

/// The kind of socket `socket(AF_INET, type, protocol)` makes, as
/// `__sock_create` and `inet_create` check: EINVAL for unknown flags, a
/// type past SOCK_MAX or a protocol outside 0..IPPROTO_MAX; then the
/// type and protocol must name one of Linux's IPv4 protocols.
fn kind_of(kind: u64, protocol: u64) -> Result<(Kind, u16, u64), i64> {
    let flags = kind & !SOCK_TYPE_MASK;
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    let kind = kind & SOCK_TYPE_MASK;
    if kind >= SOCK_MAX {
        return Err(EINVAL);
    }
    let protocol = protocol as i32;
    if !(0..IPPROTO_MAX).contains(&protocol) {
        return Err(EINVAL);
    }
    match kind {
        SOCK_STREAM if matches!(protocol, IPPROTO_IP | IPPROTO_TCP) => Ok((Kind::Tcp, IPPROTO_TCP as u16, flags)),
        SOCK_DGRAM if matches!(protocol, IPPROTO_IP | IPPROTO_UDP) => Ok((Kind::Udp, IPPROTO_UDP as u16, flags)),
        SOCK_DGRAM if protocol == IPPROTO_ICMP => Ok((Kind::Ping, IPPROTO_ICMP as u16, flags)),
        SOCK_STREAM | SOCK_DGRAM => Err(EPROTONOSUPPORT),
        // The raw protocol is a wildcard: any protocol but 0, which
        // `inet_create` would have to fill in from the entry, and the
        // wildcard has none to give.
        SOCK_RAW if protocol == IPPROTO_IP => Err(EPROTONOSUPPORT),
        SOCK_RAW => Ok((Kind::Raw, protocol as u16, flags)),
        _ => Err(ESOCKTNOSUPPORT),
    }
}

/// socket(AF_INET, type, protocol).
pub fn socket(kind: u64, protocol: u64) -> i64 {
    let (kind, protocol, flags) = match kind_of(kind as u32 as u64, protocol) {
        Ok(found) => found,
        Err(errno) => return -errno,
    };
    kernel(|| {
        if kind == Kind::Raw {
            cred::require(cred::CAP_NET_RAW)?;
        }
        let sock = Arc::new(Sock::new(kind, protocol));
        register(&sock);
        let handle = file::inet_socket(sock, flags);
        scheduler::fd_install(handle, flags & SOCK_CLOEXEC != 0, 0).ok_or(EMFILE).map(|fd| fd as i64)
    })
}

/// socket(AF_PACKET, type, protocol), as `packet_create`: the protocol is
/// in network byte order, 0 for none until `bind` gives one.
pub fn packet_socket(kind: u64, protocol: u64) -> i64 {
    let flags = kind as u32 as u64 & !SOCK_TYPE_MASK;
    let sensible = flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) == 0 && kind & SOCK_TYPE_MASK < SOCK_MAX;
    if sensible && let Err(errno) = cred::require(cred::CAP_NET_RAW) {
        return -errno;
    }
    let cooked = match kind & SOCK_TYPE_MASK {
        _ if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 => return -EINVAL,
        SOCK_DGRAM => true,
        SOCK_RAW => false,
        other if other >= SOCK_MAX => return -EINVAL,
        _ => return -ESOCKTNOSUPPORT,
    };
    let protocol = (protocol as u16).swap_bytes();
    kernel(|| {
        let sock = Arc::new(Sock::new(Kind::Packet, protocol));
        sock.state.lock().link = packet::Link { cooked, protocol, index: 0 };
        register(&sock);
        packet::opened();
        let handle = file::inet_socket(sock, flags);
        scheduler::fd_install(handle, flags & SOCK_CLOEXEC != 0, 0).ok_or(EMFILE).map(|fd| fd as i64)
    })
}

/// socket(AF_NETLINK, type, protocol), as `netlink_create`: only
/// NETLINK_ROUTE (0) is there.
pub fn netlink_socket(kind: u64, protocol: u64) -> i64 {
    let flags = kind as u32 as u64 & !SOCK_TYPE_MASK;
    let datagrams = match kind & SOCK_TYPE_MASK {
        _ if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 => return -EINVAL,
        SOCK_DGRAM => true,
        SOCK_RAW => false,
        other if other >= SOCK_MAX => return -EINVAL,
        _ => return -ESOCKTNOSUPPORT,
    };
    if protocol as i32 != 0 {
        return -EPROTONOSUPPORT;
    }
    kernel(|| {
        let sock = Arc::new(Sock::new(Kind::Netlink, 0));
        // Only for SO_TYPE: the two are the same.
        sock.state.lock().link.cooked = datagrams;
        register(&sock);
        let handle = file::inet_socket(sock, flags);
        scheduler::fd_install(handle, flags & SOCK_CLOEXEC != 0, 0).ok_or(EMFILE).map(|fd| fd as i64)
    })
}

/// socketpair(AF_INET, ...): IPv4 sockets can't be made in pairs
/// (EOPNOTSUPP), once the type and protocol have passed as `socket`'s.
pub fn socketpair(kind: u64, protocol: u64) -> i64 {
    match kind_of(kind as u32 as u64, protocol) {
        Ok(_) => -EOPNOTSUPP,
        Err(errno) => -errno,
    }
}

// ------------------------------------------------------------------
// Binding and connecting.
// ------------------------------------------------------------------

/// A ping socket's identifier: `wanted`, or (0) the next one free after
/// the last handed out, as `ping_get_port`. EADDRINUSE if taken, unless
/// both sockets have SO_REUSEADDR (which they start with); the next free
/// one is one no socket has, whatever its SO_REUSEADDR.
fn ping_ident(me: &Sock, wanted: u16, reuse: bool) -> Result<u16, i64> {
    static ROVER: Mutex<u16> = Mutex::new(0);
    let taken = |ident: u16, reuse: bool| {
        SOCKETS.lock().iter().filter_map(Weak::upgrade).any(|other| {
            !core::ptr::eq(&*other, me) && other.kind == Kind::Ping && {
                let state = other.state.lock();
                state.port == ident && !(reuse && state.reuse_addr)
            }
        })
    };
    if wanted != 0 {
        return if taken(wanted, reuse) { Err(EADDRINUSE) } else { Ok(wanted) };
    }
    let mut rover = ROVER.lock();
    let mut candidate = rover.wrapping_add(1);
    for _ in 0..=u16::MAX as u32 {
        if candidate != 0 && !taken(candidate, false) {
            *rover = candidate;
            return Ok(candidate);
        }
        candidate = candidate.wrapping_add(1);
    }
    Err(EAGAIN)
}

/// Held while a port is chosen and taken, so two sockets can't both
/// find the same one free.
static CHOOSING: Mutex<()> = Mutex::new(());

/// Give a UDP or TCP socket `me` a port on the address `ip`: `wanted`, or (0) a random
/// free one of the ephemeral range, as `udp_lib_get_port`
/// and `inet_csk_get_port`. Two sockets
/// clash on a port if their addresses are the same or either is
/// 0.0.0.0. EADDRINUSE if `wanted` is taken, unless both sockets have
/// SO_REUSEADDR, or both SO_REUSEPORT; a port chosen here is one nobody
/// has, whatever their options. `saddr` is the address to send from. For
/// TCP, SO_REUSEADDR doesn't let anyone in beside a listener.
pub(super) fn take_port(me: &Sock, ip: Ip, saddr: Ip, wanted: u16) -> Result<(), i64> {
    let _choosing = CHOOSING.lock();
    let (reuse_addr, reuse_port, device) = {
        let state = me.state.lock();
        (state.reuse_addr, state.reuse_port, state.device)
    };
    let mut taken: Vec<u16> = Vec::new();
    let sockets = all_sockets();
    for other in &sockets {
        if other.kind != me.kind || core::ptr::eq(&**other, me) {
            continue;
        }
        let state = other.state.lock();
        let listening = state.tcp.as_ref().is_some_and(|tcb| tcb.phase == tcp::Phase::Listen);
        let clash = state.rcv_saddr == ip || state.rcv_saddr == super::ANY || ip == super::ANY;
        let apart = device != 0 && state.device != 0 && state.device != device;
        if state.port == 0 || !clash || apart {
            continue;
        }
        if wanted == 0 {
            taken.push(state.port);
        } else if state.port == wanted && !(reuse_addr && state.reuse_addr && !listening) && !(reuse_port && state.reuse_port) {
            return Err(EADDRINUSE);
        }
    }
    let port = if wanted != 0 {
        wanted
    } else {
        taken.sort_unstable();
        let count = (PORT_LAST - PORT_FIRST) as u32 + 1;
        let mut random = [0u8; 4];
        crate::random::fill(&mut random);
        let start = u32::from_le_bytes(random) % count;
        (0..count)
            .map(|i| PORT_FIRST + ((start + i) % count) as u16)
            .find(|port| taken.binary_search(port).is_err())
            .ok_or(EADDRINUSE)?
    };
    let mut state = me.state.lock();
    state.port = port;
    state.rcv_saddr = ip;
    state.saddr = saddr;
    state.rehash();
    Ok(())
}

/// Give a UDP or ping socket a port if it has none (inet_autobind).
fn autobind(held: &Held) -> Result<(), i64> {
    if matches!(held.kind, Kind::Raw | Kind::Tcp) {
        return Ok(());
    }
    with_kernel_page_table(|| {
        let sock = held.sock();
        let (port, reuse, rcv_saddr, saddr) = {
            let state = sock.state.lock();
            (state.port, state.reuse_addr, state.rcv_saddr, state.saddr)
        };
        if port != 0 {
            return Ok(());
        }
        if held.kind == Kind::Udp {
            return take_port(sock, rcv_saddr, saddr, 0).map_err(|_| EAGAIN);
        }
        let ident = ping_ident(sock, 0, reuse).map_err(|_| EAGAIN)?;
        sock.state.lock().port = ident;
        Ok(())
    })
}

/// bind(fd, addr, len) on an IPv4 socket, as `raw_bind`,
/// `ping_bind` and (for UDP and TCP) `__inet_bind`.
pub fn bind(fd: u64, addr: u64, len: u64) -> Option<i64> {
    let held = held(fd)?;
    if held.kind == Kind::Packet {
        return Some(result(packet::bind(&held, addr, len)));
    }
    if held.kind == Kind::Netlink {
        return Some(result(netlink::bind(&held, addr, len)));
    }
    let (family, port, ip) = match read_sockaddr(addr, len) {
        Ok(found) => found,
        Err(errno) => return Some(-errno),
    };
    let any = ip == super::ANY;
    let local = with_kernel_page_table(|| super::is_local(ip));
    let special = with_kernel_page_table(|| super::is_broadcast(ip)) || super::is_multicast(ip);
    Some(result(match held.kind {
        Kind::Raw => {
            let connected = held.with(|state| state.peer.is_some());
            if connected {
                Err(EINVAL)
            } else if !(any || local || special) {
                Err(EADDRNOTAVAIL)
            } else {
                held.with(|state| {
                    state.rcv_saddr = ip;
                    state.saddr = if special { super::ANY } else { ip };
                });
                Ok(0)
            }
        }
        Kind::Udp | Kind::Tcp => {
            if family != AF_INET && !(family == AF_UNSPEC && any) {
                Err(EAFNOSUPPORT)
            } else if !(any || local || special) {
                Err(EADDRNOTAVAIL)
            } else if (1..1024).contains(&port) && !cred::current().capable(cred::CAP_NET_BIND_SERVICE) {
                Err(EACCES) // the well-known ports are root's to serve on
            } else {
                with_kernel_page_table(|| {
                    let sock = held.sock();
                    {
                        let state = sock.state.lock();
                        if state.port != 0 || state.peer.is_some() {
                            return Err(EINVAL);
                        }
                    }
                    take_port(sock, ip, if special { super::ANY } else { ip }, port)?;
                    let mut state = sock.state.lock();
                    state.address_locked |= !any;
                    state.port_locked |= port != 0;
                    Ok(0)
                })
            }
        }
        Kind::Packet | Kind::Netlink => unreachable!(),
        Kind::Ping => {
            if family != AF_INET && !(family == AF_UNSPEC && any) {
                Err(EAFNOSUPPORT)
            } else if !any && (special || !local) {
                Err(EADDRNOTAVAIL)
            } else {
                with_kernel_page_table(|| {
                    let sock = held.sock();
                    if sock.state.lock().port != 0 {
                        return Err(EINVAL);
                    }
                    let reuse = sock.state.lock().reuse_addr;
                    let ident = ping_ident(sock, port, reuse)?;
                    let mut state = sock.state.lock();
                    state.port = ident;
                    state.rcv_saddr = ip;
                    state.saddr = ip;
                    state.address_locked |= !any;
                    state.port_locked |= port != 0;
                    state.peer = None;
                    Ok(0)
                })
            }
        }
    }))
}

/// connect(fd, addr, len), as `inet_dgram_connect` and
/// `__ip4_datagram_connect`: AF_UNSPEC disconnects; otherwise the address
/// must have a route, and a broadcast one needs SO_BROADCAST (EACCES).
/// The source address is then fixed, if it wasn't bound.
pub fn connect(fd: u64, addr: u64, len: u64) -> Option<i64> {
    let held = held(fd)?;
    if held.kind == Kind::Packet {
        return Some(-EOPNOTSUPP);
    }
    if held.kind == Kind::Netlink {
        return Some(result(netlink::connect(&held, addr, len)));
    }
    let len_i = len as i32;
    if len_i >= 2 && user_range_ok(addr, 2, false) {
        let mut family = [0u8; 2];
        copy_from_user(addr, &mut family);
        if u16::from_le_bytes(family) == AF_UNSPEC {
            if held.kind == Kind::Tcp {
                tcp::disconnect(&held);
            } else {
                held.with(State::disconnect);
            }
            return Some(0);
        }
    } else if len_i < 2 {
        return Some(-EINVAL);
    }
    let dest = || match read_sockaddr(addr, len)? {
        (AF_INET, port, ip) => Ok((ip, port)),
        _ => Err(EAFNOSUPPORT),
    };
    if held.kind == Kind::Tcp {
        return Some(result(tcp::connect(&held, fd, dest)));
    }
    let (ip, port) = match dest() {
        Ok(found) => found,
        Err(errno) => return Some(-errno),
    };
    if let Err(errno) = autobind(&held) {
        return Some(-errno);
    }
    let (source, device) = held.with(|state| (state.saddr, state.device));
    let route = match with_kernel_page_table(|| super::route(ip, source, device)) {
        Ok(route) => route,
        Err(errno) => return Some(-errno),
    };
    Some(result(held.with(|state| {
        if route.broadcast && !state.broadcast {
            return Err(EACCES);
        }
        if state.saddr == super::ANY {
            state.saddr = route.src;
            if state.rcv_saddr == super::ANY {
                state.rcv_saddr = route.src;
            }
        }
        state.peer = Some((route.dst, port));
        state.rehash();
        Ok(0)
    })))
}

/// getsockname / getpeername: the address bound to (or the source
/// address) and the port (a ping socket's identifier, a raw socket's
/// protocol), as `inet_getname`; the peer, ENOTCONN without one or if its
/// port is 0.
pub fn name(fd: u64, addr: u64, len_ptr: u64, peer: bool) -> Option<i64> {
    let held = held(fd)?;
    let protocol = held.protocol;
    let kind = held.kind;
    if kind == Kind::Netlink {
        let name = netlink::name(&held, peer);
        return Some(result(write_address(addr, len_ptr, &name.raw[..name.len]).map(|()| 0)));
    }
    if kind == Kind::Packet {
        if peer {
            return Some(-EOPNOTSUPP);
        }
        let name = packet::name(&held);
        return Some(result(write_address(addr, len_ptr, &name.raw[..name.len]).map(|()| 0)));
    }
    let answer = held.with(|state| {
        if peer {
            // One being connected hasn't a peer yet, one closed no longer.
            if state.tcp.as_ref().is_some_and(|t| matches!(t.phase, tcp::Phase::Closed | tcp::Phase::SynSent | tcp::Phase::Listen)) {
                return Err(ENOTCONN);
            }
            return state.peer.filter(|&(_, port)| port != 0).map(|(ip, port)| sockaddr(port, ip)).ok_or(ENOTCONN);
        }
        let ip = if state.rcv_saddr != super::ANY { state.rcv_saddr } else { state.saddr };
        let port = if kind == Kind::Raw { protocol } else { state.port };
        Ok(sockaddr(port, ip))
    });
    Some(match answer {
        Ok(raw) => match write_address(addr, len_ptr, &raw) {
            Ok(()) => 0,
            Err(errno) => -errno,
        },
        Err(errno) => -errno,
    })
}

/// listen(fd, backlog): TCP's; EOPNOTSUPP for the others.
pub fn listen(fd: u64, backlog: u64) -> Option<i64> {
    let held = held(fd)?;
    Some(if held.kind == Kind::Tcp { result(tcp::listen(&held, backlog)) } else { -EOPNOTSUPP })
}

/// accept4(fd, addr, len, flags), likewise.
pub fn accept(fd: u64, addr: u64, len_ptr: u64, flags: u64) -> Option<i64> {
    let held = held(fd)?;
    let flags = flags as u32 as u64;
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 {
        return Some(-EINVAL);
    }
    if held.kind != Kind::Tcp {
        return Some(-EOPNOTSUPP);
    }
    Some(match tcp::accept(&held, fd, flags) {
        Ok((new, (ip, port))) => match write_address(addr, len_ptr, &sockaddr(port, ip)) {
            Ok(()) => new as i64,
            Err(errno) => {
                // As Linux: the connection is lost with its descriptor.
                with_kernel_page_table(|| drop(scheduler::fd_take(new)));
                -errno
            }
        },
        Err(errno) => -errno,
    })
}

/// shutdown(fd, how), as `inet_shutdown`: EINVAL for a bad `how`; on a
/// socket that isn't connected it's ENOTCONN, but takes effect anyway.
pub fn shutdown(fd: u64, how: u64) -> Option<i64> {
    let held = held(fd)?;
    if matches!(held.kind, Kind::Packet | Kind::Netlink) {
        return Some(-EOPNOTSUPP);
    }
    let how = how as i32;
    if !(0..=2).contains(&how) {
        return Some(-EINVAL);
    }
    let flags = (how + 1) as u8 & SHUTDOWN_MASK;
    if held.kind == Kind::Tcp {
        return Some(result(tcp::shutdown(&held, flags)));
    }
    let connected = held.with(|state| {
        state.shutdown |= flags;
        state.events.input += 1;
        state.peer.is_some()
    });
    held.wake();
    Some(if connected { 0 } else { -ENOTCONN })
}

// ------------------------------------------------------------------
// Options.
// ------------------------------------------------------------------

/// A timeout as the `struct timeval` SO_RCVTIMEO reads back: none is 0.
fn timeval(timeout: Option<u64>) -> [u8; 16] {
    let ms = timeout.unwrap_or(0);
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&(ms / 1000).to_le_bytes());
    out[8..16].copy_from_slice(&(ms % 1000 * 1000).to_le_bytes());
    out
}

/// SO_RCVTIMEO or SO_SNDTIMEO from the program, as `sock_set_timeout`:
/// EINVAL if too short, EDOM for microseconds out of range; zero is no
/// timeout, a negative one is not waiting.
fn read_timeout(value: u64, len: usize) -> Result<Option<u64>, i64> {
    if len < 16 {
        return Err(EINVAL);
    }
    if !user_range_ok(value, 16, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 16];
    copy_from_user(value, &mut raw);
    let seconds = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let micros = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    if !(0..1_000_000).contains(&micros) {
        return Err(EDOM);
    }
    if seconds < 0 {
        return Ok(Some(0));
    }
    // As long as the clock's nanoseconds can count: past that, forever.
    if (seconds == 0 && micros == 0) || seconds > (i64::MAX / 2_000_000_000) {
        return Ok(None);
    }
    Ok(Some(seconds as u64 * 1000 + (micros as u64).div_ceil(1000)))
}

/// setsockopt(SO_BINDTODEVICE): the interface's name, or an empty one for
/// none.
fn bind_to_device(held: &Held, value: u64, len: usize) -> Result<i64, i64> {
    let count = len.min(iface::NAME - 1);
    let mut name = [0u8; iface::NAME];
    if count > 0 {
        if !user_range_ok(value, count, false) {
            return Err(EFAULT);
        }
        copy_from_user(value, &mut name[..count]);
    }
    let device = if name[0] == 0 { 0 } else { with_kernel_page_table(|| iface::by_name(&name)).ok_or(ENODEV)?.index };
    // Anybody may choose one, but not change it.
    if held.with(|state| state.device) != 0 {
        cred::require(cred::CAP_NET_RAW)?;
    }
    held.with(|state| state.device = device);
    Ok(0)
}

fn bound_device(held: &Held, value: u64, len_ptr: u64, room: usize) -> Result<i64, i64> {
    let index = held.with(|state| state.device);
    let mut len = 0;
    if let Some(device) = with_kernel_page_table(|| iface::device(index)) {
        if room < iface::NAME {
            return Err(EINVAL);
        }
        let mut name = [0u8; iface::NAME];
        name[..device.name.len()].copy_from_slice(device.name.as_bytes());
        len = device.name.len() + 1;
        if !user_range_ok(value, len, true) {
            return Err(EFAULT);
        }
        copy_to_user(value, &name[..len]);
    }
    copy_to_user(len_ptr, &(len as u32).to_le_bytes());
    Ok(0)
}

/// getsockopt(fd, level, name, value, len) on an IPv4 socket.
pub fn getsockopt(fd: u64, level: u64, name: u64, value: u64, len_ptr: u64) -> Option<i64> {
    let held = held(fd)?;
    if !user_range_ok(len_ptr, 4, true) {
        return Some(-EFAULT);
    }
    let mut raw = [0u8; 4];
    copy_from_user(len_ptr, &mut raw);
    let room = i32::from_le_bytes(raw);
    if room < 0 {
        return Some(-EINVAL);
    }
    let (kind, protocol) = (held.kind, held.protocol);
    let name = name as u32 as u64;
    if level as i32 == IPPROTO_TCP && kind == Kind::Tcp {
        return Some(result(tcp::getsockopt(&held, name, value, len_ptr, room as usize)));
    }
    if level as i32 == SOL_NETLINK && kind == Kind::Netlink {
        return Some(result(netlink::getsockopt(&held, name, value, len_ptr, room as usize)));
    }
    if level as i32 == SOL_SOCKET && name == SO_BINDTODEVICE {
        return Some(result(bound_device(&held, value, len_ptr, room as usize)));
    }
    // (value, size, a small int an IP option may give as one byte)
    let answer: Result<([u8; 16], usize, bool), i64> = held.with(|state| {
        let int = |v: i64| {
            let mut out = [0u8; 16];
            out[0..4].copy_from_slice(&(v as i32).to_le_bytes());
            out
        };
        match level as i32 {
            SOL_SOCKET => Ok((
                match name {
                    SO_TYPE => int(match kind {
                        Kind::Raw => SOCK_RAW,
                        Kind::Tcp => SOCK_STREAM,
                        Kind::Packet | Kind::Netlink if !state.link.cooked => SOCK_RAW,
                        _ => SOCK_DGRAM,
                    } as i64),
                    SO_PROTOCOL => int(protocol as i64),
                    SO_DOMAIN => int(match kind {
                        Kind::Packet => packet::AF_PACKET,
                        Kind::Netlink => netlink::AF_NETLINK,
                        _ => AF_INET,
                    } as i64),
                    SO_ERROR => int(core::mem::take(&mut state.error)),
                    SO_BROADCAST => int(state.broadcast as i64),
                    SO_SNDBUF => int(state.sndbuf as i64),
                    SO_RCVBUF => int(state.rcvbuf as i64),
                    SO_ACCEPTCONN => int(state.tcp.as_ref().is_some_and(|t| t.phase == tcp::Phase::Listen) as i64),
                    SO_REUSEADDR => int(state.reuse_addr as i64),
                    SO_REUSEPORT => int(state.reuse_port as i64),
                    SO_NO_CHECK => int(state.no_check as i64),
                    SO_RCVTIMEO => timeval(state.receive_timeout),
                    SO_SNDTIMEO => timeval(state.send_timeout),
                    SO_LINGER => {
                        let linger = state.tcp.as_ref().and_then(|t| t.linger);
                        let mut out = int(linger.is_some() as i64);
                        out[4..8].copy_from_slice(&linger.unwrap_or(0).to_le_bytes());
                        out
                    }
                    other => match KEPT_SOCKET.iter().position(|&o| o == other) {
                        Some(slot) => int(state.kept_socket[slot] as i64),
                        None => return Err(ENOPROTOOPT),
                    },
                },
                match name {
                    SO_LINGER => 8,
                    SO_RCVTIMEO | SO_SNDTIMEO => 16,
                    _ => 4,
                },
                false,
            )),
            SOL_IP if !matches!(kind, Kind::Packet | Kind::Netlink) => {
                let v = match name {
                    IP_TTL => if state.ttl < 0 { super::DEFAULT_TTL as i32 } else { state.ttl },
                    IP_TOS => state.tos as i32,
                    IP_HDRINCL => state.hdrincl as i32,
                    IP_MULTICAST_TTL => state.multicast_ttl,
                    IP_MTU_DISCOVER => state.pmtu_discover,
                    IP_RECVERR => state.receive_errors as i32,
                    other => match KEPT_IP.iter().position(|&o| o == other) {
                        Some(slot) => state.kept_ip[slot],
                        None => return Err(ENOPROTOOPT),
                    },
                };
                Ok((int(v as i64), 4, (0..=255).contains(&v)))
            }
            SOL_RAW if kind == Kind::Raw && name == ICMP_FILTER => {
                if protocol as i32 != IPPROTO_ICMP {
                    return Err(EOPNOTSUPP);
                }
                Ok((int(state.filter as i32 as i64), 4, false))
            }
            SOL_UDP if kind == Kind::Udp && name == UDP_CORK => Ok((int(state.cork as i64), 4, false)),
            _ => Err(ENOPROTOOPT),
        }
    });
    let (bytes, size, small) = match answer {
        Ok(found) => found,
        Err(errno) => return Some(-errno),
    };
    // An IP option asked for in less than an int, holding a byte's worth,
    // comes back as one byte (do_ip_getsockopt).
    let count = if small && (room as usize) < 4 && room > 0 { 1 } else { size.min(room as usize) };
    if count > 0 {
        if !user_range_ok(value, count, true) {
            return Some(-EFAULT);
        }
        copy_to_user(value, &bytes[..count]);
    }
    copy_to_user(len_ptr, &(count as u32).to_le_bytes());
    Some(0)
}

/// setsockopt(fd, level, name, value, len) on an IPv4 socket.
pub fn setsockopt(fd: u64, level: u64, name: u64, value: u64, len: u64) -> Option<i64> {
    let held = held(fd)?;
    let (kind, protocol) = (held.kind, held.protocol);
    let name = name as u32 as u64;
    let len = len as i32;
    if len < 0 {
        return Some(-EINVAL);
    }
    let level = level as i32;
    if level == SOL_RAW && kind == Kind::Raw && name == ICMP_FILTER {
        if protocol as i32 != IPPROTO_ICMP {
            return Some(-EOPNOTSUPP);
        }
        let count = (len as usize).min(4);
        let mut raw = [0u8; 4];
        if count > 0 {
            if !user_range_ok(value, count, false) {
                return Some(-EFAULT);
            }
            copy_from_user(value, &mut raw[..count]);
        }
        held.with(|state| state.filter = u32::from_le_bytes(raw));
        return Some(0);
    }
    if level == SOL_NETLINK && kind == Kind::Netlink {
        return Some(result(netlink::setsockopt(&held, name, value, len as usize)));
    }
    if level == SOL_SOCKET && name == SO_BINDTODEVICE {
        return Some(result(bind_to_device(&held, value, len as usize)));
    }
    if level == SOL_SOCKET && matches!(name, SO_RCVTIMEO | SO_SNDTIMEO) {
        return Some(result(read_timeout(value, len as usize).map(|timeout| {
            held.with(|state| if name == SO_RCVTIMEO { state.receive_timeout = timeout } else { state.send_timeout = timeout });
            0
        })));
    }
    if level == SOL_SOCKET && name == SO_LINGER {
        if len < 8 {
            return Some(-EINVAL);
        }
        if !user_range_ok(value, 8, false) {
            return Some(-EFAULT);
        }
        let mut raw = [0u8; 8];
        copy_from_user(value, &mut raw);
        let on = raw[..4] != [0; 4];
        let seconds = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        held.with(|state| {
            if let Some(tcb) = &mut state.tcp {
                tcb.linger = on.then_some(seconds);
            }
        });
        return Some(0);
    }
    if level == IPPROTO_TCP && kind == Kind::Tcp {
        return Some(result(tcp::setsockopt(&held, name, value, len as usize)));
    }
    // An int, or for an IP option a single byte will do.
    let need = if level == SOL_IP { 1 } else { 4 };
    if (len as usize) < need {
        return Some(if matches!(level, SOL_SOCKET | SOL_IP) || (level == SOL_UDP && kind == Kind::Udp) { -EINVAL } else { -ENOPROTOOPT });
    }
    let count = (len as usize).min(4);
    if !user_range_ok(value, count, false) {
        return Some(-EFAULT);
    }
    let mut raw = [0u8; 4];
    copy_from_user(value, &mut raw[..count]);
    let int = if count >= 4 { i32::from_le_bytes(raw) } else { raw[0] as i32 };
    let set = held.with(|state| {
        match level {
            SOL_SOCKET => match name {
                SO_REUSEADDR => state.reuse_addr = int != 0,
                SO_REUSEPORT => state.reuse_port = int != 0,
                SO_NO_CHECK => state.no_check = int != 0,
                SO_BROADCAST => state.broadcast = int != 0,
                SO_SNDBUF => {
                    state.sndbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(SNDBUF_MIN);
                    let bytes = state.sndbuf;
                    if let Some(tcb) = &mut state.tcp {
                        tcb.set_send_capacity(bytes);
                    }
                }
                SO_RCVBUF => {
                    state.rcvbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(RCVBUF_MIN);
                    let bytes = state.rcvbuf;
                    if let Some(tcb) = &mut state.tcp {
                        tcb.set_receive_capacity(bytes);
                    }
                }
                other => match KEPT_SOCKET.iter().position(|&o| o == other) {
                    Some(slot) => state.kept_socket[slot] = int,
                    None => return Err(ENOPROTOOPT),
                },
            },
            SOL_IP if !matches!(kind, Kind::Packet | Kind::Netlink) => match name {
                IP_TTL => {
                    if int != -1 && !(1..=255).contains(&int) {
                        return Err(EINVAL);
                    }
                    state.ttl = int;
                }
                IP_TOS => state.tos = int as u8,
                IP_MULTICAST_TTL => {
                    if !(-1..=255).contains(&int) {
                        return Err(EINVAL);
                    }
                    state.multicast_ttl = if int == -1 { 1 } else { int };
                }
                IP_MTU_DISCOVER => {
                    if !(0..=5).contains(&int) {
                        return Err(EINVAL);
                    }
                    state.pmtu_discover = int;
                }
                IP_RECVERR => state.receive_errors = int != 0,
                IP_HDRINCL => {
                    if kind != Kind::Raw {
                        return Err(ENOPROTOOPT);
                    }
                    state.hdrincl = int != 0;
                }
                other => match KEPT_IP.iter().position(|&o| o == other) {
                    Some(slot) => state.kept_ip[slot] = int,
                    None => return Err(ENOPROTOOPT),
                },
            },
            SOL_UDP if kind == Kind::Udp && name == UDP_CORK => state.cork = int != 0,
            _ => return Err(ENOPROTOOPT),
        }
        Ok(0)
    });
    // Uncorked: what was held goes out (its own errors aren't told).
    if set.is_ok() && level == SOL_UDP && int == 0 {
        with_kernel_page_table(|| {
            let corked = held.sock().state.lock().corked.take();
            if let Some(corked) = corked {
                let _ = transmit(held.sock(), corked);
            }
        });
    }
    Some(result(set))
}

// ------------------------------------------------------------------
// Sending.
// ------------------------------------------------------------------

/// Where a send goes: the address given, or the one connected to.
pub(super) enum Dest {
    Given { family: u16, ip: Ip, port: u16 },
    Connected,
}

/// Read a send's destination: no address means the connected one.
fn read_dest(addr: u64, len: u64) -> Result<Dest, i64> {
    if addr == 0 {
        return Ok(Dest::Connected);
    }
    let (family, port, ip) = read_sockaddr(addr, len)?;
    Ok(Dest::Given { family, ip, port })
}

fn send(fd: u64, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> i64 {
    let Some(held) = held(fd) else { return -ENOTSOCK };
    if held.kind == Kind::Packet {
        return result(packet::send(&held, buffers, flags, None)); // write
    }
    if held.kind == Kind::Netlink {
        return result(netlink::send(&held, buffers, flags, None));
    }
    if held.kind == Kind::Tcp {
        return result(tcp::send(&held, fd, buffers, flags, dest));
    }
    result(send_inner(&held, buffers, flags, dest))
}

/// raw_sendmsg and ping_v4_sendmsg.
fn send_inner(held: &Held, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> Result<i64, i64> {
    if held.kind == Kind::Udp {
        return send_udp(held, buffers, flags, dest);
    }
    let len = buffers.total()?;
    if len > 0xFFFF {
        return Err(EMSGSIZE);
    }
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let mut echo = [0u8; 8];
    if held.kind == Kind::Ping {
        // The ICMP header comes first: only echo requests.
        if len < 8 {
            return Err(EINVAL);
        }
        let first = buffers.gather(0, 8)?;
        with_kernel_page_table(|| {
            echo.copy_from_slice(&first);
            drop(first);
        });
        if !(echo[0] == ICMP_ECHO || echo[0] == ICMP_EXT_ECHO) || echo[1] != 0 {
            return Err(EINVAL);
        }
    }
    // Ping sockets are bound before the destination is looked at.
    autobind(held)?;
    let dst = match dest? {
        Dest::Given { family, ip, .. } => {
            // A raw socket takes AF_UNSPEC as AF_INET, a ping socket
            // doesn't.
            if family != AF_INET && !(held.kind == Kind::Raw && family == AF_UNSPEC) {
                return Err(EAFNOSUPPORT);
            }
            ip
        }
        Dest::Connected => held.with(|state| state.peer).ok_or(EDESTADDRREQ)?.0,
    };
    let (source, device) = held.with(|state| (state.saddr, state.device));
    let route = with_kernel_page_table(|| super::route(dst, source, device))?;
    let src = if source != super::ANY { source } else { route.src };
    let (ttl, tos, df, ident, hdrincl) = held.with(|state| {
        (state.ttl_for(route.dst), state.tos, state.pmtu_discover != IP_PMTUDISC_DONT, state.port, state.hdrincl)
    });
    if route.broadcast && !held.with(|state| state.broadcast) {
        return Err(EACCES);
    }
    held.with(State::send_error)?;
    let data = buffers.gather(0, len)?;
    let sent = with_kernel_page_table(|| {
        let mut data = data;
        let protocol = held.protocol as u8;
        let outcome = if held.kind == Kind::Ping {
            data[4..6].copy_from_slice(&ident.to_be_bytes());
            data[2] = 0;
            data[3] = 0;
            let sum = super::checksum(&data);
            data[2..4].copy_from_slice(&sum.to_be_bytes());
            super::send(&route, src, protocol, ttl, tos, df, &data)
        } else if hdrincl {
            send_with_header(&route, src, data)
        } else {
            super::send(&route, src, protocol, ttl, tos, df, &data)
        };
        outcome
    });
    sent.map(|()| len as i64)
}

/// udp_sendmsg: the socket gets a port if it has none, then the
/// destination is checked (port 0 is EINVAL, a broadcast one needs
/// SO_BROADCAST). With MSG_MORE or UDP_CORK the data is only held, and
/// later sends add to it, whatever address they give, until one without.
fn send_udp(held: &Held, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> Result<i64, i64> {
    autobind(held)?;
    let len = buffers.total()?;
    if len > 0xFFFF {
        return Err(EMSGSIZE);
    }
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let corked = held.with(|state| state.corked.as_ref().map(|corked| (corked.dst, corked.port)));
    let (dst, port) = match corked {
        Some(to) => {
            dest?; // still has to be readable
            to
        }
        None => {
            let (dst, port) = match dest? {
                Dest::Given { family, .. } if family != AF_INET && family != AF_UNSPEC => return Err(EAFNOSUPPORT),
                Dest::Given { port: 0, .. } => return Err(EINVAL),
                Dest::Given { ip, port, .. } => (ip, port),
                Dest::Connected => held.with(|state| state.peer).ok_or(EDESTADDRREQ)?,
            };
            let (source, device, broadcast) = held.with(|state| (state.saddr, state.device, state.broadcast));
            let route = with_kernel_page_table(|| super::route(dst, source, device))?;
            if route.broadcast && !broadcast {
                return Err(EACCES);
            }
            (route.dst, port)
        }
    };
    let more = flags & MSG_MORE != 0 || held.with(|state| state.cork);
    // A send that fails while data is held drops all of it.
    let added = held.with(|state| {
        let before = state.corked.as_ref().map_or(0, |corked| corked.data.len());
        if before + len > UDP_MAX {
            return Err(EMSGSIZE);
        }
        state.send_error()
    });
    let data = match added.and_then(|()| buffers.gather(0, len)) {
        Ok(data) => data,
        Err(errno) => {
            held.with(|state| state.corked = None);
            return Err(errno);
        }
    };
    with_kernel_page_table(|| {
        let whole = {
            let mut state = held.sock().state.lock();
            let whole = match state.corked.take() {
                Some(mut corked) => {
                    // Checked again: another thread may have added some.
                    if corked.data.len() + data.len() > UDP_MAX {
                        return Err(EMSGSIZE);
                    }
                    corked.data.extend_from_slice(&data);
                    drop(data);
                    corked
                }
                None => Corked { dst, port, data },
            };
            if more {
                state.corked = Some(whole);
                return Ok(());
            }
            whole
        };
        transmit(held.sock(), whole)
    })?;
    Ok(len as i64)
}

/// Send one whole UDP datagram, header and checksum added, as
/// `udp_send_skb`. A checksum that comes out as 0 is sent as 0xFFFF,
/// since 0 means there's none (SO_NO_CHECK).
fn transmit(sock: &Sock, datagram: Corked) -> Result<(), i64> {
    let (source, device, from_port, ttl, tos, df, no_check) = {
        let state = sock.state.lock();
        (state.saddr, state.device, state.port, state.ttl_for(datagram.dst), state.tos, state.pmtu_discover != IP_PMTUDISC_DONT, state.no_check)
    };
    let route = super::route(datagram.dst, source, device)?;
    let src = if source != super::ANY { source } else { route.src };
    let len = UDP_HEADER + datagram.data.len();
    let mut udp = Vec::with_capacity(len);
    udp.extend_from_slice(&from_port.to_be_bytes());
    udp.extend_from_slice(&datagram.port.to_be_bytes());
    udp.extend_from_slice(&(len as u16).to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(&datagram.data);
    if !no_check {
        let sum = match super::transport_checksum(super::PROTO_UDP, &udp, src, route.dst) {
            0 => 0xFFFF,
            sum => sum,
        };
        udp[6..8].copy_from_slice(&sum.to_be_bytes());
    }
    super::send(&route, src, super::PROTO_UDP, ttl, tos, df, &udp)
}

/// A raw packet with its own IP header (IP_HDRINCL), as
/// `raw_send_hdrinc`: the header's length must fit, and the kernel fills
/// in the total length and checksum, and the identification and source
/// address if they're 0.
fn send_with_header(route: &super::Route, src: Ip, mut packet: Vec<u8>) -> Result<(), i64> {
    if packet.len() < 20 {
        return Err(EINVAL);
    }
    let ihl = (packet[0] & 0x0F) as usize * 4;
    if ihl < 20 || ihl > packet.len() {
        return Err(EINVAL);
    }
    let total = packet.len() as u16;
    packet[2..4].copy_from_slice(&total.to_be_bytes());
    // No identification given, and one is needed: only a packet that may
    // be fragmented (no DF) has any use for one, as RFC 6864 says, and as
    // `raw_send_hdrinc` (whose packets don't have `ignore_df`) goes.
    if packet[4..6] == [0, 0] && packet[6] & 0x40 == 0 {
        packet[4..6].copy_from_slice(&super::next_ip_id().to_be_bytes());
    }
    if packet[12..16] == [0; 4] {
        packet[12..16].copy_from_slice(&src);
    }
    packet[10] = 0;
    packet[11] = 0;
    let sum = super::checksum(&packet[..ihl]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    super::send_packet(route, packet)
}

// ------------------------------------------------------------------
// Receiving.
// ------------------------------------------------------------------

pub(super) struct Received {
    pub(super) count: usize,
    pub(super) flags: u32,
    /// The sender; none when it's only that the socket was shut down.
    pub(super) from: Option<Name>,
}

/// raw_recvmsg, ping_recvmsg and udp_recvmsg: the next packet, as much as
/// fits; the rest is dropped (MSG_TRUNC in the flags). With MSG_TRUNC
/// asked for, a raw or UDP socket says how long it really was.
fn receive(held: &Held, fd: u64, buffers: Buffers, flags: u64) -> Result<Received, i64> {
    if held.kind == Kind::Tcp {
        return tcp::receive(held, fd, buffers, flags);
    }
    if flags & MSG_OOB != 0 {
        return Err(if held.kind == Kind::Packet { EINVAL } else { EOPNOTSUPP });
    }
    if flags & MSG_ERRQUEUE != 0 {
        return Err(EAGAIN); // no errors are queued
    }
    let room = buffers.total()?;
    let timeout = held.with(|state| state.receive_timeout);
    let nonblock = flags & MSG_DONTWAIT != 0 || nonblocking(fd) || timeout == Some(0);
    let deadline = deadline_of(timeout);
    let channel = held.channel();
    let packet = wait_for(channel, nonblock, deadline, || {
        held.with(|state| {
            if state.error != 0 {
                return Some(Err(core::mem::take(&mut state.error)));
            }
            if flags & MSG_PEEK != 0 {
                if let Some(front) = state.queue.front() {
                    return Some(Ok(Some(Datagram { data: front.data.clone(), from: front.from })));
                }
            } else if let Some(packet) = state.queue.pop_front() {
                state.queued = state.queued.saturating_sub(packet.data.len() + PACKET_OVERHEAD);
                state.events.output += 1;
                return Some(Ok(Some(packet)));
            }
            // Only a receive that would wait sees the shutdown: without
            // waiting it's EAGAIN, as `__skb_wait_for_more_packets` is
            // never asked.
            if state.shutdown & RCV_SHUTDOWN != 0 && !nonblock {
                return Some(Ok(None));
            }
            None
        })
    })?;
    let Some(packet) = packet else {
        return Ok(Received { count: 0, flags: 0, from: None });
    };
    let (len, from) = with_kernel_page_table(|| (packet.data.len(), packet.from));
    if !buffers.writable(0, len.min(room)) {
        with_kernel_page_table(|| drop(packet));
        return Err(EFAULT);
    }
    let data = with_kernel_page_table(|| {
        let mut data = packet.data;
        data.truncate(room);
        data
    });
    buffers.scatter(0, &data);
    with_kernel_page_table(|| drop(data));
    let truncated = len > room;
    let count = if truncated && held.kind != Kind::Ping && flags & MSG_TRUNC != 0 { len } else { len.min(room) };
    Ok(Received { count, flags: if truncated { MSG_TRUNC as u32 } else { 0 }, from: Some(from) })
}

/// When a timeout in milliseconds, starting now, runs out.
fn deadline_of(timeout: Option<u64>) -> Option<u64> {
    timeout.map(|ms| crate::time::uptime_nanos().saturating_add(ms.saturating_mul(1_000_000)))
}

/// Wait on `channel` as socket.rs's `blocking`, but only until `deadline`
/// if there is one (EAGAIN then). With one, a signal is EINTR whatever
/// SA_RESTART says, as `sock_intr_errno`: the call made again would wait
/// the whole time over.
fn wait_for<T>(channel: Channel, nonblock: bool, deadline: Option<u64>, mut attempt: impl FnMut() -> Option<Result<T, i64>>) -> Result<T, i64> {
    if nonblock || deadline.is_none() {
        return blocking(&[channel], nonblock, attempt);
    }
    let wait = scheduler::Wait::new(&[channel], deadline);
    loop {
        if let Some(done) = attempt() {
            return done;
        }
        if crate::process::interrupted() {
            return Err(EINTR);
        }
        if deadline.is_some_and(|deadline| crate::time::uptime_nanos() >= deadline) {
            return Err(EAGAIN);
        }
        wait.sleep();
    }
}

fn finish(received: Result<Received, i64>, addr: u64, len_ptr: u64) -> i64 {
    match received {
        Ok(received) => {
            if addr != 0 {
                if let Err(errno) = write_address(addr, len_ptr, received.from.as_ref().map_or(&[], |from| &from.raw[..from.len])) {
                    return -errno;
                }
            }
            received.count as i64
        }
        Err(errno) => -errno,
    }
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Option<i64> {
    let held = held(fd)?;
    if held.kind == Kind::Packet {
        let dest = (addr != 0).then_some((addr, addr_len));
        return Some(result(packet::send(&held, Buffers::Single(buf, len as usize), flags, dest)));
    }
    if held.kind == Kind::Netlink {
        let dest = (addr != 0).then_some((addr, addr_len));
        return Some(result(netlink::send(&held, Buffers::Single(buf, len as usize), flags, dest)));
    }
    Some(send(fd, Buffers::Single(buf, len as usize), flags as u32 as u64, read_dest(addr, addr_len)))
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, len_ptr: u64) -> Option<i64> {
    let held = held(fd)?;
    let received = receive(&held, fd, Buffers::Single(buf, len as usize), flags as u32 as u64);
    Some(finish(received, addr, len_ptr))
}

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> Option<i64> {
    let held = held(fd)?;
    let header = match read_header(msg) {
        Ok(header) => header,
        Err(errno) => return Some(-errno),
    };
    if held.kind == Kind::Packet {
        let dest = (header.name != 0).then_some((header.name, header.name_len));
        return Some(result(packet::send(&held, header.buffers, flags, dest)));
    }
    if held.kind == Kind::Netlink {
        let dest = (header.name != 0 && header.name_len != 0).then_some((header.name, header.name_len));
        return Some(result(netlink::send(&held, header.buffers, flags, dest)));
    }
    // Unlike sendto's, an address of no length is none here.
    let dest = read_dest(if header.name_len == 0 { 0 } else { header.name }, header.name_len);
    Some(send(fd, header.buffers, flags as u32 as u64, dest))
}

pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> Option<i64> {
    let held = held(fd)?;
    let header = match read_header(msg) {
        Ok(header) => header,
        Err(errno) => return Some(-errno),
    };
    if !user_range_ok(msg, 56, true) {
        return Some(-EFAULT);
    }
    let received = match receive(&held, fd, header.buffers, flags as u32 as u64) {
        Ok(received) => received,
        Err(errno) => return Some(-errno),
    };
    let mut name_len = 0u32;
    if let (true, Some(from)) = (header.name != 0, received.from) {
        let raw = from.raw;
        let count = from.len.min(header.name_len as usize);
        if count > 0 && user_range_ok(header.name, count, true) {
            copy_to_user(header.name, &raw[..count]);
        }
        name_len = from.len as u32;
    }
    copy_to_user(msg + 8, &name_len.to_le_bytes());
    copy_to_user(msg + 40, &0u64.to_le_bytes()); // no control messages
    copy_to_user(msg + 48, &received.flags.to_le_bytes());
    Some(received.count as i64)
}

/// read/write/readv/writev: recv and send with no flags (and no address,
/// so a send must be connected). A read of nothing is 0 at once, as
/// `sock_read_iter`, where a recv of nothing waits for a packet.
pub fn read(fd: u64, buf: u64, count: u64) -> Option<i64> {
    let held = held(fd)?;
    if count == 0 {
        return Some(0);
    }
    Some(finish(receive(&held, fd, Buffers::Single(buf, count as usize), 0), 0, 0))
}

pub fn write(fd: u64, buf: u64, count: u64) -> Option<i64> {
    held(fd)?;
    Some(send(fd, Buffers::Single(buf, count as usize), 0, Ok(Dest::Connected)))
}

pub fn readv(fd: u64, iov: u64, count: u64) -> Option<i64> {
    let held = held(fd)?;
    if count > 1024 {
        return Some(-EINVAL);
    }
    let buffers = Buffers::Vector { ptr: iov, count: count as usize };
    match buffers.total() {
        Ok(0) => Some(0),
        Ok(_) => Some(finish(receive(&held, fd, buffers, 0), 0, 0)),
        Err(errno) => Some(-errno),
    }
}

pub fn writev(fd: u64, iov: u64, count: u64) -> Option<i64> {
    held(fd)?;
    if count > 1024 {
        return Some(-EINVAL);
    }
    Some(send(fd, Buffers::Vector { ptr: iov, count: count as usize }, 0, Ok(Dest::Connected)))
}

// ------------------------------------------------------------------
// poll, FIONREAD.
// ------------------------------------------------------------------

/// As `datagram_poll`: readable with a packet waiting (or the receiving
/// side shut), an error is POLLERR, both sides shut is POLLHUP, and it's
/// always writable.
pub fn poll_status(sock: &Sock) -> PollStatus {
    let mut state = sock.state.lock();
    if sock.kind == Kind::Tcp {
        return tcp::poll_status(&mut state);
    }
    let mut status = PollStatus { events: state.events, ..PollStatus::default() };
    status.error = state.error != 0;
    status.readable = !state.queue.is_empty();
    if state.shutdown & RCV_SHUTDOWN != 0 {
        status.read_hung_up = true;
        status.readable = true;
    }
    status.hung_up = state.shutdown == SHUTDOWN_MASK;
    status.writable = true;
    status
}

pub fn channel_of(sock: &Sock) -> Channel {
    sock.channel()
}

/// FIONREAD (SIOCINQ): the next packet's length, or for TCP all there is.
pub fn bytes_ready(sock: &Sock) -> Result<usize, i64> {
    let mut state = sock.state.lock();
    if sock.kind == Kind::Tcp {
        return tcp::bytes_ready(&mut state);
    }
    Ok(state.queue.front().map_or(0, |packet| packet.data.len()))
}

/// SIOCOUTQ: what's been sent and not acknowledged. Other than TCP's,
/// packets are gone once sent.
pub fn bytes_unsent(sock: &Sock) -> Result<usize, i64> {
    let mut state = sock.state.lock();
    if sock.kind == Kind::Tcp { tcp::bytes_unsent(&mut state) } else { Ok(0) }
}

// ------------------------------------------------------------------
// Packets coming in (from the network thread).
// ------------------------------------------------------------------

/// Queue a copy of `data` on `sock`, if its receive buffer has room (as
/// `__sock_queue_rcv_skb`: dropped when what's queued already reaches
/// SO_RCVBUF; for UDP, as `__udp_enqueue_schedule_skb`: dropped when it
/// would go past it, unless nothing's queued). Whether it did.
pub(super) fn queue(sock: &Sock, data: &[u8], from: Name) -> bool {
    {
        let mut state = sock.state.lock();
        let size = data.len() + PACKET_OVERHEAD;
        let full = match sock.kind {
            Kind::Udp => state.queued != 0 && state.queued + size > state.rcvbuf,
            _ => state.queued >= state.rcvbuf,
        };
        if full {
            return false;
        }
        state.queued += size;
        state.queue.push_back(Datagram { data: data.to_vec(), from });
        state.events.input += 1;
    }
    scheduler::wake(sock.channel());
    true
}

/// Queue all of `packets`, whatever room there is.
pub(super) fn queue_all(sock: &Sock, packets: Vec<Vec<u8>>, from: Name) {
    {
        let mut state = sock.state.lock();
        for data in packets {
            state.queued += data.len() + PACKET_OVERHEAD;
            state.queue.push_back(Datagram { data, from });
        }
        state.events.input += 1;
    }
    scheduler::wake(sock.channel());
}

/// /proc/net/udp and /proc/net/raw. An unconnected socket is in state 7
/// (Linux's TCP_CLOSE), a connected one in 1.
pub fn proc_datagrams(kind: Kind) -> String {
    let mut out = String::from("   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops            \n");
    for sock in all_sockets() {
        let state = sock.state.lock();
        let port = if kind == Kind::Raw { sock.protocol } else { state.port };
        if sock.kind != kind || port == 0 {
            continue;
        }
        let peer = state.peer.unwrap_or((super::ANY, 0));
        let _ = writeln!(
            out,
            "{port:5}: {} {} {:02X} {:08X}:{:08X} 00:00000000 00000000     0        0 0 2 0000000000000000 0",
            proc_end(state.rcv_saddr, port), proc_end(peer.0, peer.1), if state.peer.is_some() { 1 } else { 7 }, 0, state.queued
        );
    }
    out
}

/// An address and port as /proc/net has them: the address as a
/// little-endian machine reads it.
fn proc_end(ip: Ip, port: u16) -> String {
    format!("{:08X}:{port:04X}", u32::from_le_bytes(ip))
}

/// /proc/net/tcp: listeners, then the others.
pub fn proc_tcp() -> String {
    let mut out = String::from("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode                                                     \n");
    let mut sockets = all_sockets();
    sockets.retain(|sock| sock.kind == Kind::Tcp);
    sockets.sort_by_key(|sock| sock.state.lock().tcp.as_ref().is_none_or(|tcb| tcb.phase != tcp::Phase::Listen));
    let mut line = 0;
    for sock in sockets {
        let mut state = sock.state.lock();
        let Some((phase, unsent, unread)) = tcp::proc_state(&mut state) else { continue };
        let peer = state.peer.unwrap_or((super::ANY, 0));
        let _ = writeln!(
            out,
            "{line:4}: {} {} {:02X} {unsent:08X}:{unread:08X} 00:00000000 00000000     0        0 0 1 0000000000000000 100 0 0 10 0",
            proc_end(state.rcv_saddr, state.port), proc_end(peer.0, peer.1), phase as u8
        );
        line += 1;
    }
    out
}

/// Every raw socket of `protocol` that matches gets the whole packet, as
/// `raw_v4_input` (and `raw_v4_match`): not one connected elsewhere or
/// bound to another address, nor a raw ICMP socket filtering the type
/// out. True if any did.
pub fn deliver_raw(packet: &[u8], protocol: u8, src: Ip, dst: Ip, device: u32) -> bool {
    let sockets = all_sockets();
    let mut delivered = false;
    for sock in &sockets {
        if sock.kind != Kind::Raw || sock.protocol != protocol as u16 {
            continue;
        }
        let wanted = {
            let state = sock.state.lock();
            let peer_ok = state.peer.is_none_or(|(peer, _)| peer == src);
            let bound_ok = state.rcv_saddr == super::ANY || state.rcv_saddr == dst;
            let ihl = (packet[0] & 0x0F) as usize * 4;
            let filtered = protocol == super::PROTO_ICMP
                && packet.get(ihl).is_some_and(|&kind| kind < 32 && state.filter & (1 << kind) != 0);
            peer_ok && bound_ok && !filtered && state.hears(device)
        };
        if wanted {
            delivered = true;
            queue(sock, packet, Name::inet(src, 0));
        }
    }
    delivered
}

/// An echo reply goes to the ping socket whose identifier it carries (and
/// that isn't bound to another address), as `ping_lookup`.
pub fn deliver_echo_reply(icmp: &[u8], src: Ip, dst: Ip, device: u32) {
    let ident = u16::from_be_bytes([icmp[4], icmp[5]]);
    let sockets = all_sockets();
    for sock in &sockets {
        if sock.kind != Kind::Ping {
            continue;
        }
        let matches = {
            let state = sock.state.lock();
            state.port == ident && state.hears(device) && (state.rcv_saddr == super::ANY || state.rcv_saddr == dst)
        };
        if matches {
            queue(sock, icmp, Name::inet(src, 0));
            return;
        }
    }
}

/// The UDP socket a datagram from `src` to `dst` (each with its port) is
/// for, as `__udp4_lib_lookup`. One bound to the very address comes
/// before one on 0.0.0.0, and then the one connected to the sender, then
/// the latest bound. Unconnected sockets with SO_REUSEPORT share the
/// datagrams out by the sender's address and port instead.
fn udp_lookup(src: (Ip, u16), dst: (Ip, u16), device: u32) -> Option<Arc<Sock>> {
    let mut best: Option<((bool, u8, u64), Arc<Sock>)> = None;
    let mut group: Vec<((bool, u8), u64, Arc<Sock>)> = Vec::new();
    let sockets = all_sockets();
    for sock in sockets {
        if sock.kind != Kind::Udp {
            continue;
        }
        let (rank, bound_at, shares) = {
            let state = sock.state.lock();
            if state.port != dst.1 || !state.hears(device) || !(state.rcv_saddr == super::ANY || state.rcv_saddr == dst.0) {
                continue;
            }
            // Connected to port 0 is to any port of that address.
            let connected = match state.peer {
                None => 0,
                Some((ip, port)) if ip == src.0 && (port == 0 || port == src.1) => 1 + (port != 0) as u8,
                Some(_) => continue,
            };
            let rank = connected + (state.device != 0) as u8;
            ((state.rcv_saddr == dst.0, rank), state.bound_at, state.reuse_port && connected == 0)
        };
        if shares {
            group.push((rank, bound_at, sock.clone()));
        }
        let score = (rank.0, rank.1, bound_at);
        if best.as_ref().is_none_or(|(top, _)| score > *top) {
            best = Some((score, sock));
        }
    }
    let ((exact, connected, bound_at), sock) = best?;
    if group.iter().any(|(_, at, _)| *at == bound_at) {
        group.retain(|(rank, _, _)| *rank == (exact, connected));
        group.sort_unstable_by_key(|(_, at, _)| *at);
        let index = flow_hash(src, dst) as u64 * group.len() as u64 >> 32;
        return Some(group.swap_remove(index as usize).2);
    }
    Some(sock)
}

/// A hash of a datagram's two ends, spread over all 32 bits.
pub(super) fn flow_hash(src: (Ip, u16), dst: (Ip, u16)) -> u32 {
    let mut hash = u32::from_be_bytes(src.0) as u64;
    for part in [src.1 as u64, u32::from_be_bytes(dst.0) as u64, dst.1 as u64] {
        hash = (hash ^ part).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        hash ^= hash >> 32;
    }
    hash as u32
}

/// Hand a UDP datagram (checked, `data` without its header) to the
/// socket it's for, or a broadcast one to every socket it matches, as
/// `__udp4_lib_rcv`. False if there's none.
pub fn deliver_udp(data: &[u8], src: (Ip, u16), dst: (Ip, u16), broadcast: bool, device: u32) -> bool {
    if !broadcast {
        let Some(sock) = udp_lookup(src, dst, device) else { return false };
        queue(&sock, data, Name::inet(src.0, src.1));
        return true;
    }
    let sockets = all_sockets();
    let mut delivered = false;
    for sock in &sockets {
        let wanted = sock.kind == Kind::Udp && {
            let state = sock.state.lock();
            state.port == dst.1
                && state.hears(device)
                && (state.rcv_saddr == super::ANY || state.rcv_saddr == dst.0)
                && state.peer.is_none_or(|(ip, port)| ip == src.0 && (port == 0 || port == src.1))
        };
        if wanted {
            delivered = true;
            queue(sock, data, Name::inet(src.0, src.1));
        }
    }
    delivered
}

/// What an ICMP error means to a program, and whether it won't go away by
/// itself (icmp_err_convert); None for messages that aren't errors.
pub fn icmp_errno(kind: u8, code: u8) -> Option<(i64, bool)> {
    Some(match (kind, code) {
        (3, 0) => (ENETUNREACH, false),
        (3, 1) => (EHOSTUNREACH, false),
        (3, 2) => (ENOPROTOOPT, true),
        (3, 3) => (ECONNREFUSED, true),
        (3, 4) => (EMSGSIZE, true),
        (3, 5) => (EOPNOTSUPP, false),
        (3, 6) | (3, 9) => (ENETUNREACH, true),
        (3, 7) => (EHOSTDOWN, true),
        (3, 8) => (ENONET, true),
        (3, 10) | (3, 13..=15) => (EHOSTUNREACH, true),
        (3, 11) => (ENETUNREACH, false),
        (3, 12) | (11, 0) => (EHOSTUNREACH, false),
        (12, _) => (EPROTO, true),
        _ => return None,
    })
}

/// An ICMP error came back about a datagram a UDP socket sent from `src`
/// to `dst`, as `udp_err`: a connected socket is told about the errors
/// that won't go away by themselves, one with IP_RECVERR about all of
/// them, by its next call (and poll's POLLERR).
pub fn udp_error(errno: i64, hard: bool, src: (Ip, u16), dst: (Ip, u16), device: u32) {
    // The socket that would hear from the other end.
    let Some(sock) = udp_lookup(dst, src, device) else { return };
    {
        let mut state = sock.state.lock();
        if errno == EMSGSIZE && state.pmtu_discover == IP_PMTUDISC_DONT {
            return;
        }
        if !state.receive_errors && !(hard && state.peer.is_some()) {
            return;
        }
        state.error = errno;
        state.events.input += 1;
    }
    scheduler::wake(sock.channel());
}
