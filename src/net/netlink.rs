// ============================================================
// net/netlink.rs
// Netlink sockets (AF_NETLINK) for NETLINK_ROUTE, as Linux's
// net/netlink/af_netlink.c, net/core/rtnetlink.c and the IPv4 parts under
// it: how `ip`, getifaddrs() and if_nameindex() ask about interfaces,
// addresses, routes and neighbours, change them, and hear of changes.
// What they're about is kept in iface.rs and mod.rs; this only reads the
// requests and writes the answers.
//
// A request is answered while it's being sent: what `send` returns to
// finds the whole answer queued. A list ("dump") is queued in pieces small
// enough for any reader's buffer.
//
// They're inet.rs `Sock`s of `Kind::Netlink`, and share its queue, waiting
// and common options. Not there, and refused: other netlink protocols,
// making and deleting interfaces, renaming them or changing their hardware
// address, addresses with a far end or that expire, other routing tables
// than main, several gateways to a route, route metrics (mtu and the
// like), and rules other than the three there always are.
// ============================================================

use crate::error::Error;
use crate::personality::linux::errno::{EADDRINUSE, EADDRNOTAVAIL, EBUSY, ECONNREFUSED, EEXIST, EFAULT, EINVAL, EMSGSIZE, ENOBUFS, ENODATA, ENODEV, ENOENT, ENOPROTOOPT, EOPNOTSUPP, ESRCH};
use crate::cred;
use super::iface::{self, Address, Device, Entry, Mode, Wanted, LO};
use super::inet::{self, Held, Kind, Name, Sock, State};
use super::{Ip, Neighbour, ANY};
use crate::scheduler::{self, with_kernel_page_table};
use crate::socket::Buffers;
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const AF_NETLINK: u16 = 16;
const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;
const MSG_OOB: u64 = 1;

/// struct sockaddr_nl, struct nlmsghdr.
const ADDRESS: usize = 12;
const HEADER: usize = 16;
/// The most one piece of a list holds: less than any reader's buffer.
const PIECE: usize = 3584;

// Flags of a request (NLM_F_*). The last four mean one thing for a request
// for something and another for one that makes something.
const REQUEST: u16 = 0x1;
const MULTI: u16 = 0x2;
const ACK: u16 = 0x4;
const FILTERED: u16 = 0x20;
const DUMP: u16 = 0x300;
const REPLACE: u16 = 0x100;
const EXCLUSIVE: u16 = 0x200;
const CREATE: u16 = 0x400;
const APPEND: u16 = 0x800;
/// ...and of an answer: only the request's header is in it.
const CAPPED: u16 = 0x100;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
/// Types below this are netlink's own.
const FIRST_TYPE: u16 = 16;

const NEW_LINK: u16 = 16;
const DEL_LINK: u16 = 17;
const GET_LINK: u16 = 18;
const SET_LINK: u16 = 19;
const NEW_ADDR: u16 = 20;
const DEL_ADDR: u16 = 21;
const GET_ADDR: u16 = 22;
const NEW_ROUTE: u16 = 24;
const DEL_ROUTE: u16 = 25;
const GET_ROUTE: u16 = 26;
const NEW_NEIGH: u16 = 28;
const DEL_NEIGH: u16 = 29;
const GET_NEIGH: u16 = 30;
const NEW_RULE: u16 = 32;
const GET_RULE: u16 = 34;

/// Groups of listeners (RTNLGRP_*).
const GROUP_LINK: u32 = 1;
const GROUP_NEIGH: u32 = 3;
const GROUP_ADDR: u32 = 5;
const GROUP_ROUTE: u32 = 7;
const GROUPS: u32 = 63;

// The attributes of each kind of message: IFLA_*, IFA_*, RTA_*, NDA_*,
// FRA_*.
const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_QDISC: u16 = 6;
const IFLA_STATS: u16 = 7;
const IFLA_MASTER: u16 = 10;
const IFLA_TXQLEN: u16 = 13;
const IFLA_OPERSTATE: u16 = 16;
const IFLA_LINKMODE: u16 = 17;
const IFLA_STATS64: u16 = 23;
const IFLA_GROUP: u16 = 27;
const IFLA_PROMISCUITY: u16 = 30;
const IFLA_NUM_TX_QUEUES: u16 = 31;
const IFLA_NUM_RX_QUEUES: u16 = 32;
const IFLA_CARRIER: u16 = 33;
const IFLA_MIN_MTU: u16 = 50;
const IFLA_MAX_MTU: u16 = 51;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;
const RTA_DST: u16 = 1;
const RTA_SRC: u16 = 2;
const RTA_IIF: u16 = 3;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RTA_METRICS: u16 = 8;
const RTA_MULTIPATH: u16 = 9;
const RTA_TABLE: u16 = 15;
const RTA_VIA: u16 = 18;
const RTA_NH_ID: u16 = 30;
const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;
const FRA_PRIORITY: u16 = 6;
const FRA_SUPPRESS_PREFIXLEN: u16 = 14;
const FRA_TABLE: u16 = 15;

const TABLE_UNSPEC: u32 = 0;
const TABLE_DEFAULT: u32 = 253;
const TABLE_MAIN: u32 = 254;
const TABLE_LOCAL: u32 = 255;
const MULTICAST: u8 = 5;
const TYPE_MAX: u8 = 11;
/// RTM_F_CLONED, RTM_F_PREFIX, RTM_F_LOOKUP_TABLE and RTNH_F_ONLINK.
const ROUTE_CLONED: u32 = 0x200;
const ROUTE_PREFIX: u32 = 0x800;
const ROUTE_LOOKUP_TABLE: u32 = 0x1000;
const ON_LINK: u32 = 4;
/// IFF_LOWER_UP.
const LOWER_UP: u32 = 0x10000;

const NUD_INCOMPLETE: u16 = 0x01;
const NUD_REACHABLE: u16 = 0x02;
const NUD_NOARP: u16 = 0x40;
const NUD_PERMANENT: u16 = 0x80;
/// The states in which the hardware address is known.
const NUD_VALID: u16 = 0xDE;

