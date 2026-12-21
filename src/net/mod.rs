// ============================================================
// net/mod.rs
// Velora's IPv4 network: one Ethernet card (virtio_net.rs) and the
// loopback, with ARP, IPv4 and ICMP, as Linux's net/ipv4 (arp.c,
// ip_input.c, ip_output.c, icmp.c, route.c) behaves for them. Sockets on
// top are in inet.rs.
//
// The interface is set up as QEMU's user-mode network expects: address
// 10.0.2.15/24, gateway (and the host) 10.0.2.2. There's no DHCP yet.
//
// Packets are handled by one kernel thread, the network thread: the
// card's interrupt only wakes it. It takes what the card received, and
// what was sent to a local address (the loopback), and answers ARP
// requests and pings, hands packets to sockets, and retries ARP.
// Everything here runs under the kernel's page table.
//
// Not yet: fragments (dropped
// when received, and a packet bigger than the card's MTU is EMSGSIZE
// instead of being split), routing between interfaces, and IPv6.
// ============================================================

pub mod inet;
pub mod tcp;
pub mod virtio_net;

use crate::scheduler::{self, Channel};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU16, Ordering, AtomicUsize};

/// The identification of the next packet sent.
static IP_ID: AtomicU16 = AtomicU16::new(1);

/// An identification for a packet sent whole by a raw socket.
pub(crate) fn next_ip_id() -> u16 {
    IP_ID.fetch_add(1, Ordering::Relaxed)
}
use spin::Mutex;
use virtio_net::VirtioNet;

pub type Ip = [u8; 4];
pub type Mac = [u8; 6];

pub const ANY: Ip = [0, 0, 0, 0];
pub const LOOPBACK: Ip = [127, 0, 0, 1];
pub const BROADCAST: Ip = [255, 255, 255, 255];
const BROADCAST_MAC: Mac = [0xFF; 6];

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;

const ETH_IP: u16 = 0x0800;
const ETH_ARP: u16 = 0x0806;
const ETH_HEADER: usize = 14;
/// Frames shorter than this are padded, as a card does on the wire.
const ETH_MIN_FRAME: usize = 60;

/// The card's MTU, and the loopback's (Linux's lo: 65536, so any packet
/// IPv4 can carry).
pub const MTU: usize = 1500;
const LOOPBACK_MTU: usize = 65535;

/// Linux's ip_default_ttl.
pub const DEFAULT_TTL: u8 = 64;
const IP_DF: u16 = 0x4000;
/// ICMP errors are sent with this precedence (IPTOS_PREC_INTERNETCONTROL).
const TOS_INTERNET_CONTROL: u8 = 0xC0;
const TOS_MASK: u8 = 0x1E;

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_DEST_UNREACH: u8 = 3;
const ICMP_ECHO: u8 = 8;
const ICMP_TIME_EXCEEDED: u8 = 11;
const ICMP_PARAMETER_PROBLEM: u8 = 12;
const ICMP_PROT_UNREACH: u8 = 2;
const ICMP_PORT_UNREACH: u8 = 3;

/// How long an ARP answer is kept, how long between tries, and how many
/// tries before the packets waiting for it are dropped (Linux: about 30 s
/// reachable, and mcast_solicit 3 tries a second apart).
const ARP_KEEP: u64 = 60_000_000_000;
const ARP_RETRY: u64 = 1_000_000_000;
const ARP_TRIES: u8 = 3;
/// Packets held per address waiting for ARP (Linux's unres_qlen: 101).
const ARP_QUEUE: usize = 101;
/// How often the network thread looks without being woken.
const POLL_NANOS: u64 = 50_000_000;

/// The Ethernet interface's settings.
#[derive(Clone, Copy)]
pub struct Interface {
    pub mac: Mac,
    pub ip: Ip,
    pub prefix: u8,
    pub gateway: Ip,
}

impl Interface {
    fn mask(&self) -> u32 {
        if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix) }
    }

    fn in_subnet(&self, ip: Ip) -> bool {
        u32::from_be_bytes(ip) & self.mask() == u32::from_be_bytes(self.ip) & self.mask()
    }

    fn subnet_broadcast(&self) -> Ip {
        (u32::from_be_bytes(self.ip) | !self.mask()).to_be_bytes()
    }
}

