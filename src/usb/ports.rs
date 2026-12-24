// ============================================================
// usb/ports.rs
// A controller's ports: which kind each is, and what its register says
// (the xHCI specification, 5.4.8 and 7.2). A blue socket is two ports, one
// for USB 2 and one for USB 3; what's plugged in shows up at one of them.
// ============================================================

use alloc::vec::Vec;

pub const CONNECTED: u32 = 1 << 0;
pub const ENABLED: u32 = 1 << 1;
/// Reset what's plugged in. It's cleared once that's done.
pub const RESET: u32 = 1 << 4;
pub const POWER: u32 = 1 << 9;
/// It has been plugged in or pulled out.
pub const PLUGGED: u32 = 1 << 17;
/// Reset it and the connection to it (USB 3 only).
pub const RESET_ALL: u32 = 1 << 31;
/// What has changed since it was last looked at. Cleared by writing them.
pub const CHANGES: u32 = 0x7F << 17;
/// What stays as it is when it's written back: the power, the light, and
/// what wakes the PC. Everything else does something, or can't be written:
/// writing ENABLED back would switch the port off.
const KEPT: u32 = POWER | 0b11 << 14 | 0b111 << 25;

/// What to write to a port's register to do only what `bits` say.
pub fn with(state: u32, bits: u32) -> u32 {
    state & KEPT | bits
}

/// How fast what's plugged in is, as a number for the controller. With USB 2
/// it's known only once the port has been reset.
pub fn speed(state: u32) -> u32 {
    state >> 10 & 0xF
}

pub fn speed_name(speed: u32) -> &'static str {
    match speed {
        1 => "12 Mb/s",
        2 => "1.5 Mb/s",
        3 => "480 Mb/s",
        4 => "5 Gb/s",
        5.. => "10 Gb/s or more",
        0 => "speed not known",
    }
}

/// Some ports of one kind: one of the controller's list of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    /// 2 or 3.
    pub usb: u8,
    /// Counting from 1.
    pub first: u8,
    pub count: u8,
}

impl Group {
    /// From the first three words. None if it's nothing we know.
    pub fn read(words: [u32; 3]) -> Option<Group> {
        let (usb, name) = ((words[0] >> 24) as u8, words[1].to_le_bytes());
        let (first, count) = (words[2] as u8, (words[2] >> 8) as u8);
        let known = name == *b"USB " && matches!(usb, 2 | 3) && first != 0 && count != 0;
        known.then_some(Group { usb, first, count })
    }
}

/// Which kind each of `count` ports is: 2, 3, or 0 for one that no group
/// has, or groups of both kinds, which is left alone.
pub fn kinds(groups: &[Group], count: usize) -> Vec<u8> {
    let kind_of = |port: usize| {
        let mut kinds = groups.iter().filter(|g| (g.first as usize..g.first as usize + g.count as usize).contains(&port)).map(|g| g.usb);
        let kind = kinds.next().unwrap_or(0);
        if kinds.all(|other| other == kind) { kind } else { 0 }
    };
    (1..=count).map(kind_of).collect()
}
