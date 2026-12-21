// ============================================================
// net/iface.rs
// The network interfaces, `lo` and (with a card) `eth0`, their settings,
// and the routing table: what `ifconfig`, `route` and a DHCP client
// change through ioctls, as Linux's net/ipv4/devinet.c, fib_frontend.c
// and net/core/dev_ioctl.c have them, and what /proc/net/dev and
// /proc/net/route show.
//
// An interface has one address at most. Giving it another, or taking it
// down, drops every route through it; the route to its own network comes
// by itself with the address, while it's up.
//
// eth0 starts down, with no address: /etc/network brings it up at boot
// and starts `udhcpc`, which asks for one by DHCP.
//
// Not there: aliases (eth0:1), more than one address, netlink (so BusyBox's
// `ip` doesn't work), and other routing tables.
// ============================================================

use super::{Ip, Mac, ANY};
use crate::scheduler::with_kernel_page_table;
use crate::syscall::{copy_from_user, copy_to_user, user_range_ok};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

const ESRCH: i64 = 3;
const EFAULT: i64 = 14;
const EEXIST: i64 = 17;
const ENODEV: i64 = 19;
const EINVAL: i64 = 22;
const ENOTTY: i64 = 25;
const EOPNOTSUPP: i64 = 95;
const EAFNOSUPPORT: i64 = 97;
const EADDRNOTAVAIL: i64 = 99;
const ENETDOWN: i64 = 100;
const ENETUNREACH: i64 = 101;

const SIOCADDRT: u64 = 0x890B;
const SIOCDELRT: u64 = 0x890C;
const SIOCGIFNAME: u64 = 0x8910;
const SIOCGIFCONF: u64 = 0x8912;
const SIOCGIFFLAGS: u64 = 0x8913;
const SIOCSIFFLAGS: u64 = 0x8914;
const SIOCGIFADDR: u64 = 0x8915;
const SIOCSIFADDR: u64 = 0x8916;
const SIOCGIFDSTADDR: u64 = 0x8917;
const SIOCGIFBRDADDR: u64 = 0x8919;
const SIOCSIFBRDADDR: u64 = 0x891A;
const SIOCGIFNETMASK: u64 = 0x891B;
const SIOCSIFNETMASK: u64 = 0x891C;
const SIOCGIFMETRIC: u64 = 0x891D;
const SIOCGIFMTU: u64 = 0x8921;
const SIOCSIFMTU: u64 = 0x8922;
const SIOCSIFHWADDR: u64 = 0x8924;
const SIOCGIFHWADDR: u64 = 0x8927;
const SIOCGIFINDEX: u64 = 0x8933;
const SIOCGIFTXQLEN: u64 = 0x8942;
const SIOCGIFMAP: u64 = 0x8970;

const IFF_UP: u16 = 0x1;
const IFF_BROADCAST: u16 = 0x2;
const IFF_LOOPBACK: u16 = 0x8;
const IFF_RUNNING: u16 = 0x40;
const IFF_MULTICAST: u16 = 0x1000;
/// The flags a program can change, besides IFF_UP: DEBUG, NOTRAILERS,
/// NOARP, MULTICAST, PORTSEL, AUTOMEDIA and DYNAMIC. They're kept, and
/// change nothing.
const IFF_SETTABLE: u16 = 0x4 | 0x20 | 0x80 | IFF_MULTICAST | 0x2000 | 0x4000 | 0x8000;

const RTF_UP: u16 = 0x1;
const RTF_GATEWAY: u16 = 0x2;
const RTF_HOST: u16 = 0x4;
const RTF_REJECT: u16 = 0x200;

const AF_INET: u16 = 2;
pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_LOOPBACK: u16 = 772;
const TX_QUEUE_LEN: i32 = 1000;
/// struct ifreq, whose name is the first 16 bytes; and struct rtentry.
const IFREQ: usize = 40;
pub const NAME: usize = 16;
const RTENTRY: usize = 120;

pub const LO: u32 = 1;
pub const ETH0: u32 = 2;

