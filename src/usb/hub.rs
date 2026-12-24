// ============================================================
// usb/hub.rs
// Hubs: what they say, and how they're asked (the USB 2.0 specification,
// chapter 11, and USB 3.2's, chapter 10). A blue hub is two: one for USB 2
// and one for USB 3, each at a port of its own.
//
// Nothing here touches a hub, so tests/usb.rs can play one. Talking to them
// is in xhci/hubs.rs.
// ============================================================

use super::describe::{HIGH, SLOW, SUPER};
use super::ports;

// Requests, as `control` takes them: the kind, and which.
pub const DESCRIPTION: u32 = 0xA0 | 6 << 8;
pub const HUB_STATUS: u32 = 0xA0;
pub const PORT_STATUS: u32 = 0xA3;
pub const STATUS_LENGTH: usize = 4;
const CLEAR_HUB: u32 = 0x20 | 1 << 8;
const CLEAR_PORT: u32 = 0x23 | 1 << 8;
const SET_PORT: u32 = 0x23 | 3 << 8;
/// How many hubs are above it (USB 3 only).
const SET_DEPTH: u32 = 0x20 | 12 << 8;

// What a port can be told to do.
pub const ENABLE: u32 = 1;
pub const RESET: u32 = 4;
pub const POWER: u32 = 8;
/// Reset it and the connection to it (USB 3 only).
pub const RESET_ALL: u32 = 28;

/// The most hubs one behind the other.
pub const DEEPEST: usize = 5;

pub fn set_port(feature: u32) -> u32 {
    SET_PORT | feature << 16
}

pub fn clear_port(feature: u32) -> u32 {
    CLEAR_PORT | feature << 16
}

pub fn clear_hub(feature: u32) -> u32 {
    CLEAR_HUB | feature << 16
}

pub fn set_depth(depth: usize) -> u32 {
    SET_DEPTH | (depth as u32) << 16
}

/// Which kind of description to ask for, and how much of it is needed.
pub fn description(usb: u8) -> (u32, usize) {
    if usb == 3 { (DESCRIPTION | 0x2A << 24, 12) } else { (DESCRIPTION | 0x29 << 24, 7) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hub {
    pub ports: u8,
    /// How long it thinks between two transfers to slower devices, as the
    /// controller wants it.
    pub thinks: u32,
    /// How long its ports take to have power, in milliseconds.
    pub power_time: u64,
}

pub fn hub(bytes: &[u8], usb: u8) -> Option<Hub> {
    let (request, length) = description(usb);
    if bytes.len() < length || (bytes[0] as usize) < length || bytes[1] != (request >> 24) as u8 {
        return None;
    }
    // (USB 3 has no way to address more than 15.)
    if bytes[2] == 0 || usb == 3 && bytes[2] > 15 {
        return None;
    }
    let thinks = if usb == 3 { 0 } else { (bytes[3] >> 5 & 0b11) as u32 };
    Some(Hub { ports: bytes[2], thinks, power_time: bytes[5] as u64 * 2 })
}

/// A port's status, as a port of the controller itself would say it. (Of
/// what has changed, only whether it's been plugged in or pulled out.)
pub fn as_register(status: [u8; STATUS_LENGTH], usb: u8) -> u32 {
    let now = u16::from_le_bytes([status[0], status[1]]) as u32;
    let mut state = now & (ports::CONNECTED | ports::ENABLED | ports::RESET);
    let (power, speed) = if usb == 3 {
        (1 << 9, SUPER)
    } else {
        (1 << 8, if now & 1 << 9 != 0 { SLOW } else if now & 1 << 10 != 0 { HIGH } else { 1 })
    };
    if now & power != 0 {
        state |= ports::POWER;
    }
    if status[2] & 1 != 0 {
        state |= ports::PLUGGED;
    }
    state | speed << 10
}

/// What to clear, for what a port's status says has changed.
pub fn changes(status: [u8; STATUS_LENGTH], usb: u8) -> impl Iterator<Item = u32> {
    const USB_2: [u32; 5] = [16, 17, 18, 19, 20];
    const USB_3: [u32; 8] = [16, 0, 0, 19, 20, 29, 25, 26];
    let all: &'static [u32] = if usb == 3 { &USB_3 } else { &USB_2 };
    all.iter().enumerate().filter(move |(bit, feature)| status[2] >> bit & 1 != 0 && **feature != 0).map(|(_, feature)| *feature)
}

/// How often it's asked for news, as the controller wants it: a power of
/// two, in steps of 125 us.
pub fn interval(speed: u32, given: u8) -> u32 {
    if speed >= HIGH {
        given.clamp(1, 16) as u32 - 1
    } else {
        (given.max(1) as u32 * 8).ilog2().clamp(3, 10)
    }
}

/// The way to a device: the hubs' ports, from the controller on, without
/// the controller's own.
pub fn route(ports: &[u8]) -> u32 {
    ports.iter().take(DEEPEST).enumerate().fold(0, |route, (i, port)| route | ((*port).min(15) as u32) << (4 * i))
}
