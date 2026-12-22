// ============================================================
// net/packet.rs
// Packet sockets (AF_PACKET), as Linux's net/packet/af_packet.c: whole
// Ethernet frames, sent and received on an interface whether or not it
// has an address. A DHCP client needs them, to ask for one.
//
// A SOCK_RAW socket has the Ethernet header in what it sends and
// receives; for a SOCK_DGRAM one the kernel adds and removes it. One for
// a protocol (ETH_P_IP, say) sees what comes in of that; one for
// ETH_P_ALL sees everything, going out as well.
//
// They're inet.rs `Sock`s of `Kind::Packet`, and share its queue, waiting
// and common options. Not there: SOCK_PACKET, the SOL_PACKET options
// (rings, PACKET_AUXDATA, memberships), and filters.
// ============================================================

use super::iface::{self, LO};
use super::inet::{self, Held, Kind, Name, Sock};
use crate::scheduler::{self, with_kernel_page_table};
use crate::socket::Buffers;
use crate::user_copy::{copy_from_user, user_range_ok};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

const ENXIO: i64 = 6;
const EFAULT: i64 = 14;
const ENODEV: i64 = 19;
const EINVAL: i64 = 22;
const EMSGSIZE: i64 = 90;
const EOPNOTSUPP: i64 = 95;
const ENETDOWN: i64 = 100;

pub const AF_PACKET: u16 = 17;
const ETH_P_ALL: u16 = 3;
const MSG_OOB: u64 = 1;

pub const PACKET_HOST: u8 = 0;
pub const PACKET_BROADCAST: u8 = 1;
pub const PACKET_MULTICAST: u8 = 2;
pub const PACKET_OUTGOING: u8 = 4;

/// struct sockaddr_ll, and what of it comes before the address.
const ADDRESS: usize = 20;
const ADDRESS_HEAD: usize = 12;
const HEADER: usize = super::ETH_HEADER;

/// What a packet socket is for.
#[derive(Clone, Copy, Default)]
pub struct Link {
    /// SOCK_DGRAM: without the Ethernet header.
    pub cooked: bool,
    /// The protocol received (0: none), and the interface (0: any).
    pub protocol: u16,
    pub index: u32,
}

/// How many there are: with none, nothing is looked for or copied.
static OPEN: AtomicUsize = AtomicUsize::new(0);

pub fn opened() {
    OPEN.fetch_add(1, Ordering::Relaxed);
}

pub fn closed() {
    OPEN.fetch_sub(1, Ordering::Relaxed);
}

fn address(protocol: u16, index: u32, kind: u8, mac: Option<super::Mac>) -> [u8; ADDRESS] {
    let mut out = [0u8; ADDRESS];
    out[0..2].copy_from_slice(&AF_PACKET.to_le_bytes());
    out[2..4].copy_from_slice(&protocol.to_be_bytes());
    out[4..8].copy_from_slice(&index.to_le_bytes());
    if let Some(mac) = mac {
        out[8..10].copy_from_slice(&iface::hardware_type(index).to_le_bytes());
        out[10] = kind;
        out[11] = 6;
        out[12..18].copy_from_slice(&mac);
    }
    out
}

/// A frame passed `device`, whole: every packet socket it's for gets a
/// copy. What goes out is only for ETH_P_ALL, and not for its `sender`.
pub fn tap(device: u32, kind: u8, frame: &[u8], sender: Option<&Sock>) {
    if OPEN.load(Ordering::Relaxed) == 0 || frame.len() < HEADER {
        return;
    }
    let protocol = super::be16(frame, 12);
    let mut from = [0u8; 6];
    from.copy_from_slice(&frame[6..12]);
    let name = Name { raw: address(protocol, device, kind, Some(from)), len: ADDRESS };
    for sock in inet::all_sockets() {
        if sock.kind != Kind::Packet || sender.is_some_and(|sender| core::ptr::eq(sender, &*sock)) {
            continue;
        }
        let link = sock.state.lock().link;
        let wanted = link.protocol == ETH_P_ALL || (link.protocol == protocol && kind != PACKET_OUTGOING);
        if link.protocol != 0 && wanted && (link.index == 0 || link.index == device) {
            inet::queue(&sock, if link.cooked { &frame[HEADER..] } else { frame }, name);
        }
    }
}