#[derive(Clone, Copy)]
pub struct Device {
    pub index: u32,
    pub name: &'static str,
    pub mac: Mac,
    pub up: bool,
    flags: u16,
    /// Its address (0.0.0.0: none), how long the network part is, and the
    /// broadcast address (0.0.0.0: none).
    pub ip: Ip,
    prefix: u8,
    broadcast: Ip,
    pub mtu: usize,
}

/// One route. With no gateway, what it leads to is on the wire itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    dst: u32,
    prefix: u8,
    pub gateway: Ip,
    metric: u32,
    pub device: u32,
}

/// In the order of their indexes.
static DEVICES: Mutex<Vec<Device>> = Mutex::new(Vec::new());
/// In the order /proc/net/route shows them: by destination, the longer
/// prefix and then the lower metric first.
static ROUTES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// Per interface: packets and bytes received, packets and bytes sent.
static COUNTS: [[AtomicU64; 4]; 2] = [const { [const { AtomicU64::new(0) }; 4] }; 2];

fn mask(prefix: u8) -> u32 {
    if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) }
}

/// The length of a netmask; None if it has a hole.
fn prefix_of(mask_ip: Ip) -> Option<u8> {
    let bits = u32::from_be_bytes(mask_ip);
    let len = bits.leading_ones() as u8;
    (mask(len) == bits).then_some(len)
}

/// The network length an address has by its class (`inet_abc_len`): None
/// for a multicast one.
fn class_prefix(ip: Ip) -> Option<u8> {
    match ip[0] {
        0..=127 => Some(8),
        128..=191 => Some(16),
        192..=223 => Some(24),
        224..=239 => None,
        _ => Some(32),
    }
}

pub fn init(mac: Option<Mac>) {
    let mut devices = DEVICES.lock();
    devices.push(Device {
        index: LO,
        name: "lo",
        mac: [0; 6],
        up: true,
        flags: 0,
        ip: super::LOOPBACK,
        prefix: 8,
        broadcast: ANY,
        mtu: 65536,
    });
    if let Some(mac) = mac {
        devices.push(Device {
            index: ETH0,
            name: "eth0",
            mac,
            up: false,
            flags: IFF_MULTICAST,
            ip: ANY,
            prefix: 0,
            broadcast: ANY,
            mtu: super::MTU,
        });
    }
}

pub fn device(index: u32) -> Option<Device> {
    DEVICES.lock().iter().find(|device| device.index == index).copied()
}

/// The interface of this name (up to its first 0).
pub fn by_name(name: &[u8]) -> Option<Device> {
    let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
    DEVICES.lock().iter().find(|device| device.name.as_bytes() == name).copied()
}

/// The card's interface, while it's up.
pub fn card() -> Option<Device> {
    device(ETH0).filter(|device| device.up)
}

/// The interface whose own address `ip` is.
pub fn owner(ip: Ip) -> Option<Device> {
    let ours = |device: &&Device| {
        // All of 127.0.0.0/8 is the loopback's.
        device.up && device.ip != ANY && (device.ip == ip || (device.index == LO && in_network(ip, device)))
    };
    DEVICES.lock().iter().find(ours).copied().filter(|_| ip != ANY)
}

fn in_network(ip: Ip, device: &Device) -> bool {
    (u32::from_be_bytes(ip) ^ u32::from_be_bytes(device.ip)) & mask(device.prefix) == 0
}

/// Whether `ip` is an interface's broadcast address.
pub fn is_broadcast(ip: Ip) -> bool {
    ip != ANY && DEVICES.lock().iter().any(|device| device.up && device.ip != ANY && device.broadcast == ip)
}

/// The route to `dst`, through `device` unless that's 0: the longest
/// prefix, then the lowest metric.
pub fn lookup(dst: Ip, device: u32) -> Option<Entry> {
    let dst = u32::from_be_bytes(dst);
    let routes = ROUTES.lock();
    let matching = routes.iter().filter(|route| dst & mask(route.prefix) == route.dst && (device == 0 || route.device == device));
    // (`min_by_key` keeps the first of equals.)
    matching.min_by_key(|route| (32 - route.prefix, route.metric)).copied()
}