/// What a netlink socket has of its own.
#[derive(Clone, Copy, Default)]
pub struct Port {
    /// Its number (0 until bound), and the one it's connected to.
    pub number: u32,
    to: u32,
    to_groups: u32,
    /// The groups it listens to: bit n-1 for group n.
    groups: u64,
    /// Options: NETLINK_CAP_ACK, NETLINK_GET_STRICT_CHK, NETLINK_NO_ENOBUFS,
    /// and those that change nothing (NETLINK_BROADCAST_ERROR,
    /// NETLINK_LISTEN_ALL_NSID, NETLINK_EXT_ACK).
    short_errors: bool,
    strict: bool,
    lose_quietly: bool,
    kept: [bool; 3],
}

fn name_of(number: u32, groups: u32) -> Name {
    let mut raw = [0u8; 20];
    raw[0..2].copy_from_slice(&AF_NETLINK.to_le_bytes());
    raw[4..8].copy_from_slice(&number.to_le_bytes());
    raw[8..12].copy_from_slice(&groups.to_le_bytes());
    Name { raw, len: ADDRESS }
}

// ------------------------------------------------------------------
// The sockets.
// ------------------------------------------------------------------

/// Give the socket the number `wanted`, or (0) the process's id, or one
/// nobody has if that's taken. EADDRINUSE if `wanted` is.
fn take_number(sock: &Arc<Sock>, wanted: u32) -> Result<(), Error> {
    static CHOOSING: spin::Mutex<()> = spin::Mutex::new(());
    let _choosing = CHOOSING.lock();
    let taken = |number: u32| {
        inet::all_sockets().iter().any(|other| other.kind == Kind::Netlink && !Arc::ptr_eq(other, sock) && other.state.lock().port_nl.number == number)
    };
    let number = if wanted != 0 {
        if taken(wanted) {
            return Err(EADDRINUSE);
        }
        wanted
    } else {
        // From -4097 down, where no process id is.
        let mut number = scheduler::current_tgid() as u32;
        let mut next = -4097i32 as u32;
        while taken(number) {
            number = next;
            next -= 1;
        }
        number
    };
    sock.state.lock().port_nl.number = number;
    Ok(())
}

fn bind_any(held: &Held) -> Result<(), Error> {
    if held.with(|state| state.port_nl.number) != 0 {
        return Ok(());
    }
    with_kernel_page_table(|| take_number(held.sock(), 0))
}

/// A struct sockaddr_nl from the program: its number and groups.
fn read_address(ptr: u64, len: u64) -> Result<(u32, u32), Error> {
    if !(ADDRESS as i32..=128).contains(&(len as i32)) {
        return Err(EINVAL);
    }
    if !user_range_ok(ptr, ADDRESS, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; ADDRESS];
    copy_from_user(ptr, &mut raw);
    if u16::from_le_bytes([raw[0], raw[1]]) != AF_NETLINK {
        return Err(EINVAL);
    }
    Ok((u32_at(&raw, 4), u32_at(&raw, 8)))
}

pub(super) fn bind(held: &Held, addr: u64, len: u64) -> Result<i64, Error> {
    let (wanted, groups) = read_address(addr, len)?;
    let number = held.with(|state| state.port_nl.number);
    if number == 0 {
        with_kernel_page_table(|| take_number(held.sock(), wanted))?;
    } else if number != wanted {
        return Err(EINVAL);
    }
    // The first 32 groups; others joined by the option stay.
    held.with(|state| state.port_nl.groups = state.port_nl.groups & !0xFFFF_FFFF | groups as u64);
    Ok(0)
}

pub(super) fn connect(held: &Held, addr: u64, len: u64) -> Result<i64, Error> {
    if (len as i32) < 2 {
        return Err(EINVAL);
    }
    if !user_range_ok(addr, 2, false) {
        return Err(EFAULT);
    }
    let mut family = [0u8; 2];
    copy_from_user(addr, &mut family);
    let to = if family == [0; 2] { (0, 0) } else { read_address(addr, len)? };
    if family != [0; 2] {
        bind_any(held)?;
    }
    held.with(|state| (state.port_nl.to, state.port_nl.to_groups) = to);
    Ok(0)
}

pub(super) fn name(held: &Held, peer: bool) -> Name {
    let port = held.with(|state| state.port_nl);
    if peer { name_of(port.to, port.to_groups) } else { name_of(port.number, port.groups as u32) }
}

const ADD_MEMBERSHIP: u64 = 1;
const DROP_MEMBERSHIP: u64 = 2;
const BROADCAST_ERROR: u64 = 4;
const NO_ENOBUFS: u64 = 5;
const LISTEN_ALL_NSID: u64 = 8;
const LIST_MEMBERSHIPS: u64 = 9;
const CAP_ACK: u64 = 10;
const EXT_ACK: u64 = 11;
const GET_STRICT_CHK: u64 = 12;

fn option(port: &mut Port, name: u64) -> Result<&mut bool, Error> {
    Ok(match name {
        NO_ENOBUFS => &mut port.lose_quietly,
        CAP_ACK => &mut port.short_errors,
        GET_STRICT_CHK => &mut port.strict,
        BROADCAST_ERROR => &mut port.kept[0],
        LISTEN_ALL_NSID => &mut port.kept[1],
        EXT_ACK => &mut port.kept[2],
        _ => return Err(ENOPROTOOPT),
    })
}

