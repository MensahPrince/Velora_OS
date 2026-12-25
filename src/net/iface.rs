// ============================================================
// net/iface.rs
// The network interfaces, `lo` and (with a card) `eth0`, their settings,
// and the routing table, as Linux's net/ipv4/devinet.c, fib_frontend.c
// and net/core/dev_ioctl.c have them. Programs change them through the
// ioctls here (`ifconfig`, `route`, a DHCP client), or through netlink
// (netlink.rs: `ip`); /proc/net/dev, /proc/net/route and /proc/net/arp
// show them.
//
// An interface has up to 8 addresses. The first in each network is its
// primary one there, and brings the route to that network while the
// interface is up; others in the same network are secondary, and go when
// it does. Taking the interface down, or its last address away, drops
// every route through it.
//
// eth0 starts down, with no address: /etc/network brings it up at boot
// and starts `udhcpc`, which asks for one by DHCP.
//
// Not there: aliases for the ioctls (eth0:1), and other routing tables.
// ============================================================

use crate::error::Error;
use crate::personality::linux::errno::{EACCES, EADDRNOTAVAIL, EAFNOSUPPORT, EEXIST, EFAULT, EHOSTUNREACH, EINVAL, ENETDOWN, ENETUNREACH, ENOBUFS, ENODEV, ENOENT, ENOTTY, EOPNOTSUPP, ESRCH};
use crate::cred;
use super::{Ip, Mac, ANY};
use crate::scheduler::with_kernel_page_table;
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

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

pub const IFF_UP: u16 = 0x1;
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
pub const TX_QUEUE_LEN: i32 = 1000;
/// struct ifreq, whose name is the first 16 bytes; and struct rtentry.
const IFREQ: usize = 40;
pub const NAME: usize = 16;
const RTENTRY: usize = 120;

pub const LO: u32 = 1;
pub const ETH0: u32 = 2;
/// The Wi-Fi card, which there is once it has started.
pub const WLAN0: u32 = 3;
const MOST: usize = 3;

/// Scopes and types of routes and addresses, and who made a route
/// (RT_SCOPE_*, RTN_*, RTPROT_*).
pub const SCOPE_UNIVERSE: u8 = 0;
pub const SCOPE_LINK: u8 = 253;
pub const SCOPE_HOST: u8 = 254;
pub const SCOPE_NOWHERE: u8 = 255;
pub const UNICAST: u8 = 1;
pub const LOCAL: u8 = 2;
pub const BROADCAST: u8 = 3;
pub const BLACKHOLE: u8 = 6;
pub const UNREACHABLE: u8 = 7;
pub const PROHIBIT: u8 = 8;
pub const PROTO_KERNEL: u8 = 2;
const PROTO_BOOT: u8 = 3;

/// IFA_F_SECONDARY, IFA_F_PERMANENT and IFA_F_NOPREFIXROUTE.
const SECONDARY: u32 = 0x01;
pub const PERMANENT: u32 = 0x80;
pub const NO_PREFIX_ROUTE: u32 = 0x200;

pub const ADDRESSES: usize = 8;
/// The most routes there can be: they're kept on the kernel's heap.
const ROUTES_MAX: usize = 4096;

/// One address of an interface.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Address {
    pub ip: Ip,
    pub prefix: u8,
    /// 0.0.0.0: none given.
    pub broadcast: Ip,
    pub scope: u8,
    pub flags: u32,
    pub label: [u8; NAME],
}

impl Address {
    pub fn holds(&self, ip: Ip) -> bool {
        (u32::from_be_bytes(ip) ^ u32::from_be_bytes(self.ip)) & mask(self.prefix) == 0
    }

    pub fn secondary(&self) -> bool {
        self.flags & SECONDARY != 0
    }

    fn network(&self) -> u32 {
        u32::from_be_bytes(self.ip) & mask(self.prefix)
    }

