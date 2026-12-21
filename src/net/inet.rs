// ============================================================
// net/inet.rs
// IPv4 sockets (AF_INET), as Linux has them (net/ipv4/af_inet.c, raw.c,
// ping.c, ip_sockglue.c, datagram.c). Two kinds so far:
//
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
// UDP and TCP aren't there yet: SOCK_DGRAM and SOCK_STREAM for them are
// EPROTONOSUPPORT.
//
// The rules of socket.rs hold here too: the heap only under the kernel's
// page table, user memory only outside it, through stack buffers.
// ============================================================

use super::Ip;
use crate::file::{self, EventCounts, PollStatus};
use crate::linux::kernel;
use crate::scheduler::{self, with_kernel_page_table, Channel};
use crate::socket::{blocking, nonblocking, read_header, write_address, Buffers};
use crate::syscall::{copy_from_user, copy_to_user, user_range_ok};
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Mutex;

const EAGAIN: i64 = 11;
const EACCES: i64 = 13;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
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
const ENOTCONN: i64 = 107;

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
const IPPROTO_UDPLITE: i32 = 136;
const IPPROTO_RAW: i32 = 255;
const IPPROTO_MPTCP: i32 = 262;
const IPPROTO_MAX: i32 = 263;

const MSG_OOB: u64 = 0x1;
const MSG_PEEK: u64 = 0x2;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_ERRQUEUE: u64 = 0x2000;

const SOL_SOCKET: i32 = 1;
const SOL_IP: i32 = 0;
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
const SO_PRIORITY: u64 = 12;
const SO_LINGER: u64 = 13;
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

/// Socket options that are kept and read back, and change nothing.
const KEPT_SOCKET: [u64; 8] = [SO_REUSEADDR, SO_DONTROUTE, SO_KEEPALIVE, SO_OOBINLINE, SO_PRIORITY, SO_RCVLOWAT, SO_SNDLOWAT, SO_TIMESTAMP];
const KEPT_IP: [u64; 7] = [IP_PKTINFO, IP_MTU_DISCOVER, IP_RECVERR, IP_RECVTTL, IP_RECVTOS, IP_MULTICAST_TTL, IP_MULTICAST_LOOP];

/// net.core.rmem_default/wmem_default and their maximums, as socket.rs.
const BUFFER_DEFAULT: usize = 212_992;
const BUFFER_MAX: usize = 212_992;
const SNDBUF_MIN: usize = 4608;
const RCVBUF_MIN: usize = 2304;
/// What a queued packet costs besides its bytes (roughly an sk_buff's).
const PACKET_OVERHEAD: usize = 256;

const RCV_SHUTDOWN: u8 = 1;
const SHUTDOWN_MASK: u8 = 3;

const ICMP_ECHO: u8 = 8;
const ICMP_EXT_ECHO: u8 = 42;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Raw,
    Ping,
}

/// One packet waiting in a socket's queue.
struct Datagram {
    data: Vec<u8>,
    from: Ip,
}

struct State {
    queue: VecDeque<Datagram>,
    /// What the queue holds, as it counts against SO_RCVBUF.
    queued: usize,
    /// The address bound to (inet_rcv_saddr), and the source address to
    /// send from (inet_saddr; 0 for a broadcast or multicast bind).
    rcv_saddr: Ip,
    saddr: Ip,
    /// A ping socket's identifier (its "port"; 0 until bound).
    ident: u16,
    /// The address connected to, if any.
    peer: Option<Ip>,
    shutdown: u8,
    error: i64,
    rcvbuf: usize,
    sndbuf: usize,
    broadcast: bool,
    /// IP_TTL: -1 for the default.
    ttl: i32,
    tos: u8,
    hdrincl: bool,
    /// ICMP_FILTER: ICMP types (below 32) a raw ICMP socket doesn't get.
    filter: u32,
    kept_socket: [i32; 8],
    kept_ip: [i32; 7],
    events: EventCounts,
}

pub struct Sock {
    kind: Kind,
    /// The protocol (a raw socket's inet_num; ICMP for a ping socket).
    protocol: u16,
    state: Mutex<State>,
}