pub(super) fn setsockopt(held: &Held, name: u64, value: u64, len: usize) -> Result<i64, Error> {
    let mut raw = [0u8; 4];
    if len >= 4 {
        if !user_range_ok(value, 4, false) {
            return Err(EFAULT);
        }
        copy_from_user(value, &mut raw);
    }
    let int = u32::from_le_bytes(raw);
    if matches!(name, ADD_MEMBERSHIP | DROP_MEMBERSHIP) {
        bind_any(held)?;
        if !(1..=GROUPS).contains(&int) {
            return Err(EINVAL);
        }
        let bit = 1u64 << (int - 1);
        held.with(|state| if name == ADD_MEMBERSHIP { state.port_nl.groups |= bit } else { state.port_nl.groups &= !bit });
        return Ok(0);
    }
    held.with(|state| option(&mut state.port_nl, name).map(|kept| *kept = int != 0))?;
    Ok(0)
}

pub(super) fn getsockopt(held: &Held, name: u64, value: u64, len_ptr: u64, room: usize) -> Result<i64, Error> {
    let (raw, len) = if name == LIST_MEMBERSHIPS {
        // As much as fits, and how much there is.
        (held.with(|state| state.port_nl.groups).to_le_bytes(), 8)
    } else {
        let on = held.with(|state| option(&mut state.port_nl, name).map(|kept| *kept))?;
        if room < 4 {
            return Err(EINVAL);
        }
        ((on as u64).to_le_bytes(), 4)
    };
    let count = room.min(len) & !3;
    if count > 0 {
        if !user_range_ok(value, count, true) {
            return Err(EFAULT);
        }
        copy_to_user(value, &raw[..count]);
    }
    copy_to_user(len_ptr, &(len as u32).to_le_bytes());
    Ok(0)
}

/// netlink_sendmsg: to the kernel, to another socket, or to a group.
pub(super) fn send(held: &Held, buffers: Buffers, flags: u64, dest: Option<(u64, u64)>) -> Result<i64, Error> {
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let len = buffers.total()?;
    if len == 0 {
        return Err(ENODATA);
    }
    let (to, groups) = match dest {
        Some((addr, len)) => read_address(addr, len)?,
        None => held.with(|state| (state.port_nl.to, state.port_nl.to_groups)),
    };
    bind_any(held)?;
    if len > held.with(|state| state.sndbuf) - 32 {
        return Err(EMSGSIZE);
    }
    let data = buffers.gather(0, len)?;
    with_kernel_page_table(|| {
        let data = data;
        let sock = held.sock();
        let from = sock.state.lock().port_nl.number;
        if groups != 0 {
            // Only the first of them.
            publish(groups.trailing_zeros() + 1, &data, from, Some(sock));
        }
        if to != 0 {
            let sockets = inet::all_sockets();
            let other = sockets.iter().find(|other| other.kind == Kind::Netlink && other.state.lock().port_nl.number == to);
            give(other.ok_or(ECONNREFUSED)?, &data, name_of(from, 0));
        } else if groups == 0 {
            requests(sock, from, &data);
        }
        Ok(len as i64)
    })
}

/// Queue a message, or tell the socket that some were lost.
fn give(sock: &Sock, data: &[u8], from: Name) {
    if inet::queue(sock, data, from) {
        return;
    }
    {
        let mut state = sock.state.lock();
        if state.port_nl.lose_quietly {
            return;
        }
        state.error = Some(ENOBUFS);
        state.events.input += 1;
    }
    scheduler::wake(sock.channel());
}

/// Give a message to everyone listening to `group`.
fn publish(group: u32, data: &[u8], from: u32, not: Option<&Arc<Sock>>) {
    for sock in inet::all_sockets() {
        let listens = sock.kind == Kind::Netlink && sock.state.lock().port_nl.groups >> (group - 1) & 1 != 0;
        if listens && !not.is_some_and(|not| Arc::ptr_eq(not, &sock)) {
            give(&sock, data, name_of(from, 1u32.checked_shl(group - 1).unwrap_or(0)));
        }
    }
}

// ------------------------------------------------------------------
// Messages.
// ------------------------------------------------------------------

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// Who a message is to, and what it answers.
#[derive(Clone, Copy, Default)]
struct To {
    number: u32,
    seq: u32,
    flags: u16,
}

/// One message being written: a header, the fixed part, then attributes.
struct Message(Vec<u8>);

impl Message {
    fn new(kind: u16, to: To, fixed: &[u8]) -> Message {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&to.flags.to_le_bytes());
        out.extend_from_slice(&to.seq.to_le_bytes());
        out.extend_from_slice(&to.number.to_le_bytes());
        out.extend_from_slice(fixed);
        out.resize(align(out.len()), 0);
        Message(out)
    }

    fn put(&mut self, kind: u16, data: &[u8]) {
        self.0.extend_from_slice(&(4 + data.len() as u16).to_le_bytes());
        self.0.extend_from_slice(&kind.to_le_bytes());
        self.0.extend_from_slice(data);
        self.0.resize(align(self.0.len()), 0);
    }

    fn put_u32(&mut self, kind: u16, value: u32) {
        self.put(kind, &value.to_le_bytes());
    }

    fn put_ip(&mut self, kind: u16, ip: Ip) {
        if ip != ANY {
            self.put(kind, &ip);
        }
    }

    /// Text up to its first 0, which goes along.
    fn put_text(&mut self, kind: u16, text: &[u8]) {
        let len = text.iter().position(|&b| b == 0).unwrap_or(text.len());
        let mut whole = [0u8; iface::NAME + 1];
        whole[..len].copy_from_slice(&text[..len]);
        self.put(kind, &whole[..len + 1]);
    }

    fn done(mut self) -> Vec<u8> {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

/// A request's attributes, the last of each kind.
struct Attributes<'a>(Vec<(u16, &'a [u8])>);

impl<'a> Attributes<'a> {
    fn read(mut data: &'a [u8]) -> Result<Attributes<'a>, Error> {
        let mut out = Vec::new();
        while data.len() >= 4 {
            let len = u16_at(data, 0) as usize;
            if len < 4 || len > data.len() {
                break; // as nla_ok: what's left isn't one
            }
            out.push((u16_at(data, 2) & 0x3FFF, &data[4..len]));
            data = &data[align(len).min(data.len())..];
        }
        Ok(Attributes(out))
    }

    fn get(&self, kind: u16) -> Option<&'a [u8]> {
        self.0.iter().rev().find(|(k, _)| *k == kind).map(|(_, data)| *data)
    }