static CARD: Mutex<Option<VirtioNet>> = Mutex::new(None);
static IFACE: Mutex<Option<Interface>> = Mutex::new(None);
static ARP: Mutex<Arp> = Mutex::new(Arp { entries: Vec::new(), pending: Vec::new() });
/// Packets sent to a local address, waiting for the network thread.
static LOOPBACK_QUEUE: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
/// The bytes in it, and the most there may be: past that packets are lost,
/// as Linux drops them when its backlog is full.
static LOOPBACK_QUEUED: AtomicUsize = AtomicUsize::new(0);
const LOOPBACK_QUEUED_MAX: usize = 2 << 20;

fn loop_back(packet: Vec<u8>) {
    if LOOPBACK_QUEUED.load(Ordering::Relaxed) + packet.len() > LOOPBACK_QUEUED_MAX {
        return;
    }
    LOOPBACK_QUEUED.fetch_add(packet.len(), Ordering::Relaxed);
    LOOPBACK_QUEUE.lock().push_back(packet);
    wake();
}
/// What the network thread sleeps on (its address is the channel).
static WAKE: u8 = 0;

fn channel() -> Channel {
    &WAKE as *const u8 as Channel
}

/// Wake the network thread. Callable from an interrupt handler.
pub fn wake() {
    scheduler::wake(channel());
}

pub fn interface() -> Option<Interface> {
    *IFACE.lock()
}

// ------------------------------------------------------------------
// Starting up.
// ------------------------------------------------------------------

/// Find the network card, start it, and start the network thread (which
/// serves the loopback even with no card).
pub fn init() {
    let devices = crate::pci::scan();
    crate::serial_println!("[pci]   {} device functions found", devices.len());
    match VirtioNet::probe(&devices) {
        Some(card) => {
            let mac = card.mac;
            let irq = card.irq_line();
            crate::serial_println!(
                "[net]   virtio-net: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, IRQ {}, link {}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], irq,
                if card.link_up() { "up" } else { "down" }
            );
            *IFACE.lock() = Some(Interface { mac, ip: [10, 0, 2, 15], prefix: 24, gateway: [10, 0, 2, 2] });
            *CARD.lock() = Some(card);
            unmask_irq(irq);
        }
        None => {
            crate::serial_println!("[net]   no network card (virtio-net) found: loopback only");
        }
    }
    scheduler::spawn(network_thread);
}

/// Let interrupt line `irq` through the PICs (and the cascade line, for
/// the second one).
fn unmask_irq(irq: u8) {
    if irq >= 16 {
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut pics = crate::interrupts::PICS.lock();
        let [mut first, mut second] = unsafe { pics.read_masks() };
        if irq < 8 {
            first &= !(1 << irq);
        } else {
            second &= !(1 << (irq - 8));
            first &= !(1 << 2);
        }
        unsafe { pics.write_masks(first, second) };
    });
}

fn network_thread() -> ! {
    scheduler::set_current_name(b"net");
    loop {
        // Armed before looking, so a wake while working isn't lost.
        let wait = scheduler::Wait::new(&[channel()], Some(crate::time::uptime_nanos() + POLL_NANOS));
        let frames = CARD.lock().as_mut().map(VirtioNet::receive).unwrap_or_default();
        for frame in frames {
            ethernet_input(&frame);
        }
        // Bounded, so a flood to the loopback can't keep the card waiting.
        for _ in 0..256 {
            let Some(packet) = LOOPBACK_QUEUE.lock().pop_front() else { break };
            LOOPBACK_QUEUED.fetch_sub(packet.len(), Ordering::Relaxed);
            ip_input(&packet, true);
        }
        arp_timers();
        tcp::timers();
        if LOOPBACK_QUEUE.lock().is_empty() {
            wait.sleep();
        }
    }
}

// ------------------------------------------------------------------
// Checksums and byte order.
// ------------------------------------------------------------------