pub fn count_received(device: u32, bytes: usize) {
    count(device, 0, bytes);
}

pub fn count_sent(device: u32, bytes: usize) {
    count(device, 2, bytes);
}

fn count(device: u32, at: usize, bytes: usize) {
    let counts = &COUNTS[(device - 1) as usize];
    counts[at].fetch_add(1, Ordering::Relaxed);
    counts[at + 1].fetch_add(bytes as u64, Ordering::Relaxed);
}

// ------------------------------------------------------------------
// Changing them.
// ------------------------------------------------------------------

fn insert(route: Entry) {
    let mut routes = ROUTES.lock();
    let key = |r: &Entry| (r.dst, 32 - r.prefix, r.metric);
    // Before others just like it: the latest is used.
    let at = routes.iter().position(|other| key(other) >= key(&route)).unwrap_or(routes.len());
    routes.insert(at, route);
}

/// An interface's settings, changed by `change`: its routes start over.
fn reconfigure(index: u32, change: impl FnOnce(&mut Device)) {
    let device = {
        let mut devices = DEVICES.lock();
        let Some(device) = devices.iter_mut().find(|device| device.index == index) else { return };
        change(device);
        *device
    };
    ROUTES.lock().retain(|route| route.device != index);
    if index == ETH0 {
        super::arp_flush();
        if device.up && device.ip != ANY && device.prefix < 32 {
            let dst = u32::from_be_bytes(device.ip) & mask(device.prefix);
            insert(Entry { dst, prefix: device.prefix, gateway: ANY, metric: 0, device: index });
        }
    }
}

fn broadcast_of(ip: Ip, prefix: u8) -> Ip {
    if prefix < 31 { (u32::from_be_bytes(ip) | !mask(prefix)).to_be_bytes() } else { ANY }
}

fn set_address(device: &Device, ip: Ip) -> Result<(), i64> {
    let prefix = class_prefix(ip).ok_or(EINVAL)?;
    if ip == device.ip {
        return Ok(());
    }
    reconfigure(device.index, |device| {
        device.ip = ip;
        device.prefix = if ip == ANY { 0 } else { prefix };
        device.broadcast = if ip == ANY || device.index == LO { ANY } else { broadcast_of(ip, prefix) };
    });
    Ok(())
}

fn set_mask(device: &Device, wanted: Ip) -> Result<(), i64> {
    if device.ip == ANY {
        return Err(EADDRNOTAVAIL);
    }
    let prefix = prefix_of(wanted).ok_or(EINVAL)?;
    if prefix != device.prefix {
        reconfigure(device.index, |device| {
            // The usual broadcast address goes with it, one of its own stays.
            if device.index != LO && device.broadcast == broadcast_of(device.ip, device.prefix) {
                device.broadcast = broadcast_of(device.ip, prefix);
            }
            device.prefix = prefix;
        });
    }
    Ok(())
}

fn set_flags(device: &Device, flags: u16) {
    let up = flags & IFF_UP != 0;
    if up != device.up {
        reconfigure(device.index, |device| device.up = up);
        if !up {
            super::packet::went_down(device.index);
        }
    }
    if let Some(device) = DEVICES.lock().iter_mut().find(|other| other.index == device.index) {
        device.flags = flags & IFF_SETTABLE;
    }
}

fn flags_of(device: &Device) -> u16 {
    let kind = if device.index == LO { IFF_LOOPBACK } else { IFF_BROADCAST };
    let running = device.up && (device.index == LO || super::link_up());
    device.flags | kind | if device.up { IFF_UP } else { 0 } | if running { IFF_RUNNING } else { 0 }
}

/// What SIOCADDRT and SIOCDELRT ask for, checked as
/// `rtentry_to_fib_config`.
struct Wanted {
    dst: u32,
    prefix: u8,
    gateway: Ip,
    metric: Option<u32>,
    device: Option<Device>,
}