    /// EINVAL if it's there but too short.
    fn u32(&self, kind: u16) -> Result<Option<u32>, Error> {
        self.get(kind).map(|data| if data.len() < 4 { Err(EINVAL) } else { Ok(u32_at(data, 0)) }).transpose()
    }

    fn ip(&self, kind: u16) -> Result<Option<Ip>, Error> {
        Ok(self.u32(kind)?.map(u32::to_le_bytes))
    }
}

/// One request, taken apart.
struct Request<'a> {
    kind: u16,
    flags: u16,
    to: To,
    body: &'a [u8],
    strict: bool,
}

impl<'a> Request<'a> {
    /// The fixed part, `N` bytes, and the attributes.
    fn parts<const N: usize>(&self) -> Result<([u8; N], Attributes<'a>), Error> {
        let fixed = self.body.first_chunk::<N>().ok_or(EINVAL)?;
        Ok((*fixed, Attributes::read(&self.body[align(N).min(self.body.len())..])?))
    }

    /// As much of the fixed part as was sent: one for a list may be only
    /// a family.
    fn loose<const N: usize>(&self) -> [u8; N] {
        let mut fixed = [0u8; N];
        let count = self.body.len().min(N);
        fixed[..count].copy_from_slice(&self.body[..count]);
        fixed
    }

    fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

/// What a request comes to.
enum Answer {
    Nothing,
    One(Vec<u8>),
    /// A list, each its own message.
    List(Vec<Vec<u8>>),
}

/// netlink_rcv_skb: each request in what was sent, in turn. One that asks
/// for it, or fails, is acknowledged.
fn requests(sock: &Arc<Sock>, number: u32, mut data: &[u8]) {
    while data.len() >= HEADER {
        let len = u32_at(data, 0) as usize;
        if len < HEADER || len > data.len() {
            return;
        }
        let (whole, rest) = (&data[..len], &data[align(len).min(data.len())..]);
        data = rest;
        let port = sock.state.lock().port_nl;
        let request = Request {
            kind: u16_at(whole, 4),
            flags: u16_at(whole, 6),
            to: To { number, seq: u32_at(whole, 8), flags: 0 },
            body: &whole[HEADER..],
            strict: port.strict,
        };
        // Its flags are only looked at if it is a request, and not one of
        // netlink's own.
        let outcome = if request.has(REQUEST) && request.kind >= FIRST_TYPE { answer(sock, &request) } else { Ok(Answer::Nothing) };
        let error = match outcome {
            Ok(Answer::List(messages)) => {
                send_list(sock, &request, messages);
                continue; // the end of the list is its acknowledgement
            }
            Ok(Answer::One(message)) => {
                give(sock, &message, name_of(0, 0));
                None
            }
            Ok(Answer::Nothing) => None,
            Err(errno) => Some(errno),
        };
        if error.is_some() || request.has(ACK) {
            let short = error.is_none() || port.short_errors;
            let mut fixed = Vec::with_capacity(4 + len);
            fixed.extend_from_slice(&(error.map_or(0, |error| -error) as i32).to_le_bytes());
            fixed.extend_from_slice(if short { &whole[..HEADER] } else { whole });
            let to = To { flags: if short { CAPPED } else { 0 }, ..request.to };
            give(sock, &Message::new(NLMSG_ERROR, to, &fixed).done(), name_of(0, 0));
        }
    }
}

/// Queue a list in pieces, and its end.
fn send_list(sock: &Arc<Sock>, request: &Request, messages: Vec<Vec<u8>>) {
    let mut pieces: Vec<Vec<u8>> = Vec::new();
    let end = Message::new(NLMSG_DONE, To { flags: MULTI, ..request.to }, &0u32.to_le_bytes()).done();
    for message in messages.into_iter().chain([end]) {
        match pieces.last_mut() {
            Some(piece) if piece.len() + message.len() <= PIECE => piece.extend_from_slice(&message),
            _ => pieces.push(message),
        }
    }
    inet::queue_all(sock, pieces, name_of(0, 0));
}

/// Whether a list is still being read: another has to wait.
fn listing(state: &State) -> bool {
    state.queue.iter().filter(|waiting| waiting.data.len() >= HEADER && u16_at(&waiting.data, 6) & MULTI != 0).count() > 1
}

/// rtnetlink_rcv_msg.
fn answer(sock: &Arc<Sock>, request: &Request) -> Result<Answer, Error> {
    if request.body.is_empty() {
        return Ok(Answer::Nothing);
    }
    // Anybody may ask; changing something takes an administrator.
    if request.kind & 3 != 2 {
        cred::require(cred::CAP_NET_ADMIN)?;
    }
    let family = request.body[0];
    if request.kind & 3 == 2 && request.flags & DUMP == DUMP {
        {
            let state = sock.state.lock();
            if listing(&state) {
                return Err(EBUSY);
            }
            if state.queued >= state.rcvbuf {
                return Err(ENOBUFS);
            }
        }
        let to = To { flags: MULTI, ..request.to };
        return match request.kind {
            GET_LINK => Ok(Answer::List(iface::all().iter().map(|device| link_message(NEW_LINK, to, device, 0)).collect())),
            GET_ADDR => list_addresses(request, to, family),
            GET_ROUTE => list_routes(request, to, family),
            GET_NEIGH => list_neighbours(request, to, family),
            GET_RULE => Ok(Answer::List(if concerns(family) { rules(to) } else { Vec::new() })),
            _ => Err(EOPNOTSUPP),
        };
    }
    let _changing = iface::changing();
    match request.kind {
        GET_LINK => get_link(request).map(Answer::One),
        NEW_LINK | SET_LINK => change_link(request).map(|()| Answer::Nothing),
        DEL_LINK => find_link(request).and(Err(EOPNOTSUPP)),
        // The rest is about IPv4 only.
        _ if family != AF_INET => Err(EOPNOTSUPP),
        NEW_ADDR => new_address(request).map(|()| Answer::Nothing),
        DEL_ADDR => delete_address(request).map(|()| Answer::Nothing),
        GET_ROUTE => get_route(request).map(Answer::One),
        NEW_ROUTE | DEL_ROUTE => change_route(request).map(|()| Answer::Nothing),
        GET_NEIGH => get_neighbour(request).map(Answer::One),
        NEW_NEIGH | DEL_NEIGH => change_neighbour(request).map(|()| Answer::Nothing),
        _ => Err(EOPNOTSUPP),
    }
}

/// Whether a list asked for by family has IPv4's in it.
fn concerns(family: u8) -> bool {
    matches!(family, AF_UNSPEC | AF_INET)
}

// ------------------------------------------------------------------
// Links.
// ------------------------------------------------------------------

/// struct ifinfomsg.
const LINK_HEAD: usize = 16;

/// rtnl_fill_ifinfo.
fn link_message(kind: u16, to: To, device: &Device, changed: u32) -> Vec<u8> {
    let running = iface::running(device);
    let carrier = device.index == LO || super::link_up(device.index);
    let flags = iface::flags_of(device) as u32 | if running { LOWER_UP } else { 0 };
    let mut fixed = [0u8; LINK_HEAD];
    fixed[2..4].copy_from_slice(&iface::hardware_type(device.index).to_le_bytes());
    fixed[4..8].copy_from_slice(&device.index.to_le_bytes());
    fixed[8..12].copy_from_slice(&flags.to_le_bytes());
    fixed[12..16].copy_from_slice(&changed.to_le_bytes());
    let mut out = Message::new(kind, to, &fixed);
    out.put_text(IFLA_IFNAME, device.name.as_bytes());
    out.put_u32(IFLA_TXQLEN, iface::TX_QUEUE_LEN as u32);
    // IF_OPER_UNKNOWN, IF_OPER_DOWN, IF_OPER_UP.
    out.put(IFLA_OPERSTATE, &[if !running { 2 } else if device.index == LO { 0 } else { 6 }]);
    out.put(IFLA_LINKMODE, &[0]);
    out.put_u32(IFLA_MTU, device.mtu as u32);
    out.put_u32(IFLA_MIN_MTU, if device.index == LO { 0 } else { iface::MTU_MIN as u32 });
    out.put_u32(IFLA_MAX_MTU, if device.index == LO { 0 } else { iface::mtu_max(device.index) as u32 });
    out.put_u32(IFLA_GROUP, 0);
    out.put_u32(IFLA_PROMISCUITY, 0);
    out.put_u32(IFLA_NUM_TX_QUEUES, 1);
    out.put_u32(IFLA_NUM_RX_QUEUES, 1);
    out.put(IFLA_CARRIER, &[carrier as u8]);
    out.put_text(IFLA_QDISC, b"noqueue");
    out.put(IFLA_ADDRESS, &device.mac);
    out.put(IFLA_BROADCAST, &if device.index == LO { [0; 6] } else { super::BROADCAST_MAC });
    // Packets received and sent, bytes received and sent, then what's
    // never counted: errors, drops and the like.
    let [received, received_bytes, sent, sent_bytes] = iface::counts(device.index);
    let mut long = [0u8; 25 * 8];
    let mut short = [0u8; 24 * 4];
    for (at, count) in [received, sent, received_bytes, sent_bytes].into_iter().enumerate() {
        long[at * 8..at * 8 + 8].copy_from_slice(&count.to_le_bytes());
        short[at * 4..at * 4 + 4].copy_from_slice(&(count as u32).to_le_bytes());
    }
    out.put(IFLA_STATS64, &long);
    out.put(IFLA_STATS, &short);
    out.done()
}

/// The interface a request names, by its index or else its name.
fn find_link<'a>(request: &Request<'a>) -> Result<(Device, [u8; LINK_HEAD], Attributes<'a>), Error> {
    let (fixed, attributes) = request.parts::<LINK_HEAD>()?;
    let index = u32_at(&fixed, 4) as i32;
    let device = match attributes.get(IFLA_IFNAME) {
        _ if index < 0 => return Err(EINVAL),
        _ if index > 0 => iface::device(index as u32),
        Some(name) if name.len() <= iface::NAME => iface::by_name(name),
        Some(_) => return Err(EINVAL),
        None => return Err(if request.kind == NEW_LINK { ENODEV } else { EINVAL }),
    };
    Ok((device.ok_or(ENODEV)?, fixed, attributes))
}

fn get_link(request: &Request) -> Result<Vec<u8>, Error> {
    find_link(request).map(|(device, _, _)| link_message(NEW_LINK, request.to, &device, 0))
}

/// rtnl_newlink and do_setlink: up or down, and the MTU.
fn change_link(request: &Request) -> Result<(), Error> {
    let (device, fixed, attributes) = match find_link(request) {
        // Making one of a kind there isn't.
        Err(ENODEV) if request.kind == NEW_LINK && request.has(CREATE) => return Err(EOPNOTSUPP),
        found => found?,
    };
    if request.kind == NEW_LINK {
        if request.has(EXCLUSIVE) {
            return Err(EEXIST);
        }
        if request.has(REPLACE) {
            return Err(EOPNOTSUPP);
        }
    }
    let other_name = attributes.get(IFLA_IFNAME).is_some_and(|name| name.split(|&b| b == 0).next() != Some(device.name.as_bytes()));
    let other_mac = attributes.get(IFLA_ADDRESS).is_some_and(|mac| mac != device.mac);
    let other_queue = attributes.u32(IFLA_TXQLEN)?.is_some_and(|len| len != iface::TX_QUEUE_LEN as u32);
    let master = attributes.u32(IFLA_MASTER)?.is_some_and(|master| master != 0);
    if other_name || other_mac || other_queue || master {
        return Err(EOPNOTSUPP);
    }
    if let Some(mtu) = attributes.u32(IFLA_MTU)? {
        iface::set_mtu(&device, mtu as i32)?;
    }
    let (flags, change) = (u32_at(&fixed, 8), u32_at(&fixed, 12));
    if flags != 0 || change != 0 {
        let device = iface::device(device.index).ok_or(ENODEV)?;
        let now = iface::flags_of(&device) as u32;
        let wanted = if change != 0 { flags & change | now & !change } else { flags };
        iface::set_flags(&device, wanted as u16);
    }
    Ok(())
}