impl Sock {
    fn new(kind: Kind, protocol: u16) -> Sock {
        Sock {
            kind,
            protocol,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                queued: 0,
                rcv_saddr: super::ANY,
                saddr: super::ANY,
                ident: 0,
                peer: None,
                shutdown: 0,
                error: 0,
                rcvbuf: BUFFER_DEFAULT,
                sndbuf: BUFFER_DEFAULT,
                broadcast: false,
                ttl: -1,
                tos: 0,
                hdrincl: protocol as i32 == IPPROTO_RAW,
                filter: 0,
                // SO_REUSEADDR starts on for raw and ping sockets, as
                // their INET_PROTOSW_REUSE entries have it.
                kept_socket: [1, 0, 0, 0, 0, 0, 0, 0],
                kept_ip: [0; 7],
                events: EventCounts::default(),
            }),
        }
    }

    fn channel(&self) -> Channel {
        self as *const Sock as Channel
    }
}

/// Every IPv4 socket, for handing packets out.
static SOCKETS: Mutex<Vec<Weak<Sock>>> = Mutex::new(Vec::new());

/// The socket behind a descriptor, held by a syscall: made and dropped
/// under the kernel's page table.
struct Held {
    sock: Option<Arc<Sock>>,
    kind: Kind,
    protocol: u16,
}

impl Held {
    fn sock(&self) -> &Arc<Sock> {
        self.sock.as_ref().unwrap()
    }

    fn channel(&self) -> Channel {
        Arc::as_ptr(self.sock()) as Channel
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        with_kernel_page_table(|| f(&mut self.sock().state.lock()))
    }

    fn wake(&self) {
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
        let (kind, protocol) = (sock.kind, sock.protocol);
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
        // TCP (and MPTCP) and UDP (and UDP-Lite) are Linux's, not yet
        // Velora's.
        SOCK_STREAM if matches!(protocol, IPPROTO_IP | IPPROTO_TCP | IPPROTO_MPTCP) => Err(EPROTONOSUPPORT),
        SOCK_DGRAM if matches!(protocol, IPPROTO_IP | IPPROTO_UDP | IPPROTO_UDPLITE) => Err(EPROTONOSUPPORT),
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
        let sock = Arc::new(Sock::new(kind, protocol));
        SOCKETS.lock().retain(|weak| weak.strong_count() > 0);
        SOCKETS.lock().push(Arc::downgrade(&sock));
        let handle = file::inet_socket(sock, flags);
        scheduler::fd_install(handle, flags & SOCK_CLOEXEC != 0, 0).ok_or(EMFILE).map(|fd| fd as i64)
    })
}

/// socketpair(AF_INET, ...): IPv4 sockets can't be made in pairs
/// (EOPNOTSUPP), once the type and protocol have passed as `socket`'s.
pub fn socketpair(kind: u64, protocol: u64) -> i64 {
    match kind_of(kind as u32 as u64, protocol) {
        Ok(_) => -EOPNOTSUPP,
        // TCP and UDP would be made on Linux, then refused.
        Err(EPROTONOSUPPORT) if is_tcp_or_udp(kind, protocol) => -EOPNOTSUPP,
        Err(errno) => -errno,
    }
}