fn wanted(raw: &[u8; RTENTRY], name: Option<[u8; NAME]>) -> Result<Wanted, i64> {
    let family = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
    let address = |at: usize| [raw[at + 4], raw[at + 5], raw[at + 6], raw[at + 7]];
    let flags = u16::from_le_bytes([raw[56], raw[57]]);
    if family(8) != AF_INET {
        return Err(EAFNOSUPPORT);
    }
    let dst = u32::from_be_bytes(address(8));
    let mut prefix = 32;
    if flags & RTF_HOST == 0 {
        if family(40) != AF_INET && (family(40) != 0 || address(40) != ANY) {
            return Err(EAFNOSUPPORT);
        }
        prefix = prefix_of(address(40)).filter(|&len| dst & !mask(len) == 0).ok_or(EINVAL)?;
    }
    let metric = i16::from_le_bytes([raw[80], raw[81]]);
    let device = match name {
        Some(name) => Some(by_name(&name).ok_or(ENODEV)?),
        None => None,
    };
    let gateway = if family(24) == AF_INET { address(24) } else { ANY };
    Ok(Wanted { dst, prefix, gateway, metric: (metric != 0).then(|| (metric as i32 - 1) as u32), device })
}

fn add_route(wanted: Wanted, flags: u16) -> Result<(), i64> {
    if flags & RTF_REJECT != 0 || (flags & RTF_GATEWAY != 0 && wanted.gateway == ANY) {
        return Err(EINVAL);
    }
    let device = if wanted.gateway != ANY {
        if owner(wanted.gateway).is_some() {
            return Err(EINVAL);
        }
        // The gateway itself has to be on the wire.
        let on = wanted.device.map_or(0, |device| device.index);
        if wanted.device.is_some_and(|device| !device.up) {
            return Err(ENETDOWN);
        }
        let way = lookup(wanted.gateway, on).filter(|way| way.gateway == ANY).ok_or(ENETUNREACH)?;
        way.device
    } else {
        let device = wanted.device.ok_or(ENODEV)?;
        if !device.up {
            return Err(ENETDOWN);
        }
        device.index
    };
    let route = Entry { dst: wanted.dst, prefix: wanted.prefix, gateway: wanted.gateway, metric: wanted.metric.unwrap_or(0), device };
    if ROUTES.lock().contains(&route) {
        return Err(EEXIST);
    }
    insert(route);
    Ok(())
}

fn delete_route(wanted: Wanted) -> Result<(), i64> {
    let mut routes = ROUTES.lock();
    let found = routes.iter().position(|route| {
        route.dst == wanted.dst
            && route.prefix == wanted.prefix
            && (wanted.gateway == ANY || route.gateway == wanted.gateway)
            && wanted.metric.is_none_or(|metric| route.metric == metric)
            && wanted.device.is_none_or(|device| route.device == device.index)
    });
    routes.remove(found.ok_or(ESRCH)?);
    Ok(())
}

// ------------------------------------------------------------------
// The ioctls.
// ------------------------------------------------------------------

/// An interface ioctl on a socket. Those about addresses and routes are
/// IPv4's (`inet`: an IPv4 or packet socket).
pub fn ioctl(request: u64, arg: u64, inet: bool) -> i64 {
    match run(request, arg, inet) {
        Ok(()) => 0,
        Err(errno) => -errno,
    }
}

fn read<const N: usize>(ptr: u64) -> Result<[u8; N], i64> {
    if !user_range_ok(ptr, N, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; N];
    copy_from_user(ptr, &mut raw);
    Ok(raw)
}