/// An interface was changed.
pub fn link_changed(index: u32) {
    if let Some(device) = iface::device(index) {
        publish(GROUP_LINK, &link_message(NEW_LINK, To::default(), &device, u32::MAX), 0, None);
    }
}

// ------------------------------------------------------------------
// Addresses.
// ------------------------------------------------------------------

/// struct ifaddrmsg.
const ADDR_HEAD: usize = 8;
const FOREVER: u32 = u32::MAX;

/// inet_fill_ifaddr.
fn address_message(kind: u16, to: To, index: u32, own: &Address) -> Vec<u8> {
    let mut fixed = [AF_INET, own.prefix, own.flags as u8, own.scope, 0, 0, 0, 0];
    fixed[4..8].copy_from_slice(&index.to_le_bytes());
    let mut out = Message::new(kind, to, &fixed);
    out.put_ip(IFA_ADDRESS, own.ip);
    out.put_ip(IFA_LOCAL, own.ip);
    out.put_ip(IFA_BROADCAST, own.broadcast);
    out.put_text(IFA_LABEL, &own.label);
    out.put_u32(IFA_FLAGS, own.flags);
    // How long it's preferred and valid, and when it was made and changed.
    let mut times = [0u8; 16];
    times[..8].fill(0xFF);
    out.put(IFA_CACHEINFO, &times);
    out.done()
}

fn list_addresses(request: &Request, mut to: To, family: u8) -> Result<Answer, Error> {
    let mut only = 0;
    if request.strict {
        only = u32_at(&request.parts::<ADDR_HEAD>()?.0, 4);
        if only != 0 {
            iface::device(only).ok_or(ENODEV)?;
            to.flags |= FILTERED;
        }
    }
    let mut out = Vec::new();
    for device in iface::all() {
        if concerns(family) && (only == 0 || only == device.index) {
            out.extend(device.addresses().map(|own| address_message(NEW_ADDR, to, device.index, &own)));
        }
    }
    Ok(Answer::List(out))
}

/// inet_rtm_newaddr.
fn new_address(request: &Request) -> Result<(), Error> {
    let (fixed, attributes) = request.parts::<ADDR_HEAD>()?;
    let [_, prefix, flags, scope, ..] = fixed;
    let ip = attributes.ip(IFA_LOCAL)?;
    let (Some(ip), 0..=32) = (ip, prefix) else { return Err(EINVAL) };
    if let Some(times) = attributes.get(IFA_CACHEINFO) {
        if times.len() < 16 {
            return Err(EINVAL);
        }
        let (preferred, valid) = (u32_at(times, 0), u32_at(times, 4));
        if valid == 0 || preferred > valid {
            return Err(EINVAL);
        }
        if preferred != FOREVER || valid != FOREVER {
            return Err(EOPNOTSUPP);
        }
    }
    if ip == ANY {
        return Ok(());
    }
    let device = iface::device(u32_at(&fixed, 4)).ok_or(ENODEV)?;
    if attributes.ip(IFA_ADDRESS)?.is_some_and(|far| far != ip) {
        return Err(EOPNOTSUPP);
    }
    let label = match attributes.get(IFA_LABEL) {
        Some(text) => {
            let text = text.split(|&b| b == 0).next().unwrap_or(&[]);
            if text.len() >= iface::NAME {
                return Err(EINVAL);
            }
            let mut label = [0u8; iface::NAME];
            label[..text.len()].copy_from_slice(text);
            label
        }
        None => iface::label(device.name),
    };
    let flags = attributes.u32(IFA_FLAGS)?.unwrap_or(flags as u32);
    let new = Address {
        ip,
        prefix,
        broadcast: attributes.ip(IFA_BROADCAST)?.unwrap_or(ANY),
        scope,
        flags: flags & iface::NO_PREFIX_ROUTE | iface::PERMANENT,
        label,
    };
    match iface::add_address(device.index, new) {
        Err(EEXIST) if request.has(REPLACE) && !request.has(EXCLUSIVE) => Ok(()),
        done => done,
    }
}

/// inet_rtm_deladdr: the first that's as described.
fn delete_address(request: &Request) -> Result<(), Error> {
    let (fixed, attributes) = request.parts::<ADDR_HEAD>()?;
    let device = iface::device(u32_at(&fixed, 4)).ok_or(ENODEV)?;
    let (ip, near) = (attributes.ip(IFA_LOCAL)?, attributes.ip(IFA_ADDRESS)?);
    let label = attributes.get(IFA_LABEL).map(|text| text.split(|&b| b == 0).next().unwrap_or(&[]));
    let matches = |own: &Address| {
        ip.is_none_or(|ip| own.ip == ip)
            && label.is_none_or(|label| own.label.split(|&b| b == 0).next() == Some(label))
            && near.is_none_or(|near| own.prefix == fixed[1] && own.holds(near))
    };
    let own = device.addresses().find(matches).ok_or(EADDRNOTAVAIL)?;
    iface::delete_address(device.index, &own);
    Ok(())
}

/// An address was added or taken away.
pub fn address_changed(added: bool, index: u32, own: &Address) {
    publish(GROUP_ADDR, &address_message(if added { NEW_ADDR } else { DEL_ADDR }, To::default(), index, own), 0, None);
}

// ------------------------------------------------------------------
// Routes.
// ------------------------------------------------------------------