    /// The route to its network.
    fn route(&self, device: u32) -> Option<Entry> {
        (!self.secondary() && self.flags & NO_PREFIX_ROUTE == 0 && self.prefix < 32 && device != LO).then(|| Entry {
            dst: self.network(),
            prefix: self.prefix,
            gateway: ANY,
            metric: 0,
            device,
            source: self.ip,
            kind: UNICAST,
            scope: SCOPE_LINK,
            protocol: PROTO_KERNEL,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Device {
    pub index: u32,
    pub name: &'static str,
    pub mac: Mac,
    pub up: bool,
    flags: u16,
    addresses: [Option<Address>; ADDRESSES],
    pub mtu: usize,
}

impl Device {
    pub fn addresses(&self) -> impl Iterator<Item = Address> {
        self.addresses.into_iter().flatten()
    }

    /// The first address: the one the ioctls are about.
    fn first(&self) -> Option<Address> {
        self.addresses[0]
    }

    /// The address to send to `to` from: a primary one in its network, or
    /// else the first (`inet_select_addr`).
    pub fn source(&self, to: Ip) -> Ip {
        let near = self.addresses().find(|own| !own.secondary() && own.holds(to));
        near.or(self.first()).map_or(ANY, |own| own.ip)
    }
}

/// One route. With no gateway, what it leads to is on the wire itself. One
/// of a kind that refuses has no interface (0).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub dst: u32,
    pub prefix: u8,
    pub gateway: Ip,
    pub metric: u32,
    pub device: u32,
    /// The address to send from (0.0.0.0: the interface's).
    pub source: Ip,
    pub kind: u8,
    pub scope: u8,
    pub protocol: u8,
}

/// In the order of their indexes.
static DEVICES: Mutex<Vec<Device>> = Mutex::new(Vec::new());
/// In the order /proc/net/route shows them: by destination, the longer
/// prefix and then the lower metric first.
static ROUTES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// Per interface: packets and bytes received, packets and bytes sent.
static COUNTS: [[AtomicU64; 4]; MOST] = [const { [const { AtomicU64::new(0) }; 4] }; MOST];

pub fn mask(prefix: u8) -> u32 {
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

fn with_first(address: Address) -> [Option<Address>; ADDRESSES] {
    let mut all = [None; ADDRESSES];
    all[0] = Some(address);
    all
}

pub fn label(name: &str) -> [u8; NAME] {
    let mut out = [0u8; NAME];
    out[..name.len()].copy_from_slice(name.as_bytes());
    out
}

pub fn init(mac: Option<Mac>) {
    let loopback = Address { ip: super::LOOPBACK, prefix: 8, broadcast: ANY, scope: SCOPE_HOST, flags: PERMANENT, label: label("lo") };
    let mut devices = DEVICES.lock();
    devices.push(Device {
        index: LO,
        name: "lo",
        mac: [0; 6],
        up: true,
        flags: 0,
        addresses: with_first(loopback),
        mtu: 65536,
    });
    if let Some(mac) = mac {
        devices.push(card_device(ETH0, "eth0", mac));
    }
}

fn card_device(index: u32, name: &'static str, mac: Mac) -> Device {
    Device { index, name, mac, up: false, flags: IFF_MULTICAST, addresses: [None; ADDRESSES], mtu: super::MTU }
}

/// The Wi-Fi card has started.
pub fn add_wireless(mac: Mac) {
    {
        let mut devices = DEVICES.lock();
        if devices.iter().any(|device| device.index == WLAN0) {
            return;
        }
        devices.push(card_device(WLAN0, "wlan0", mac));
    }
    super::netlink::link_changed(WLAN0);
}

pub fn device(index: u32) -> Option<Device> {
    DEVICES.lock().iter().find(|device| device.index == index).copied()
}

/// The interface of this name (up to its first 0).
pub fn by_name(name: &[u8]) -> Option<Device> {
    let name = name.split(|&b| b == 0).next().unwrap_or(&[]);
    DEVICES.lock().iter().find(|device| device.name.as_bytes() == name).copied()
}

/// A card's interface, while it's up.
pub fn card(index: u32) -> Option<Device> {
    device(index).filter(|device| device.up && index != LO)
}

/// The card to use where nothing says which: the first that's up and has a
/// link.
pub fn usual_card() -> u32 {
    let cards = [ETH0, WLAN0].into_iter().filter_map(card);
    cards.into_iter().find(running).map_or(ETH0, |device| device.index)
}

/// Every interface.
pub fn all() -> Vec<Device> {
    DEVICES.lock().clone()
}

/// The interface whose own address `ip` is.
pub fn owner(ip: Ip) -> Option<Device> {
    // All of 127.0.0.0/8 is the loopback's.
    let ours = |device: &&Device| device.up && device.addresses().any(|own| own.ip == ip || (device.index == LO && own.holds(ip)));
    DEVICES.lock().iter().find(ours).copied().filter(|_| ip != ANY)
}

/// Whether `ip` is an interface's broadcast address: one it was given, or
/// the last of one of its networks.
pub fn is_broadcast(ip: Ip) -> bool {
    let of = |own: Address| own.broadcast == ip || (!own.secondary() && broadcast_of(own.ip, own.prefix) == ip);
    ip != ANY && DEVICES.lock().iter().any(|device| device.up && device.addresses().any(of))
}

/// The routes, in order.
pub fn routes() -> Vec<Entry> {
    ROUTES.lock().clone()
}

/// The local table: Velora's own addresses and the broadcast ones, which
/// aren't kept but follow from the addresses.
pub fn local_routes() -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for device in all() {
        if !device.up {
            continue;
        }
        for own in device.addresses() {
            let base = Entry {
                dst: u32::from_be_bytes(own.ip), prefix: 32, gateway: ANY, metric: 0, device: device.index,
                source: own.ip, kind: LOCAL, scope: SCOPE_HOST, protocol: PROTO_KERNEL,
            };
            out.push(base);
            if own.secondary() {
                continue;
            }
            if device.index == LO {
                out.push(Entry { dst: own.network(), prefix: own.prefix, ..base });
            }
            for broadcast in [broadcast_of(own.ip, own.prefix), own.broadcast] {
                let route = Entry { dst: u32::from_be_bytes(broadcast), kind: BROADCAST, scope: SCOPE_LINK, ..base };
                if broadcast != ANY && !out.contains(&route) {
                    out.push(route);
                }
            }
        }
    }
    out.sort_by_key(|route| (route.dst, 32 - route.prefix));
    out
}

/// The route to `dst`, through `device` unless that's 0: the longest
/// prefix, then the lowest metric. The errno if it's one that refuses.
pub fn lookup(dst: Ip, device: u32) -> Option<Result<Entry, Error>> {
    let dst = u32::from_be_bytes(dst);
    let routes = ROUTES.lock();
    let matching = routes.iter().filter(|route| dst & mask(route.prefix) == route.dst && (device == 0 || route.device == device));
    // (`min_by_key` keeps the first of equals.)
    matching.min_by_key(|route| (32 - route.prefix, route.metric)).map(|route| match route.kind {
        BLACKHOLE => Err(EINVAL),
        UNREACHABLE => Err(EHOSTUNREACH),
        PROHIBIT => Err(EACCES),
        _ => Ok(*route),
    })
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

/// Held while something is looked at and then changed, so that two
/// programs' changes don't mix.
static CHANGING: Mutex<()> = Mutex::new(());

pub fn changing() -> spin::MutexGuard<'static, ()> {
    CHANGING.lock()
}

/// Change interface `index` in place.
fn update(index: u32, change: impl FnOnce(&mut Device)) {
    if let Some(device) = DEVICES.lock().iter_mut().find(|device| device.index == index) {
        change(device);
    }
}

/// Put a route among those there: `after` others just like it, or before
/// them, so that it's the one used.
fn insert(route: Entry, after: bool) -> Result<(), Error> {
    let mut routes = ROUTES.lock();
    if routes.len() >= ROUTES_MAX {
        return Err(ENOBUFS);
    }
    let key = |r: &Entry| (r.dst, 32 - r.prefix, r.metric);
    let place = |other: &Entry| if after { key(other) > key(&route) } else { key(other) >= key(&route) };
    let at = routes.iter().position(place).unwrap_or(routes.len());
    routes.insert(at, route);
    Ok(())
}

fn broadcast_of(ip: Ip, prefix: u8) -> Ip {
    if prefix < 31 { (u32::from_be_bytes(ip) | !mask(prefix)).to_be_bytes() } else { ANY }
}

/// Give interface `index` another address, as `__inet_insert_ifa`:
/// EEXIST if it has it. The route to its network comes with it.
pub fn add_address(index: u32, mut new: Address) -> Result<(), Error> {
    let device = device(index).ok_or(ENODEV)?;
    new.flags &= !SECONDARY;
    let mut count = 0;
    for own in device.addresses() {
        count += 1;
        if own.prefix == new.prefix && own.holds(new.ip) {
            if own.ip == new.ip {
                return Err(EEXIST);
            }
            if own.scope != new.scope {
                return Err(EINVAL);
            }
            new.flags |= SECONDARY;
        }
    }
    if count == ADDRESSES {
        return Err(ENOBUFS);
    }
    update(index, |device| device.addresses[count] = Some(new));
    super::netlink::address_changed(true, index, &new);
    if device.up {
        if let Some(route) = new.route(index) {
            // As `fib_magic`, which appends.
            if insert(route, true).is_ok() {
                super::netlink::route_changed(true, &route);
            }
        }
    }
    Ok(())
}

/// Take an address away, as `__inet_del_ifa`: a primary one takes the
/// secondary ones of its network along (promote_secondaries is off, as
/// Linux has it by default), and the routes that send from it go.
pub fn delete_address(index: u32, old: &Address) {
    let Some(device) = device(index) else { return };
    let with_it = |own: &Address| !old.secondary() && own.secondary() && own.prefix == old.prefix && own.holds(old.ip);
    let mut left = [None; ADDRESSES];
    let mut gone: Vec<Address> = Vec::new();
    let mut count = 0;
    for own in device.addresses() {
        if own == *old || with_it(&own) {
            gone.push(own);
        } else {
            left[count] = Some(own);
            count += 1;
        }
    }
    // The secondary ones first.
    gone.sort_by_key(|own| !own.secondary());
    update(index, |device| device.addresses = left);
    for own in &gone {
        super::netlink::address_changed(false, index, own);
        let mut dropped = Vec::new();
        ROUTES.lock().retain(|route| {
            let goes = route.device == index && route.source == own.ip;
            if goes {
                dropped.push(*route);
            }
            !goes
        });
        for route in dropped {
            super::netlink::route_changed(false, &route);
        }
    }
    if count == 0 {
        ROUTES.lock().retain(|route| route.device != index);
    }
    super::arp_flush(index, false);
}

/// Replace the first address (and with it those secondary to it), or give
/// one if there's none: what the ioctls do. `None` only takes it away.
fn replace_first(index: u32, new: Option<Address>) -> Result<(), Error> {
    if let Some(old) = device(index).and_then(|device| device.first()) {
        delete_address(index, &old);
    }
    let Some(new) = new else { return Ok(()) };
    add_address(index, new)?;
    // First again, before those of other networks.
    update(index, |device| {
        let count = device.addresses().count();
        device.addresses[..count].rotate_right(1);
    });
    Ok(())
}

fn set_address(device: &Device, ip: Ip) -> Result<(), Error> {
    let prefix = class_prefix(ip).ok_or(EINVAL)?;
    if device.first().is_some_and(|own| own.ip == ip) {
        return Ok(());
    }
    let lo = device.index == LO;
    replace_first(device.index, (ip != ANY).then(|| Address {
        ip,
        prefix,
        broadcast: if lo { ANY } else { broadcast_of(ip, prefix) },
        scope: if ip[0] == 127 { SCOPE_HOST } else { SCOPE_UNIVERSE },
        flags: PERMANENT,
        label: label(device.name),
    }))
}

fn set_mask(device: &Device, wanted: Ip) -> Result<(), Error> {
    let own = device.first().ok_or(EADDRNOTAVAIL)?;
    let prefix = prefix_of(wanted).ok_or(EINVAL)?;
    if prefix == own.prefix {
        return Ok(());
    }
    // The usual broadcast address goes with it, one of its own stays.
    let usual = device.index != LO && own.broadcast == broadcast_of(own.ip, own.prefix);
    let broadcast = if usual { broadcast_of(own.ip, prefix) } else { own.broadcast };
    replace_first(device.index, Some(Address { prefix, broadcast, ..own }))
}

pub fn set_flags(device: &Device, flags: u16) {
    let index = device.index;
    let up = flags & IFF_UP != 0;
    update(index, |device| device.flags = flags & IFF_SETTABLE);
    if up != device.up {
        update(index, |device| device.up = up);
        ROUTES.lock().retain(|route| route.device != index);
        super::arp_flush(index, true);
        if up {
            for route in device.addresses().filter_map(|own| own.route(index)) {
                if insert(route, true).is_ok() {
                    super::netlink::route_changed(true, &route);
                }
            }
        } else {
            super::packet::went_down(index);
        }
    }
    if up != device.up || flags & IFF_SETTABLE != device.flags {
        super::netlink::link_changed(index);
    }
}

pub fn set_mtu(device: &Device, mtu: i32) -> Result<(), Error> {
    // The least IPv4 works with, and the most a buffer holds.
    if !(MTU_MIN..=mtu_max(device.index)).contains(&mtu) {
        return Err(EINVAL);
    }
    if mtu as usize != device.mtu {
        update(device.index, |device| device.mtu = mtu as usize);
        super::netlink::link_changed(device.index);
    }
    Ok(())
}

pub const MTU_MIN: i32 = 68;

pub fn mtu_max(index: u32) -> i32 {
    if index == LO { 65536 } else { super::MTU as i32 }
}

pub fn flags_of(device: &Device) -> u16 {
    let kind = if device.index == LO { IFF_LOOPBACK } else { IFF_BROADCAST };
    device.flags | kind | if device.up { IFF_UP } else { 0 } | if running(device) { IFF_RUNNING } else { 0 }
}

/// Whether it's up and has a link.
pub fn running(device: &Device) -> bool {
    device.up && (device.index == LO || super::link_up(device.index))
}

/// A route to add or delete, as asked for: what isn't given isn't
/// compared when deleting.
#[derive(Clone, Copy, Default)]
pub struct Wanted {
    pub dst: u32,
    pub prefix: u8,
    pub gateway: Ip,
    pub metric: Option<u32>,
    pub device: Option<u32>,
    pub source: Ip,
    /// RTN_*, or 0 for any; RT_SCOPE_NOWHERE for any; 0 for any.
    pub kind: u8,
    pub scope: u8,
    pub protocol: u8,
    /// RTNH_F_ONLINK: the gateway is on the wire, whatever the routes say.
    pub on_link: bool,
}

/// What to do about a route there already, or not (NLM_F_*).
#[derive(Clone, Copy)]
pub struct Mode {
    pub create: bool,
    pub exclusive: bool,
    pub replace: bool,
    pub append: bool,
}

/// What SIOCADDRT and SIOCDELRT ask for, checked as
/// `rtentry_to_fib_config`.
fn wanted(raw: &[u8; RTENTRY], name: Option<[u8; NAME]>) -> Result<Wanted, Error> {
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
        Some(name) => Some(by_name(&name).ok_or(ENODEV)?.index),
        None => None,
    };
    let gateway = if family(24) == AF_INET { address(24) } else { ANY };
    let refuses = flags & RTF_REJECT != 0;
    Ok(Wanted {
        dst,
        prefix,
        gateway,
        metric: (metric != 0).then(|| (metric as i32 - 1) as u32),
        device,
        kind: if refuses { UNREACHABLE } else { 0 },
        scope: SCOPE_NOWHERE,
        ..Wanted::default()
    })
}

/// Add a route, as `fib_table_insert`: its gateway has to be on the wire,
/// and its source address one of ours.
pub fn add_route(wanted: &Wanted, mode: Mode) -> Result<(), Error> {
    if wanted.source != ANY && owner(wanted.source).is_none() {
        return Err(EINVAL);
    }
    let refuses = matches!(wanted.kind, BLACKHOLE | UNREACHABLE | PROHIBIT);
    if wanted.device.is_some_and(|index| device(index).is_none()) {
        return Err(ENODEV);
    }
    let down = wanted.device.and_then(device).is_some_and(|device| !device.up);
    let on = if refuses {
        if wanted.gateway != ANY || wanted.device.is_some() {
            return Err(EINVAL);
        }
        0
    } else if wanted.gateway != ANY {
        if owner(wanted.gateway).is_some() {
            return Err(EINVAL);
        }
        if down {
            return Err(ENETDOWN);
        }
        match wanted.device {
            Some(index) if wanted.on_link => index,
            on => match lookup(wanted.gateway, on.unwrap_or(0)) {
                Some(Ok(way)) if way.gateway == ANY => way.device,
                _ => return Err(ENETUNREACH),
            },
        }
    } else {
        let index = wanted.device.ok_or(ENODEV)?;
        if down {
            return Err(ENETDOWN);
        }
        index
    };
    let usual_scope = if refuses || wanted.gateway != ANY { SCOPE_UNIVERSE } else { SCOPE_LINK };
    let route = Entry {
        dst: wanted.dst,
        prefix: wanted.prefix,
        gateway: wanted.gateway,
        metric: wanted.metric.unwrap_or(0),
        device: on,
        source: wanted.source,
        kind: if wanted.kind == 0 { UNICAST } else { wanted.kind },
        scope: if wanted.scope == SCOPE_NOWHERE { usual_scope } else { wanted.scope },
        protocol: if wanted.protocol == 0 { PROTO_BOOT } else { wanted.protocol },
    };
    let mut replaced = false;
    {
        let mut routes = ROUTES.lock();
        let alike = |other: &Entry| other.dst == route.dst && other.prefix == route.prefix && other.metric == route.metric;
        match routes.iter().position(alike) {
            Some(_) if mode.exclusive => return Err(EEXIST),
            Some(at) if mode.replace => {
                if routes[at] == route {
                    return Ok(());
                }
                if routes.contains(&route) {
                    return Err(EEXIST);
                }
                routes[at] = route;
                replaced = true;
            }
            Some(_) if routes.contains(&route) => return Err(EEXIST),
            _ if !mode.create => return Err(ENOENT),
            _ => {}
        }
    }
    if !replaced {
        insert(route, mode.append)?;
    }
    super::netlink::route_changed(true, &route);
    Ok(())
}

pub fn delete_route(wanted: &Wanted) -> Result<(), Error> {
    let matches = |route: &Entry| {
        route.dst == wanted.dst
            && route.prefix == wanted.prefix
            && (wanted.gateway == ANY || route.gateway == wanted.gateway)
            && wanted.metric.is_none_or(|metric| route.metric == metric)
            && wanted.device.is_none_or(|device| route.device == device)
            && (wanted.source == ANY || route.source == wanted.source)
            && (wanted.kind == 0 || route.kind == wanted.kind)
            && (wanted.scope == SCOPE_NOWHERE || route.scope == wanted.scope)
            && (wanted.protocol == 0 || route.protocol == wanted.protocol)
    };
    let route = {
        let mut routes = ROUTES.lock();
        let at = routes.iter().position(matches).ok_or(ESRCH)?;
        routes.remove(at)
    };
    super::netlink::route_changed(false, &route);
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

fn read<const N: usize>(ptr: u64) -> Result<[u8; N], Error> {
    if !user_range_ok(ptr, N, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; N];
    copy_from_user(ptr, &mut raw);
    Ok(raw)
}

fn run(request: u64, arg: u64, inet: bool) -> Result<(), Error> {
    match request {
        SIOCADDRT | SIOCDELRT if inet => return cred::require(cred::CAP_NET_ADMIN).and_then(|()| route_ioctl(request, arg)),
        SIOCGIFCONF => return list(arg),
        SIOCGIFADDR | SIOCSIFADDR | SIOCGIFDSTADDR | SIOCGIFBRDADDR | SIOCSIFBRDADDR | SIOCGIFNETMASK | SIOCSIFNETMASK if inet => {}
        SIOCGIFNAME | SIOCGIFFLAGS | SIOCSIFFLAGS | SIOCGIFMETRIC | SIOCGIFMTU | SIOCSIFMTU | SIOCSIFHWADDR | SIOCGIFHWADDR
        | SIOCGIFINDEX | SIOCGIFTXQLEN | SIOCGIFMAP => {}
        _ => return Err(ENOTTY),
    }
    let mut raw: [u8; IFREQ] = read(arg)?;
    if matches!(request, SIOCSIFADDR | SIOCSIFBRDADDR | SIOCSIFNETMASK | SIOCSIFFLAGS | SIOCSIFMTU | SIOCSIFHWADDR) {
        cred::require(cred::CAP_NET_ADMIN)?;
    }
    let int = i32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
    let address = [raw[20], raw[21], raw[22], raw[23]];
    let answers = with_kernel_page_table(|| {
        let _changing = changing();
        let device = if request == SIOCGIFNAME { device(int as u32) } else { by_name(&raw[..NAME]) }.ok_or(ENODEV)?;
        if matches!(request, SIOCSIFADDR | SIOCSIFBRDADDR | SIOCSIFNETMASK) && raw[16..18] != AF_INET.to_le_bytes() {
            return Err(EINVAL);
        }
        let mut answer = [0u8; IFREQ - NAME];
        let int_answer = |answer: &mut [u8; IFREQ - NAME], value: i32| answer[..4].copy_from_slice(&value.to_le_bytes());
        let ip_answer = |answer: &mut [u8; IFREQ - NAME], of: fn(Address) -> Ip| {
            let ip = of(device.first().ok_or(EADDRNOTAVAIL)?);
            answer[..2].copy_from_slice(&AF_INET.to_le_bytes());
            answer[4..8].copy_from_slice(&ip);
            Ok::<(), Error>(())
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
            SIOCGIFADDR | SIOCGIFDSTADDR => ip_answer(&mut answer, |own| own.ip)?,
            SIOCGIFBRDADDR => ip_answer(&mut answer, |own| own.broadcast)?,
            SIOCGIFNETMASK => ip_answer(&mut answer, |own| mask(own.prefix).to_be_bytes())?,
            SIOCSIFADDR => return set_address(&device, address).map(|()| None),
            SIOCSIFNETMASK => return set_mask(&device, address).map(|()| None),
            SIOCSIFBRDADDR => {
                let own = device.first().ok_or(EADDRNOTAVAIL)?;
                if own.broadcast != address {
                    replace_first(device.index, Some(Address { broadcast: address, ..own }))?;
                }
                return Ok(None);
            }
            SIOCSIFFLAGS => {
                set_flags(&device, int as u16);
                return Ok(None);
            }
            SIOCSIFMTU => {
                return set_mtu(&device, int).map(|()| None);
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
fn list(arg: u64) -> Result<(), Error> {
    let raw: [u8; 16] = read(arg)?;
    let room = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]).max(0) as usize;
    let buffer = u64::from_le_bytes([raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]]);
    let mut used = 0;
    for index in [LO, ETH0, WLAN0] {
        let Some(device) = with_kernel_page_table(|| device(index)) else { continue };
        for own in device.addresses() {
            if buffer != 0 {
                if used + IFREQ > room {
                    break;
                }
                let mut entry = [0u8; IFREQ];
                entry[..NAME].copy_from_slice(&own.label);
                entry[16..18].copy_from_slice(&AF_INET.to_le_bytes());
                entry[20..24].copy_from_slice(&own.ip);
                if !user_range_ok(buffer + used as u64, IFREQ, true) {
                    return Err(EFAULT);
                }
                copy_to_user(buffer + used as u64, &entry);
            }
            used += IFREQ;
        }
    }
    if !user_range_ok(arg, 4, true) {
        return Err(EFAULT);
    }
    copy_to_user(arg, &(used as i32).to_le_bytes());
    Ok(())
}

fn route_ioctl(request: u64, arg: u64) -> Result<(), Error> {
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
        let _changing = changing();
        let wanted = wanted(&raw, name)?;
        if request == SIOCDELRT {
            return delete_route(&wanted);
        }
        if flags & RTF_GATEWAY != 0 && wanted.gateway == ANY {
            return Err(EINVAL);
        }
        add_route(&wanted, Mode { create: true, exclusive: false, replace: false, append: false })
    })
}

// ------------------------------------------------------------------
// /proc/net.
// ------------------------------------------------------------------

/// Packets and bytes received, packets and bytes sent.
pub fn counts(device: u32) -> [u64; 4] {
    [0, 1, 2, 3].map(|at| COUNTS[(device - 1) as usize][at].load(Ordering::Relaxed))
}

/// /proc/net/dev.
pub fn proc_dev() -> String {
    let mut out = String::from(
        "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
    );
    for device in DEVICES.lock().iter() {
        let [received, received_bytes, sent, sent_bytes] = counts(device.index);
        let _ = writeln!(
            out,
            "{:>6}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}",
            device.name, received_bytes, received, 0, 0, 0, 0, 0, 0, sent_bytes, sent, 0, 0, 0, 0, 0, 0
        );
    }
    out
}

/// /proc/net/wireless: how well each Wi-Fi card hears what it's connected to,
/// from 0 (not connected) to 70, as Linux makes it from the strength.
pub fn proc_wireless() -> String {
    let mut out = String::from(
        "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n \
         face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n",
    );
    if let Some(device) = device(WLAN0) {
        let strength = super::wifi::strength();
        let link = strength.map_or(0, |strength| strength.clamp(-109, -40) + 110);
        let _ = writeln!(
            out,
            "{:>6}: {:04x}  {:3}.  {:3}.  {:3}. {:6} {:6} {:6} {:6} {:6}   {:6}",
            device.name, 0, link, strength.unwrap_or(-256), -256, 0, 0, 0, 0, 0, 0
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
    for route in routes() {
        let name = device(route.device).map_or("*", |device| device.name);
        let mut flags = RTF_UP;
        if route.gateway != ANY {
            flags |= RTF_GATEWAY;
        }
        if route.kind != UNICAST {
            flags |= RTF_REJECT;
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

/// /proc/net/arp.
pub fn proc_arp() -> String {
    let mut out = String::from("IP address       HW type     Flags       HW address            Mask     Device\n");
    for super::Neighbour { device, ip, mac, permanent } in super::neighbours() {
        let text = format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        // ATF_COM (0x2) with an address, ATF_PERM (0x4).
        let flags = if permanent { 0x6 } else if mac.is_some() { 0x2 } else { 0 };
        let mac = mac.unwrap_or_default();
        let name = self::device(device).map_or("", |device| device.name);
        let _ = writeln!(
            out,
            "{text:<16} 0x{:<10x}0x{flags:<10x}{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}     *        {name}",
            ARPHRD_ETHER, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
    }
    out
}