fn run(request: u64, arg: u64, inet: bool) -> Result<(), i64> {
    match request {
        SIOCADDRT | SIOCDELRT if inet => return route_ioctl(request, arg),
        SIOCGIFCONF => return list(arg),
        SIOCGIFADDR | SIOCSIFADDR | SIOCGIFDSTADDR | SIOCGIFBRDADDR | SIOCSIFBRDADDR | SIOCGIFNETMASK | SIOCSIFNETMASK if inet => {}
        SIOCGIFNAME | SIOCGIFFLAGS | SIOCSIFFLAGS | SIOCGIFMETRIC | SIOCGIFMTU | SIOCSIFMTU | SIOCSIFHWADDR | SIOCGIFHWADDR
        | SIOCGIFINDEX | SIOCGIFTXQLEN | SIOCGIFMAP => {}
        _ => return Err(ENOTTY),
    }
    let mut raw: [u8; IFREQ] = read(arg)?;
    let int = i32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let address = [raw[20], raw[21], raw[22], raw[23]];
    let answers = with_kernel_page_table(|| {
        let device = if request == SIOCGIFNAME { device(int as u32) } else { by_name(&raw[..NAME]) }.ok_or(ENODEV)?;
        if matches!(request, SIOCSIFADDR | SIOCSIFBRDADDR | SIOCSIFNETMASK) && raw[16..18] != AF_INET.to_le_bytes() {
            return Err(EINVAL);
        }
        let mut answer = [0u8; IFREQ - NAME];
        let int_answer = |answer: &mut [u8; IFREQ - NAME], value: i32| answer[..4].copy_from_slice(&value.to_le_bytes());
        let ip_answer = |answer: &mut [u8; IFREQ - NAME], ip: Ip| {
            if device.ip == ANY {
                return Err(EADDRNOTAVAIL);
            }
            answer[..2].copy_from_slice(&AF_INET.to_le_bytes());
            answer[4..8].copy_from_slice(&ip);
            Ok(())
        };
        match request {
            SIOCGIFNAME => {
                raw[..NAME].fill(0);
                raw[..device.name.len()].copy_from_slice(device.name.as_bytes());
                int_answer(&mut answer, int);
            }
            SIOCGIFINDEX => int_answer(&mut answer, device.index as i32),
            SIOCGIFFLAGS => answer[..2].copy_from_slice(&flags_of(&device).to_le_bytes()),
            SIOCGIFMETRIC => int_answer(&mut answer, 0),
            SIOCGIFMTU => int_answer(&mut answer, device.mtu as i32),
            SIOCGIFTXQLEN => int_answer(&mut answer, TX_QUEUE_LEN),
            SIOCGIFMAP => {}
            SIOCGIFHWADDR => {
                answer[..2].copy_from_slice(&hardware_type(device.index).to_le_bytes());
                answer[2..8].copy_from_slice(&device.mac);
            }
            // With no other end of its own, the address is that too.
            SIOCGIFADDR | SIOCGIFDSTADDR => ip_answer(&mut answer, device.ip)?,
            SIOCGIFBRDADDR => ip_answer(&mut answer, device.broadcast)?,
            SIOCGIFNETMASK => ip_answer(&mut answer, mask(device.prefix).to_be_bytes())?,
            SIOCSIFADDR => return set_address(&device, address).map(|()| None),
            SIOCSIFNETMASK => return set_mask(&device, address).map(|()| None),
            SIOCSIFBRDADDR => {
                if device.ip == ANY {
                    return Err(EADDRNOTAVAIL);
                }
                if device.broadcast != address {
                    reconfigure(device.index, |device| device.broadcast = address);
                }
                return Ok(None);
            }
            SIOCSIFFLAGS => {
                set_flags(&device, int as u16);
                return Ok(None);
            }
            SIOCSIFMTU => {
                // The least IPv4 works with, and the most a buffer holds.
                let most = if device.index == LO { 65536 } else { super::MTU as i32 };
                if !(68..=most).contains(&int) {
                    return Err(EINVAL);
                }
                if let Some(device) = DEVICES.lock().iter_mut().find(|other| other.index == device.index) {
                    device.mtu = int as usize;
                }
                return Ok(None);
            }
            _ => return Err(EOPNOTSUPP), // the card keeps its own address
        }
        Ok(Some(answer))
    })?;
    if let Some(answer) = answers {
        if !user_range_ok(arg, IFREQ, true) {
            return Err(EFAULT);
        }
        raw[NAME..].copy_from_slice(&answer);
        copy_to_user(arg, &raw);
    }
    Ok(())
}