fn be16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn sum_words(data: &[u8], mut sum: u32) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for word in &mut chunks {
        sum += u16::from_be_bytes([word[0], word[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    sum
}

fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// The Internet checksum (RFC 1071) of `data`: 0 over data that already
/// holds its own correct checksum.
pub fn checksum(data: &[u8]) -> u16 {
    fold(sum_words(data, 0))
}

fn ip(bytes: &[u8], at: usize) -> Ip {
    [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]
}

pub fn is_multicast(ip: Ip) -> bool {
    (224..240).contains(&ip[0])
}

// ------------------------------------------------------------------
// Routing.
// ------------------------------------------------------------------

/// Where a packet to some address goes.
#[derive(Clone, Copy)]
pub struct Route {
    /// The address it's really sent to (0.0.0.0 means the loopback).
    pub dst: Ip,
    /// The source address it gets if the socket hasn't one.
    pub src: Ip,
    pub local: bool,
    pub broadcast: bool,
    next_hop: Ip,
    pub mtu: usize,
}

/// Whether `ip` is one of Velora's own addresses (the loopback's
/// 127.0.0.0/8, or the card's).
pub fn is_local(ip: Ip) -> bool {
    ip[0] == 127 || interface().is_some_and(|iface| iface.ip == ip)
}

/// Whether `ip` is a broadcast address: everyone's, or the subnet's.
pub fn is_broadcast(ip: Ip) -> bool {
    ip == BROADCAST || interface().is_some_and(|iface| iface.prefix < 31 && iface.subnet_broadcast() == ip)
}

/// The route to `dst`, as `ip_route_output_key_hash_rcu` finds it: a
/// local address goes to the loopback, with itself as the source (0.0.0.0
/// is the loopback's 127.0.0.1); anything else needs the card, directly
/// within its subnet or else through the gateway (ENETUNREACH without
/// it).
pub fn route(dst: Ip) -> Result<Route, i64> {
    const ENETUNREACH: i64 = 101;
    let dst = if dst == ANY { LOOPBACK } else { dst };
    if is_local(dst) {
        return Ok(Route { dst, src: dst, local: true, broadcast: false, next_hop: dst, mtu: LOOPBACK_MTU });
    }
    let iface = interface().ok_or(ENETUNREACH)?;
    let broadcast = is_broadcast(dst);
    let next_hop = if broadcast || is_multicast(dst) || iface.in_subnet(dst) { dst } else { iface.gateway };
    Ok(Route { dst, src: iface.ip, local: false, broadcast, next_hop, mtu: MTU })
}

/// The route to `dst` for a socket sending from `src` (0.0.0.0 if it
/// hasn't an address): one that has sends to 0.0.0.0 as to itself.
pub fn route_from(dst: Ip, src: Ip) -> Result<Route, i64> {
    route(if dst == ANY { src } else { dst })
}

// ------------------------------------------------------------------
// Sending.
// ------------------------------------------------------------------

/// Send `payload` as an IPv4 packet of `protocol` along `route`. EMSGSIZE
/// if it doesn't fit the route's MTU (it isn't fragmented). `df`: set
/// "don't fragment", as a socket's packets have it (IP_PMTUDISC_WANT) and
/// the kernel's own ICMP messages don't.
pub fn send(route: &Route, src: Ip, protocol: u8, ttl: u8, tos: u8, df: bool, payload: &[u8]) -> Result<(), i64> {
    const EMSGSIZE: i64 = 90;
    let total = 20 + payload.len();
    if total > route.mtu {
        return Err(EMSGSIZE);
    }
    let mut packet = Vec::with_capacity(total);
    packet.extend_from_slice(&[0x45, tos]);
    packet.extend_from_slice(&(total as u16).to_be_bytes());
    // An identification for each, DF or not: Linux's sockets have
    // `ignore_df`, so `ip_select_ident_segs` gives them one too.
    packet.extend_from_slice(&IP_ID.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    packet.extend_from_slice(&(if df { IP_DF } else { 0 }).to_be_bytes());
    packet.extend_from_slice(&[ttl, protocol, 0, 0]);
    packet.extend_from_slice(&src);
    packet.extend_from_slice(&route.dst);
    let sum = checksum(&packet[..20]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet.extend_from_slice(payload);
    send_packet(route, packet)
}

/// Send a whole IPv4 packet, header and all, along `route`.
pub fn send_packet(route: &Route, packet: Vec<u8>) -> Result<(), i64> {
    const EMSGSIZE: i64 = 90;
    if packet.len() > route.mtu {
        return Err(EMSGSIZE);
    }
    if route.local {
        loop_back(packet);
        return Ok(());
    }
    let mac = if route.broadcast {
        // Velora is one of everyone: it hears its own broadcasts, as
        // `ip_mc_output` loops them back.
        loop_back(packet.clone());
        BROADCAST_MAC
    } else if is_multicast(route.dst) {
        // RFC 1112's mapping: 01:00:5e and the address's low 23 bits.
        [0x01, 0x00, 0x5E, route.dst[1] & 0x7F, route.dst[2], route.dst[3]]
    } else {
        match arp_lookup(route.next_hop) {
            Some(mac) => mac,
            None => {
                arp_hold(route.next_hop, packet);
                return Ok(());
            }
        }
    };
    send_frame(mac, ETH_IP, &packet);
    Ok(())
}

fn send_frame(dst: Mac, ethertype: u16, payload: &[u8]) {
    let Some(iface) = interface() else { return };
    let mut frame = Vec::with_capacity((ETH_HEADER + payload.len()).max(ETH_MIN_FRAME));
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&iface.mac);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame.resize(frame.len().max(ETH_MIN_FRAME), 0);
    if let Some(card) = CARD.lock().as_mut() {
        card.send(&frame);
    }
}

// ------------------------------------------------------------------
// ARP.
// ------------------------------------------------------------------

struct ArpEntry {
    ip: Ip,
    mac: Mac,
    expires: u64,
}

/// Packets for an address not resolved yet, as Linux's neighbour queue.
struct Pending {
    ip: Ip,
    packets: VecDeque<Vec<u8>>,
    tries: u8,
    next_try: u64,
}

struct Arp {
    entries: Vec<ArpEntry>,
    pending: Vec<Pending>,
}

fn arp_lookup(ip: Ip) -> Option<Mac> {
    let now = crate::time::uptime_nanos();
    ARP.lock().entries.iter().find(|e| e.ip == ip && e.expires > now).map(|e| e.mac)
}

/// Hold `packet` until `ip` is resolved, asking for it if nobody has yet.
fn arp_hold(ip: Ip, packet: Vec<u8>) {
    let ask = {
        let mut arp = ARP.lock();
        match arp.pending.iter_mut().find(|p| p.ip == ip) {
            Some(pending) => {
                if pending.packets.len() >= ARP_QUEUE {
                    pending.packets.pop_front(); // the oldest goes, as Linux does
                }
                pending.packets.push_back(packet);
                false
            }
            None => {
                let mut packets = VecDeque::new();
                packets.push_back(packet);
                arp.pending.push(Pending { ip, packets, tries: 1, next_try: crate::time::uptime_nanos() + ARP_RETRY });
                true
            }
        }
    };
    if ask {
        arp_request(ip);
    }
}

fn arp_packet(op: u16, sender_mac: Mac, sender_ip: Ip, target_mac: Mac, target_ip: Ip) -> [u8; 28] {
    let mut out = [0u8; 28];
    out[0..2].copy_from_slice(&1u16.to_be_bytes()); // Ethernet
    out[2..4].copy_from_slice(&ETH_IP.to_be_bytes());
    out[4] = 6;
    out[5] = 4;
    out[6..8].copy_from_slice(&op.to_be_bytes());
    out[8..14].copy_from_slice(&sender_mac);
    out[14..18].copy_from_slice(&sender_ip);
    out[18..24].copy_from_slice(&target_mac);
    out[24..28].copy_from_slice(&target_ip);
    out
}

fn arp_request(ip: Ip) {
    let Some(iface) = interface() else { return };
    send_frame(BROADCAST_MAC, ETH_ARP, &arp_packet(1, iface.mac, iface.ip, [0; 6], ip));
}

/// An ARP packet, as `arp_process`: learn the sender if it's asking for
/// Velora or is known already, and answer a request for Velora's address.
fn arp_input(data: &[u8]) {
    let Some(iface) = interface() else { return };
    if data.len() < 28 || be16(data, 0) != 1 || be16(data, 2) != ETH_IP || data[4] != 6 || data[5] != 4 {
        return;
    }
    let op = be16(data, 6);
    let mut sender_mac = [0u8; 6];
    sender_mac.copy_from_slice(&data[8..14]);
    let sender_ip = ip(data, 14);
    let target_ip = ip(data, 24);
    let for_us = target_ip == iface.ip;
    if sender_mac[0] & 1 != 0 {
        return; // a multicast sender is bogus
    }
    let released = if sender_ip != ANY {
        let mut arp = ARP.lock();
        let expires = crate::time::uptime_nanos() + ARP_KEEP;
        let known = arp.entries.iter().position(|e| e.ip == sender_ip);
        match known {
            Some(i) => {
                arp.entries[i].mac = sender_mac;
                arp.entries[i].expires = expires;
            }
            None if for_us => arp.entries.push(ArpEntry { ip: sender_ip, mac: sender_mac, expires }),
            None => {}
        }
        let waiting = arp.pending.iter().position(|p| p.ip == sender_ip);
        waiting.map(|i| arp.pending.swap_remove(i).packets)
    } else {
        None
    };
    if op == 1 && for_us {
        send_frame(sender_mac, ETH_ARP, &arp_packet(2, iface.mac, iface.ip, sender_mac, sender_ip));
    }
    for packet in released.into_iter().flatten() {
        send_frame(sender_mac, ETH_IP, &packet);
    }
}

/// Ask again for addresses still unresolved, and give up on those asked
/// for three times.
fn arp_timers() {
    let now = crate::time::uptime_nanos();
    let mut ask = Vec::new();
    {
        let mut arp = ARP.lock();
        arp.entries.retain(|e| e.expires > now);
        arp.pending.retain_mut(|p| {
            if p.next_try > now {
                return true;
            }
            if p.tries >= ARP_TRIES {
                return false;
            }
            p.tries += 1;
            p.next_try = now + ARP_RETRY;
            ask.push(p.ip);
            true
        });
    }
    for ip in ask {
        arp_request(ip);
    }
}

// ------------------------------------------------------------------
// Receiving.
// ------------------------------------------------------------------

fn ethernet_input(frame: &[u8]) {
    let Some(iface) = interface() else { return };
    if frame.len() < ETH_HEADER {
        return;
    }
    let dst = &frame[0..6];
    if dst != iface.mac && dst != BROADCAST_MAC {
        return;
    }
    match be16(frame, 12) {
        ETH_ARP => arp_input(&frame[ETH_HEADER..]),
        ETH_IP => ip_input(&frame[ETH_HEADER..], false),
        _ => {}
    }
}

/// An IPv4 packet, as `ip_rcv` and `ip_local_deliver` check it: version,
/// header length and checksum, total length; then only what's for Velora
/// (one of its addresses, or a broadcast) is kept, fragments are dropped,
/// raw sockets get a copy, and the protocol has it.
fn ip_input(packet: &[u8], from_loopback: bool) {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return;
    }
    let ihl = (packet[0] & 0x0F) as usize * 4;
    if ihl < 20 || ihl > packet.len() || checksum(&packet[..ihl]) != 0 {
        return;
    }
    let total = be16(packet, 2) as usize;
    if total < ihl || total > packet.len() {
        return;
    }
    let packet = &packet[..total];
    if be16(packet, 6) & 0x3FFF != 0 {
        return; // a fragment: no reassembly yet
    }
    let (src, dst) = (ip(packet, 12), ip(packet, 16));
    let broadcast = is_broadcast(dst);
    if !from_loopback && !broadcast && interface().is_none_or(|iface| iface.ip != dst) {
        return; // not ours, and Velora doesn't forward
    }
    let protocol = packet[9];
    let raw_took_it = inet::deliver_raw(packet, protocol, src, dst);
    match protocol {
        PROTO_ICMP => icmp_input(packet, ihl, src, dst, broadcast),
        PROTO_UDP => {
            // Of a wrong length or checksum: dropped. To a port nobody
            // has: port unreachable (a broadcast, nothing).
            let udp = &packet[ihl..];
            if !udp_ok(udp, src, dst) {
                return;
            }
            let data = &udp[8..be16(udp, 4) as usize];
            let taken = inet::deliver_udp(data, (src, be16(udp, 0)), (dst, be16(udp, 2)), broadcast);
            if !taken && !broadcast {
                icmp_error(packet, ICMP_DEST_UNREACH, ICMP_PORT_UNREACH);
            }
        }
        PROTO_TCP => {
            if !broadcast {
                tcp::input(&packet[ihl..], src, dst);
            }
        }
        _ => {
            if !raw_took_it && !broadcast {
                icmp_error(packet, ICMP_DEST_UNREACH, ICMP_PROT_UNREACH);
            }
        }
    }
}

/// The checksum of a UDP datagram or TCP segment, which covers the
/// addresses too: 0 over one that holds its own correct checksum.
pub fn transport_checksum(protocol: u8, udp: &[u8], src: Ip, dst: Ip) -> u16 {
    let mut sum = sum_words(&src, 0);
    sum = sum_words(&dst, sum);
    sum += protocol as u32 + udp.len() as u32;
    fold(sum_words(udp, sum))
}

/// Whether a UDP datagram is whole: its length fits what came, and its
/// checksum is right (or 0: it has none).
fn udp_ok(udp: &[u8], src: Ip, dst: Ip) -> bool {
    if udp.len() < 8 {
        return false;
    }
    let len = be16(udp, 4) as usize;
    (8..=udp.len()).contains(&len) && (be16(udp, 6) == 0 || transport_checksum(PROTO_UDP, &udp[..len], src, dst) == 0)
}

/// An ICMP message for Velora: an echo request is answered (not a
/// broadcast one: icmp_echo_ignore_broadcasts), an echo reply goes to the
/// ping socket it's for, and an error to the UDP or TCP socket whose packet
/// it quotes.
fn icmp_input(packet: &[u8], ihl: usize, src: Ip, dst: Ip, broadcast: bool) {
    let icmp = &packet[ihl..];
    if icmp.len() < 8 || checksum(icmp) != 0 {
        return;
    }
    match icmp[0] {
        ICMP_ECHO => {
            if broadcast {
                return;
            }
            let mut reply = icmp.to_vec();
            reply[0] = ICMP_ECHO_REPLY;
            reply[2] = 0;
            reply[3] = 0;
            let sum = checksum(&reply);
            reply[2..4].copy_from_slice(&sum.to_be_bytes());
            if let Ok(route) = route(src) {
                let _ = send(&route, dst, PROTO_ICMP, DEFAULT_TTL, packet[1], false, &reply);
            }
        }
        ICMP_ECHO_REPLY => inet::deliver_echo_reply(icmp, src, dst),
        ICMP_DEST_UNREACH | ICMP_TIME_EXCEEDED | ICMP_PARAMETER_PROBLEM => {
            // The IP header of what was sent, and at least 8 bytes more:
            // for UDP its whole header, for TCP the ports and number.
            let quoted = &icmp[8..];
            if quoted.len() < 20 {
                return;
            }
            let ihl = (quoted[0] & 0x0F) as usize * 4;
            if ihl < 20 || quoted.len() < ihl + 8 || is_broadcast(ip(quoted, 16)) {
                return;
            }
            let from = (ip(quoted, 12), be16(quoted, ihl));
            let to = (ip(quoted, 16), be16(quoted, ihl + 2));
            let Some((errno, hard)) = inet::icmp_errno(icmp[0], icmp[1]) else { return };
            match quoted[9] {
                PROTO_UDP => inet::udp_error(errno, hard, from, to),
                PROTO_TCP => {
                    let seq = u32::from_be_bytes(ip(quoted, ihl + 4));
                    // "Fragmentation needed" says what would have fit.
                    let too_big = icmp[0] == ICMP_DEST_UNREACH && icmp[1] == 4;
                    tcp::error(errno, from, to, seq, if too_big { (be16(icmp, 6) as usize).max(576) } else { 0 });
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Send an ICMP error about `packet` back to its sender, as `__icmp_send`:
/// never about a broadcast, a fragment after the first, or an ICMP error;
/// carrying as much of the packet as fits in 576 bytes.
fn icmp_error(packet: &[u8], kind: u8, code: u8) {
    let ihl = (packet[0] & 0x0F) as usize * 4;
    let (src, dst) = (ip(packet, 12), ip(packet, 16));
    if src == ANY || is_broadcast(src) || is_multicast(src) || is_broadcast(dst) || is_multicast(dst) {
        return;
    }
    if packet[9] == PROTO_ICMP {
        let inner = packet.get(ihl).copied().unwrap_or(0);
        if !matches!(inner, 0 | 8 | 13 | 14 | 15 | 16 | 17 | 18) {
            return; // an error about an error
        }
    }
    let room = 576 - 20 - 8;
    let quoted = &packet[..packet.len().min(room)];
    let mut message = Vec::with_capacity(8 + quoted.len());
    message.extend_from_slice(&[kind, code, 0, 0, 0, 0, 0, 0]);
    message.extend_from_slice(quoted);
    let sum = checksum(&message);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    let tos = (packet[1] & TOS_MASK) | TOS_INTERNET_CONTROL;
    if let Ok(route) = route(src) {
        // From the address it was sent to, which is Velora's.
        let _ = send(&route, dst, PROTO_ICMP, DEFAULT_TTL, tos, false, &message);
    }
}