/// struct rtmsg.
const ROUTE_HEAD: usize = 12;

/// fib_dump_info.
fn route_message(kind: u16, to: To, table: u32, route: &Entry) -> Vec<u8> {
    let fixed = [AF_INET, route.prefix, 0, 0, table as u8, route.protocol, route.scope, route.kind, 0, 0, 0, 0];
    let mut out = Message::new(kind, to, &fixed);
    out.put_u32(RTA_TABLE, table);
    if route.prefix != 0 {
        out.put(RTA_DST, &route.dst.to_be_bytes());
    }
    if route.metric != 0 {
        out.put_u32(RTA_PRIORITY, route.metric);
    }
    out.put_ip(RTA_PREFSRC, route.source);
    out.put_ip(RTA_GATEWAY, route.gateway);
    if route.device != 0 {
        out.put_u32(RTA_OIF, route.device);
    }
    out.done()
}

/// inet_dump_fib: the main table, then the local one. Asked strictly, only
/// those of the table, protocol, type and interface given.
fn list_routes(request: &Request, mut to: To, family: u8) -> Result<Answer, Error> {
    let fixed: [u8; ROUTE_HEAD] = request.loose();
    if !concerns(family) || u32_at(&fixed, 8) & (ROUTE_CLONED | ROUTE_PREFIX) != 0 {
        return Ok(Answer::List(Vec::new()));
    }
    let (mut table, mut protocol, mut kind, mut device) = (TABLE_UNSPEC, 0, 0, None);
    if request.strict {
        let (fixed, attributes) = request.parts::<ROUTE_HEAD>()?;
        table = attributes.u32(RTA_TABLE)?.unwrap_or(fixed[4] as u32);
        (protocol, kind) = (fixed[5], fixed[7]);
        device = attributes.u32(RTA_OIF)?;
        if table != TABLE_UNSPEC || protocol != 0 || kind != 0 || device.is_some() {
            to.flags |= FILTERED;
        }
        if !matches!(table, TABLE_UNSPEC | TABLE_DEFAULT | TABLE_MAIN | TABLE_LOCAL) {
            return Err(ENOENT);
        }
    }
    let mut out = Vec::new();
    for (id, routes) in [(TABLE_MAIN, iface::routes()), (TABLE_LOCAL, iface::local_routes())] {
        if table != TABLE_UNSPEC && table != id {
            continue;
        }
        for route in routes {
            if (protocol == 0 || route.protocol == protocol) && (kind == 0 || route.kind == kind) && device.is_none_or(|index| route.device == index) {
                out.push(route_message(NEW_ROUTE, to, id, &route));
            }
        }
    }
    Ok(Answer::List(out))
}

/// inet_rtm_getroute: how a packet to an address would go.
fn get_route(request: &Request) -> Result<Vec<u8>, Error> {
    let (fixed, attributes) = request.parts::<ROUTE_HEAD>()?;
    let flags = u32_at(&fixed, 8);
    if attributes.u32(RTA_IIF)?.is_some_and(|index| index != 0) {
        return Err(EOPNOTSUPP);
    }
    let dst = attributes.ip(RTA_DST)?.unwrap_or(ANY);
    let src = attributes.ip(RTA_SRC)?.unwrap_or(ANY);
    if src != ANY && !super::is_local(src) {
        return Err(EINVAL);
    }
    let through = attributes.u32(RTA_OIF)?.unwrap_or(0);
    if through != 0 {
        iface::device(through).ok_or(ENODEV)?;
    }
    let route = super::route(dst, src, through)?;
    let kind = if route.local {
        iface::LOCAL
    } else if route.broadcast {
        iface::BROADCAST
    } else if super::is_multicast(route.dst) {
        MULTICAST
    } else {
        iface::UNICAST
    };
    let table = if flags & ROUTE_LOOKUP_TABLE != 0 && (route.local || route.broadcast) { TABLE_LOCAL } else { TABLE_MAIN };
    let mut head = [AF_INET, 32, if src == ANY { 0 } else { 32 }, 0, table as u8, 0, iface::SCOPE_UNIVERSE, kind, 0, 0, 0, 0];
    head[8..12].copy_from_slice(&ROUTE_CLONED.to_le_bytes());
    let mut out = Message::new(NEW_ROUTE, request.to, &head);
    out.put_u32(RTA_TABLE, table);
    out.put(RTA_DST, &route.dst);
    out.put_ip(RTA_SRC, src);
    out.put_u32(RTA_OIF, route.device);
    if src == ANY {
        out.put_ip(RTA_PREFSRC, route.src);
    }
    if route.next_hop != route.dst {
        out.put_ip(RTA_GATEWAY, route.next_hop);
    }
    Ok(out.done())
}

/// inet_rtm_newroute and inet_rtm_delroute.
fn change_route(request: &Request) -> Result<(), Error> {
    let (fixed, attributes) = request.parts::<ROUTE_HEAD>()?;
    let [_, prefix, _, tos, table, protocol, scope, kind, ..] = fixed;
    let new = request.kind == NEW_ROUTE;
    let dst = u32::from_be_bytes(attributes.ip(RTA_DST)?.unwrap_or(ANY));
    if prefix > 32 || kind > TYPE_MAX || dst & !iface::mask(prefix) != 0 {
        return Err(EINVAL);
    }
    let table = attributes.u32(RTA_TABLE)?.unwrap_or(table as u32);
    if !matches!(table, TABLE_UNSPEC | TABLE_MAIN) {
        return Err(if new { EOPNOTSUPP } else { ESRCH });
    }
    let more = [RTA_METRICS, RTA_MULTIPATH, RTA_VIA, RTA_NH_ID].into_iter().any(|kind| attributes.get(kind).is_some_and(|data| !data.is_empty()));
    let known = matches!(kind, 0 | iface::UNICAST | iface::BLACKHOLE | iface::UNREACHABLE | iface::PROHIBIT);
    if new && (more || tos != 0 || !known) {
        return Err(EOPNOTSUPP);
    }
    let gateway = attributes.ip(RTA_GATEWAY)?.unwrap_or(ANY);
    if new && (scope > iface::SCOPE_HOST || (gateway != ANY && scope >= iface::SCOPE_LINK)) {
        return Err(EINVAL);
    }
    let wanted = Wanted {
        dst,
        prefix,
        gateway,
        metric: attributes.u32(RTA_PRIORITY)?.filter(|&metric| metric != 0),
        device: attributes.u32(RTA_OIF)?.filter(|&index| index != 0),
        source: attributes.ip(RTA_PREFSRC)?.unwrap_or(ANY),
        kind,
        scope,
        protocol,
        on_link: u32_at(&fixed, 8) & ON_LINK != 0,
    };
    if !new {
        return iface::delete_route(&wanted);
    }
    let mode = Mode { create: request.has(CREATE), exclusive: request.has(EXCLUSIVE), replace: request.has(REPLACE), append: request.has(APPEND) };
    iface::add_route(&wanted, mode)
}