pub fn hardware_type(device: u32) -> u16 {
    if device == LO { ARPHRD_LOOPBACK } else { ARPHRD_ETHER }
}

/// SIOCGIFCONF: the interfaces that have an address, as many as there's
/// room for; with no buffer, how much room they'd take.
fn list(arg: u64) -> Result<(), i64> {
    let raw: [u8; 16] = read(arg)?;
    let room = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]).max(0) as usize;
    let buffer = u64::from_le_bytes([raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]]);
    let mut used = 0;
    for index in [LO, ETH0] {
        let Some(device) = with_kernel_page_table(|| device(index)).filter(|device| device.ip != ANY) else { continue };
        if buffer != 0 {
            if used + IFREQ > room {
                break;
            }
            let mut entry = [0u8; IFREQ];
            entry[..device.name.len()].copy_from_slice(device.name.as_bytes());
            entry[16..18].copy_from_slice(&AF_INET.to_le_bytes());
            entry[20..24].copy_from_slice(&device.ip);
            if !user_range_ok(buffer + used as u64, IFREQ, true) {
                return Err(EFAULT);
            }
            copy_to_user(buffer + used as u64, &entry);
        }
        used += IFREQ;
    }
    if !user_range_ok(arg, 4, true) {
        return Err(EFAULT);
    }
    copy_to_user(arg, &(used as i32).to_le_bytes());
    Ok(())
}

fn route_ioctl(request: u64, arg: u64) -> Result<(), i64> {
    let raw: [u8; RTENTRY] = read(arg)?;
    let mut name_ptr = [0u8; 8];
    name_ptr.copy_from_slice(&raw[88..96]);
    let name = match u64::from_le_bytes(name_ptr) {
        0 => None,
        ptr => {
            // Up to 15 bytes, stopping at the 0.
            let mut name = [0u8; NAME];
            for (at, byte) in name[..NAME - 1].iter_mut().enumerate() {
                *byte = read::<1>(ptr + at as u64)?[0];
                if *byte == 0 {
                    break;
                }
            }
            Some(name)
        }
    };
    let flags = u16::from_le_bytes([raw[56], raw[57]]);
    with_kernel_page_table(|| {
        let wanted = wanted(&raw, name)?;
        if request == SIOCADDRT { add_route(wanted, flags) } else { delete_route(wanted) }
    })
}

// ------------------------------------------------------------------
// /proc/net.
// ------------------------------------------------------------------

/// /proc/net/dev.
pub fn proc_dev() -> String {
    let mut out = String::from(
        "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
    );
    for device in DEVICES.lock().iter() {
        let [received, received_bytes, sent, sent_bytes] = [0, 1, 2, 3].map(|at| COUNTS[(device.index - 1) as usize][at].load(Ordering::Relaxed));
        let _ = writeln!(
            out,
            "{:>6}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}",
            device.name, received_bytes, received, 0, 0, 0, 0, 0, 0, sent_bytes, sent, 0, 0, 0, 0, 0, 0
        );
    }
    out
}

/// /proc/net/route: addresses in hexadecimal, as a little-endian machine
/// reads them, and each line filled up to 127 characters.
pub fn proc_route() -> String {
    let mut out = String::new();
    let heading = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT";
    let _ = writeln!(out, "{heading:<127}");
    let routes: Vec<Entry> = ROUTES.lock().clone();
    for route in routes {
        let name = device(route.device).map_or("*", |device| device.name);
        let mut flags = RTF_UP;
        if route.gateway != ANY {
            flags |= RTF_GATEWAY;
        }
        if route.prefix == 32 {
            flags |= RTF_HOST;
        }
        let line = format!(
            "{}\t{:08X}\t{:08X}\t{:04X}\t0\t0\t{}\t{:08X}\t0\t0\t0",
            name, route.dst.swap_bytes(), u32::from_le_bytes(route.gateway), flags, route.metric, mask(route.prefix).swap_bytes()
        );
        let _ = writeln!(out, "{line:<127}");
    }
    out
}