fn is_tcp_or_udp(kind: u64, protocol: u64) -> bool {
    let protocol = protocol as i32;
    match kind as u32 as u64 & SOCK_TYPE_MASK {
        SOCK_STREAM => matches!(protocol, IPPROTO_IP | IPPROTO_TCP | IPPROTO_MPTCP),
        SOCK_DGRAM => matches!(protocol, IPPROTO_IP | IPPROTO_UDP | IPPROTO_UDPLITE),
        _ => false,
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
                state.ident == ident && !(reuse && state.kept_socket[0] != 0)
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

/// Give a ping socket an identifier if it has none (inet_autobind).
fn autobind(held: &Held) -> Result<(), i64> {
    if held.kind != Kind::Ping {
        return Ok(());
    }
    with_kernel_page_table(|| {
        let sock = held.sock();
        if sock.state.lock().ident != 0 {
            return Ok(());
        }
        let reuse = sock.state.lock().kept_socket[0] != 0;
        let ident = ping_ident(sock, 0, reuse).map_err(|_| EAGAIN)?;
        sock.state.lock().ident = ident;
        Ok(())
    })
}

/// bind(fd, addr, len) on an IPv4 socket, as `raw_bind` and `ping_bind`.
pub fn bind(fd: u64, addr: u64, len: u64) -> Option<i64> {
    let held = held(fd)?;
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
        Kind::Ping => {
            if family != AF_INET && !(family == AF_UNSPEC && any) {
                Err(EAFNOSUPPORT)
            } else if !any && (special || !local) {
                Err(EADDRNOTAVAIL)
            } else {
                with_kernel_page_table(|| {
                    let sock = held.sock();
                    if sock.state.lock().ident != 0 {
                        return Err(EINVAL);
                    }
                    let reuse = sock.state.lock().kept_socket[0] != 0;
                    let ident = ping_ident(sock, port, reuse)?;
                    let mut state = sock.state.lock();
                    state.ident = ident;
                    state.rcv_saddr = ip;
                    state.saddr = ip;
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
    let len_i = len as i32;
    if len_i >= 2 && user_range_ok(addr, 2, false) {
        let mut family = [0u8; 2];
        copy_from_user(addr, &mut family);
        if u16::from_le_bytes(family) == AF_UNSPEC {
            held.with(|state| {
                state.peer = None;
                if state.rcv_saddr == super::ANY {
                    state.saddr = super::ANY;
                }
            });
            return Some(0);
        }
    } else if len_i < 2 {
        return Some(-EINVAL);
    }
    let (family, _port, ip) = match read_sockaddr(addr, len) {
        Ok(found) => found,
        Err(errno) => return Some(-errno),
    };
    if family != AF_INET {
        return Some(-EAFNOSUPPORT);
    }
    if let Err(errno) = autobind(&held) {
        return Some(-errno);
    }
    let route = match with_kernel_page_table(|| super::route(ip)) {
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
        state.peer = Some(route.dst);
        Ok(0)
    })))
}

/// getsockname / getpeername: the address bound to (or the source
/// address), with a ping socket's identifier or a raw socket's protocol
/// as the port, as `inet_getname`; the peer, ENOTCONN without one.
pub fn name(fd: u64, addr: u64, len_ptr: u64, peer: bool) -> Option<i64> {
    let held = held(fd)?;
    let protocol = held.protocol;
    let kind = held.kind;
    let answer = held.with(|state| {
        if peer {
            return state.peer.map(|ip| sockaddr(0, ip)).ok_or(ENOTCONN);
        }
        let ip = if state.rcv_saddr != super::ANY { state.rcv_saddr } else { state.saddr };
        let port = if kind == Kind::Ping { state.ident } else { protocol };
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

/// listen and accept: not for datagram sockets (EOPNOTSUPP).
pub fn listen(fd: u64) -> Option<i64> {
    held(fd).map(|_| -EOPNOTSUPP)
}

pub fn accept(fd: u64) -> Option<i64> {
    held(fd).map(|_| -EOPNOTSUPP)
}

/// shutdown(fd, how), as `inet_shutdown`: EINVAL for a bad `how`; on a
/// socket that isn't connected it's ENOTCONN, but takes effect anyway.
pub fn shutdown(fd: u64, how: u64) -> Option<i64> {
    let held = held(fd)?;
    let how = how as i32;
    if !(0..=2).contains(&how) {
        return Some(-EINVAL);
    }
    let flags = (how + 1) as u8 & SHUTDOWN_MASK;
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
                    SO_TYPE => int(if kind == Kind::Raw { SOCK_RAW } else { SOCK_DGRAM } as i64),
                    SO_PROTOCOL => int(protocol as i64),
                    SO_DOMAIN => int(AF_INET as i64),
                    SO_ERROR => int(core::mem::take(&mut state.error)),
                    SO_BROADCAST => int(state.broadcast as i64),
                    SO_SNDBUF => int(state.sndbuf as i64),
                    SO_RCVBUF => int(state.rcvbuf as i64),
                    SO_ACCEPTCONN => int(0),
                    SO_LINGER | SO_RCVTIMEO | SO_SNDTIMEO => [0u8; 16],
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
            SOL_IP => {
                let v = match name {
                    IP_TTL => if state.ttl < 0 { super::DEFAULT_TTL as i32 } else { state.ttl },
                    IP_TOS => state.tos as i32,
                    IP_HDRINCL => state.hdrincl as i32,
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
    if level == SOL_SOCKET && matches!(name, SO_RCVTIMEO | SO_SNDTIMEO | SO_LINGER) {
        return Some(if user_range_ok(value, len as usize, false) { 0 } else { -EFAULT });
    }
    // An int, or for an IP option a single byte will do.
    let need = if level == SOL_IP { 1 } else { 4 };
    if (len as usize) < need {
        return Some(if level == SOL_SOCKET || level == SOL_IP { -EINVAL } else { -ENOPROTOOPT });
    }
    let count = (len as usize).min(4);
    if !user_range_ok(value, count, false) {
        return Some(-EFAULT);
    }
    let mut raw = [0u8; 4];
    copy_from_user(value, &mut raw[..count]);
    let int = if count >= 4 { i32::from_le_bytes(raw) } else { raw[0] as i32 };
    Some(result(held.with(|state| {
        match level {
            SOL_SOCKET => match name {
                SO_BROADCAST => state.broadcast = int != 0,
                SO_SNDBUF => state.sndbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(SNDBUF_MIN),
                SO_RCVBUF => state.rcvbuf = ((int.max(0) as usize).min(BUFFER_MAX) * 2).max(RCVBUF_MIN),
                other => match KEPT_SOCKET.iter().position(|&o| o == other) {
                    Some(slot) => state.kept_socket[slot] = if other == SO_REUSEADDR { (int != 0) as i32 } else { int },
                    None => return Err(ENOPROTOOPT),
                },
            },
            SOL_IP => match name {
                IP_TTL => {
                    if int != -1 && !(1..=255).contains(&int) {
                        return Err(EINVAL);
                    }
                    state.ttl = int;
                }
                IP_TOS => state.tos = int as u8,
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
            _ => return Err(ENOPROTOOPT),
        }
        Ok(0)
    })))
}

// ------------------------------------------------------------------
// Sending.
// ------------------------------------------------------------------

/// Where a send goes: the address given, or the one connected to.
enum Dest {
    Given { family: u16, ip: Ip },
    Connected,
}

/// Read a send's destination: none (`len` 0) means the connected one.
fn read_dest(addr: u64, len: u64) -> Result<Dest, i64> {
    if addr == 0 || len == 0 {
        return Ok(Dest::Connected);
    }
    let (family, _, ip) = read_sockaddr(addr, len)?;
    Ok(Dest::Given { family, ip })
}

fn send(fd: u64, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> i64 {
    let Some(held) = held(fd) else { return -ENOTSOCK };
    result(send_inner(&held, buffers, flags, dest))
}

/// raw_sendmsg and ping_v4_sendmsg.
fn send_inner(held: &Held, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> Result<i64, i64> {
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
        Dest::Given { family, ip } => {
            // A raw socket takes AF_UNSPEC as AF_INET, a ping socket
            // doesn't.
            if family != AF_INET && !(held.kind == Kind::Raw && family == AF_UNSPEC) {
                return Err(EAFNOSUPPORT);
            }
            ip
        }
        Dest::Connected => held.with(|state| state.peer).ok_or(EDESTADDRREQ)?,
    };
    let route = with_kernel_page_table(|| super::route(dst))?;
    let (src, ttl, tos, ident, hdrincl) = held.with(|state| {
        let src = if state.saddr != super::ANY { state.saddr } else { route.src };
        let ttl = if state.ttl < 0 { super::DEFAULT_TTL } else { state.ttl as u8 };
        (src, ttl, state.tos, state.ident, state.hdrincl)
    });
    if route.broadcast && !held.with(|state| state.broadcast) {
        return Err(EACCES);
    }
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
            super::send(&route, src, protocol, ttl, tos, true, &data)
        } else if hdrincl {
            send_with_header(&route, src, data)
        } else {
            super::send(&route, src, protocol, ttl, tos, true, &data)
        };
        outcome
    });
    sent.map(|()| len as i64)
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

struct Received {
    count: usize,
    flags: u32,
    from: Ip,
}

/// raw_recvmsg and ping_recvmsg: the next packet, as much as fits; the
/// rest is dropped (MSG_TRUNC in the flags). With MSG_TRUNC asked for, a
/// raw socket says how long it really was.
fn receive(held: &Held, fd: u64, buffers: Buffers, flags: u64) -> Result<Received, i64> {
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    if flags & MSG_ERRQUEUE != 0 {
        return Err(EAGAIN); // no errors are queued
    }
    let room = buffers.total()?;
    let nonblock = flags & MSG_DONTWAIT != 0 || nonblocking(fd);
    let channel = held.channel();
    let packet = blocking(&[channel], nonblock, || {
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
            if state.shutdown & RCV_SHUTDOWN != 0 {
                return Some(Ok(None));
            }
            None
        })
    })?;
    let Some(packet) = packet else {
        return Ok(Received { count: 0, flags: 0, from: super::ANY });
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
    let count = if truncated && held.kind == Kind::Raw && flags & MSG_TRUNC != 0 { len } else { len.min(room) };
    Ok(Received { count, flags: if truncated { MSG_TRUNC as u32 } else { 0 }, from })
}

fn finish(received: Result<Received, i64>, addr: u64, len_ptr: u64) -> i64 {
    match received {
        Ok(received) => {
            if addr != 0 {
                if let Err(errno) = write_address(addr, len_ptr, &sockaddr(0, received.from)) {
                    return -errno;
                }
            }
            received.count as i64
        }
        Err(errno) => -errno,
    }
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addr_len: u64) -> Option<i64> {
    held(fd)?;
    Some(send(fd, Buffers::Single(buf, len as usize), flags as u32 as u64, read_dest(addr, addr_len)))
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, len_ptr: u64) -> Option<i64> {
    let held = held(fd)?;
    let received = receive(&held, fd, Buffers::Single(buf, len as usize), flags as u32 as u64);
    Some(finish(received, addr, len_ptr))
}

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> Option<i64> {
    held(fd)?;
    let header = match read_header(msg) {
        Ok(header) => header,
        Err(errno) => return Some(-errno),
    };
    let dest = read_dest(header.name, header.name_len);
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
    if header.name != 0 {
        let raw = sockaddr(0, received.from);
        let count = 16.min(header.name_len as usize);
        if count > 0 && user_range_ok(header.name, count, true) {
            copy_to_user(header.name, &raw[..count]);
        }
        name_len = 16;
    }
    copy_to_user(msg + 8, &name_len.to_le_bytes());
    copy_to_user(msg + 40, &0u64.to_le_bytes()); // no control messages
    copy_to_user(msg + 48, &received.flags.to_le_bytes());
    Some(received.count as i64)
}

/// read/write/readv/writev: recv and send with no flags (and no address,
/// so a send must be connected).
pub fn read(fd: u64, buf: u64, count: u64) -> Option<i64> {
    let held = held(fd)?;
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
    Some(finish(receive(&held, fd, Buffers::Vector { ptr: iov, count: count as usize }, 0), 0, 0))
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
    let state = sock.state.lock();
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

/// FIONREAD (SIOCINQ): the next packet's length.
pub fn bytes_ready(sock: &Sock) -> usize {
    sock.state.lock().queue.front().map_or(0, |packet| packet.data.len())
}

// ------------------------------------------------------------------
// Packets coming in (from the network thread).
// ------------------------------------------------------------------

/// Queue a copy of `data` on `sock`, if its receive buffer has room (as
/// `__sock_queue_rcv_skb`: dropped when what's queued already reaches
/// SO_RCVBUF).
fn queue(sock: &Sock, data: &[u8], from: Ip) {
    {
        let mut state = sock.state.lock();
        if state.queued >= state.rcvbuf {
            return;
        }
        state.queued += data.len() + PACKET_OVERHEAD;
        state.queue.push_back(Datagram { data: data.to_vec(), from });
        state.events.input += 1;
    }
    scheduler::wake(sock.channel());
}

/// Every raw socket of `protocol` that matches gets the whole packet, as
/// `raw_v4_input` (and `raw_v4_match`): not one connected elsewhere or
/// bound to another address, nor a raw ICMP socket filtering the type
/// out. True if any did.
pub fn deliver_raw(packet: &[u8], protocol: u8, src: Ip, dst: Ip) -> bool {
    let sockets: Vec<Arc<Sock>> = SOCKETS.lock().iter().filter_map(Weak::upgrade).collect();
    let mut delivered = false;
    for sock in &sockets {
        if sock.kind != Kind::Raw || sock.protocol != protocol as u16 {
            continue;
        }
        let wanted = {
            let state = sock.state.lock();
            let peer_ok = state.peer.is_none_or(|peer| peer == src);
            let bound_ok = state.rcv_saddr == super::ANY || state.rcv_saddr == dst;
            let ihl = (packet[0] & 0x0F) as usize * 4;
            let filtered = protocol == super::PROTO_ICMP
                && packet.get(ihl).is_some_and(|&kind| kind < 32 && state.filter & (1 << kind) != 0);
            peer_ok && bound_ok && !filtered
        };
        if wanted {
            delivered = true;
            queue(sock, packet, src);
        }
    }
    delivered
}

/// An echo reply goes to the ping socket whose identifier it carries (and
/// that isn't bound to another address), as `ping_lookup`.
pub fn deliver_echo_reply(icmp: &[u8], src: Ip, dst: Ip) {
    let ident = u16::from_be_bytes([icmp[4], icmp[5]]);
    let sockets: Vec<Arc<Sock>> = SOCKETS.lock().iter().filter_map(Weak::upgrade).collect();
    for sock in &sockets {
        if sock.kind != Kind::Ping {
            continue;
        }
        let matches = {
            let state = sock.state.lock();
            state.ident == ident && (state.rcv_saddr == super::ANY || state.rcv_saddr == dst)
        };
        if matches {
            queue(sock, icmp, src);
            return;
        }
    }
}