/// A route was added or deleted.
pub fn route_changed(added: bool, route: &Entry) {
    publish(GROUP_ROUTE, &route_message(if added { NEW_ROUTE } else { DEL_ROUTE }, To::default(), TABLE_MAIN, route), 0, None);
}

/// The rules for which table to look in: always the same three.
fn rules(to: To) -> Vec<Vec<u8>> {
    let rule = |priority: u32, table: u32| {
        // FR_ACT_TO_TBL
        let mut out = Message::new(NEW_RULE, to, &[AF_INET, 0, 0, 0, table as u8, 0, 0, 1, 0, 0, 0, 0]);
        out.put_u32(FRA_TABLE, table);
        out.put_u32(FRA_SUPPRESS_PREFIXLEN, u32::MAX);
        if priority != 0 {
            out.put_u32(FRA_PRIORITY, priority);
        }
        out.done()
    };
    [(0, TABLE_LOCAL), (32766, TABLE_MAIN), (32767, TABLE_DEFAULT)].map(|(priority, table)| rule(priority, table)).into()
}

// ------------------------------------------------------------------
// Neighbours.
// ------------------------------------------------------------------

/// struct ndmsg.
const NEIGH_HEAD: usize = 12;

fn neighbour_message(kind: u16, to: To, Neighbour { device, ip, mac, permanent }: Neighbour) -> Vec<u8> {
    let state = if permanent { NUD_PERMANENT } else if mac.is_some() { NUD_REACHABLE } else { NUD_INCOMPLETE };
    let mut fixed = [AF_INET, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, iface::UNICAST];
    fixed[4..8].copy_from_slice(&device.to_le_bytes());
    fixed[8..10].copy_from_slice(&state.to_le_bytes());
    let mut out = Message::new(kind, to, &fixed);
    out.put(NDA_DST, &ip);
    if let Some(mac) = mac {
        out.put(NDA_LLADDR, &mac);
    }
    out.done()
}

fn list_neighbours(request: &Request, to: To, family: u8) -> Result<Answer, Error> {
    let only = u32_at(&request.loose::<NEIGH_HEAD>(), 4);
    if !concerns(family) || (request.strict && only == LO) {
        return Ok(Answer::List(Vec::new()));
    }
    Ok(Answer::List(super::neighbours().into_iter().filter(|one| !request.strict || only == 0 || one.device == only).map(|one| neighbour_message(NEW_NEIGH, to, one)).collect()))
}

/// The neighbour a request is about, if it's there.
fn find_neighbour<'a>(request: &Request<'a>) -> Result<(Ip, u32, Option<Neighbour>, [u8; NEIGH_HEAD], Attributes<'a>), Error> {
    let (fixed, attributes) = request.parts::<NEIGH_HEAD>()?;
    let ip = attributes.ip(NDA_DST)?.ok_or(EINVAL)?;
    let index = u32_at(&fixed, 4);
    if index == 0 {
        return Err(EINVAL);
    }
    iface::device(index).ok_or(ENODEV)?;
    if index == LO {
        return Err(EOPNOTSUPP); // there are none on the loopback
    }
    let known = super::neighbours().into_iter().find(|one| (one.device, one.ip) == (index, ip));
    Ok((ip, index, known, fixed, attributes))
}

fn get_neighbour(request: &Request) -> Result<Vec<u8>, Error> {
    let (_, _, known, _, _) = find_neighbour(request)?;
    Ok(neighbour_message(NEW_NEIGH, request.to, known.ok_or(ENOENT)?))
}

/// neigh_add and neigh_delete.
fn change_neighbour(request: &Request) -> Result<(), Error> {
    let (ip, device, known, fixed, attributes) = find_neighbour(request)?;
    if request.kind == DEL_NEIGH {
        let known = known.ok_or(ENOENT)?;
        super::arp_forget(device, ip);
        publish(GROUP_NEIGH, &neighbour_message(DEL_NEIGH, To::default(), known), 0, None);
        return Ok(());
    }
    match known {
        None if !request.has(CREATE) => return Err(ENOENT),
        Some(_) if request.has(EXCLUSIVE) => return Err(EEXIST),
        _ => {}
    }
    let state = u16_at(&fixed, 8);
    let given = match attributes.get(NDA_LLADDR) {
        Some(mac) => Some(*mac.first_chunk::<6>().ok_or(EINVAL)?),
        None => known.and_then(|one| one.mac),
    };
    if state & NUD_VALID == 0 {
        return Err(EOPNOTSUPP); // only one whose address is known
    }
    let mac = given.ok_or(EINVAL)?;
    let permanent = state & (NUD_PERMANENT | NUD_NOARP) != 0;
    super::arp_learn(device, ip, mac, permanent);
    publish(GROUP_NEIGH, &neighbour_message(NEW_NEIGH, To::default(), Neighbour { device, ip, mac: Some(mac), permanent }), 0, None);
    Ok(())
}