/// An IP packet on the loopback, which has no Ethernet header but an
/// empty one is shown.
pub fn tap_loopback(kind: u8, packet: &[u8]) {
    if OPEN.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut frame = Vec::with_capacity(HEADER + packet.len());
    frame.extend_from_slice(&[0; 12]);
    frame.extend_from_slice(&super::ETH_IP.to_be_bytes());
    frame.extend_from_slice(packet);
    tap(LO, kind, &frame, None);
}

/// Interface `device` was taken down: the sockets bound to it are told.
pub fn went_down(device: u32) {
    for sock in inet::all_sockets() {
        if sock.kind != Kind::Packet {
            continue;
        }
        {
            let mut state = sock.state.lock();
            if state.link.index != device {
                continue;
            }
            state.error = ENETDOWN;
            state.events.input += 1;
        }
        scheduler::wake(sock.channel());
    }
}

/// A struct sockaddr_ll from the program.
fn read_address(ptr: u64, len: u64) -> Result<[u8; ADDRESS], i64> {
    if (len as i32) < ADDRESS as i32 || len as i32 > 128 {
        return Err(EINVAL);
    }
    if !user_range_ok(ptr, ADDRESS, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; ADDRESS];
    copy_from_user(ptr, &mut raw);
    Ok(raw)
}

/// packet_bind: the interface (0 for all) and, unless it's 0, the
/// protocol.
pub(super) fn bind(held: &Held, addr: u64, len: u64) -> Result<i64, i64> {
    let raw = read_address(addr, len)?;
    if u16::from_le_bytes([raw[0], raw[1]]) != AF_PACKET {
        return Err(EINVAL);
    }
    let protocol = u16::from_be_bytes([raw[2], raw[3]]);
    let index = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let up = if index == 0 { true } else { with_kernel_page_table(|| iface::device(index)).ok_or(ENODEV)?.up };
    held.with(|state| {
        state.link.index = index;
        if protocol != 0 {
            state.link.protocol = protocol;
        }
        if !up {
            state.error = ENETDOWN;
        }
    });
    Ok(0)
}

/// getsockname: the interface's own address, cut where it ends.
pub(super) fn name(held: &Held) -> Name {
    let link = held.with(|state| state.link);
    let device = with_kernel_page_table(|| iface::device(link.index));
    Name { raw: address(link.protocol, link.index, 0, device.map(|device| device.mac)), len: if device.is_some() { ADDRESS_HEAD + 6 } else { ADDRESS_HEAD } }
}

/// packet_snd: one frame, on the interface given or bound to.
pub(super) fn send(held: &Held, buffers: Buffers, flags: u64, dest: Option<(u64, u64)>) -> Result<i64, i64> {
    let link = held.with(|state| state.link);
    let (index, protocol, to) = match dest {
        None => (link.index, link.protocol, [0; 6]),
        Some((addr, len)) => {
            let raw = read_address(addr, len)?;
            let mut to = [0u8; 6];
            to.copy_from_slice(&raw[12..18]);
            (u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]), u16::from_be_bytes([raw[2], raw[3]]), to)
        }
    };
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    let device = with_kernel_page_table(|| iface::device(index)).ok_or(ENXIO)?;
    if !device.up {
        return Err(ENETDOWN);
    }
    let error = held.with(|state| core::mem::take(&mut state.error));
    if error != 0 {
        return Err(error);
    }
    let len = buffers.total()?;
    let header = if link.cooked { 0 } else { HEADER };
    if len > device.mtu.min(super::LOOPBACK_MTU) + header {
        return Err(EMSGSIZE);
    }
    if len < header {
        return Err(EINVAL);
    }
    let data = buffers.gather(0, len)?;
    with_kernel_page_table(|| {
        let mut frame = Vec::with_capacity(HEADER + data.len());
        if link.cooked {
            frame.extend_from_slice(&to);
            frame.extend_from_slice(&device.mac);
            frame.extend_from_slice(&protocol.to_be_bytes());
        }
        frame.extend_from_slice(&data);
        drop(data);
        super::transmit(index, frame, Some(held.sock()));
    });
    Ok(len as i64)
}
