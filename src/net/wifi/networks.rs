// ============================================================
// net/wifi/networks.rs
// The networks nearby, from what a card hears: the "beacons" that access
// points send. Their layout is the 802.11 standard's; what an Intel card
// says about how it heard them is known from Linux's iwlwifi (fw/api/rx.h),
// read as reference only.
//
// All of it comes from strangers: nothing in it is believed.
// ============================================================

use super::super::Mac;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// How a frame was heard, which the card says in a message before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Heard {
    pub channel: u16,
    /// In dBm, by the antenna that heard it best.
    pub strength: i16,
}

/// The messages the two come in.
pub const HOW_HEARD: u8 = 0xC0;
pub const FRAME: u8 = 0xC1;

impl Heard {
    pub fn read(message: &[u8]) -> Option<Heard> {
        const SIZE: usize = 68;
        /// If an antenna heard nothing.
        const SILENCE: i16 = -128;
        if message.len() < SIZE {
            return None;
        }
        let strength = message[28..30].iter().filter(|below| **below != 0).map(|below| -(*below as i16)).max();
        Some(Heard { channel: u16::from_le_bytes([message[22], message[23]]), strength: strength.unwrap_or(SILENCE) })
    }
}

/// The frame in a message, if it arrived whole.
pub fn frame(message: &[u8]) -> Option<&[u8]> {
    const WHOLE: u8 = 0b11;
    let length = u16::from_le_bytes(message.get(..2)?.try_into().ok()?) as usize;
    let status = message.get(4 + length..8 + length)?;
    (status[0] & WHOLE == WHOLE).then(|| &message[4..4 + length])
}

/// What it takes to join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    Open,
    Wep,
    Wpa,
    Wpa2,
    /// Either, during the change.
    Wpa2And3,
    Wpa3,
    /// A user name too, as companies and universities have it.
    Company,
    /// Something newer.
    Other,
}

impl fmt::Display for Security {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad(match self {
            Security::Open => "open",
            Security::Wep => "WEP",
            Security::Wpa => "WPA",
            Security::Wpa2 => "WPA2",
            Security::Wpa2And3 => "WPA2/WPA3",
            Security::Wpa3 => "WPA3",
            Security::Company => "company",
            Security::Other => "other",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub access_point: Mac,
    /// Empty if it's hidden.
    pub name: Vec<u8>,
    pub channel: u16,
    pub strength: i16,
    pub security: Security,
}

/// The items in a frame's body: a kind, a length and that many bytes.
struct Items<'a>(&'a [u8]);

impl<'a> Iterator for Items<'a> {
    type Item = (u8, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let (&[kind, length], rest) = self.0.split_first_chunk()?;
        let (data, rest) = rest.split_at_checked(length as usize)?;
        self.0 = rest;
        Some((kind, data))
    }
}

/// What WPA2's item says of how to prove who one is.
fn security(item: &[u8]) -> Option<Security> {
    let list = |at: usize| {
        let count = u16::from_le_bytes(item.get(at..at + 2)?.try_into().ok()?) as usize;
        item.get(at + 2..at + 2 + 4 * count)
    };
    let ciphers = list(6)?;
    let ways = list(8 + ciphers.len())?;
    let has = |kinds: &[u8]| ways.chunks_exact(4).any(|way| way[..3] == [0x00, 0x0F, 0xAC] && kinds.contains(&way[3]));
    Some(match (has(&[2, 4, 6]), has(&[8, 9, 24, 25])) {
        (true, true) => Security::Wpa2And3,
        (true, false) => Security::Wpa2,
        (false, true) => Security::Wpa3,
        (false, false) if has(&[1, 3, 5, 11, 12, 13]) => Security::Company,
        (false, false) => Security::Other,
    })
}

impl Network {
    /// From a beacon, or the answer to a question for networks; None if the
    /// frame is something else.
    pub fn read(frame: &[u8], heard: Heard) -> Option<Network> {
        const BEACON: u8 = 0x80;
        const ANSWER: u8 = 0x50;
        const HEADER: usize = 24;
        /// Time, how often, and what it can do.
        const FIXED: usize = 12;
        const NEEDS_KEY: u8 = 1 << 4;
        const LONGEST_NAME: usize = 32;
        const WPA: [u8; 4] = [0x00, 0x50, 0xF2, 1];
        if !matches!(*frame.first()?, BEACON | ANSWER) {
            return None;
        }
        let access_point: Mac = frame.get(16..22)?.try_into().ok()?;
        let body = frame.get(HEADER..)?;
        let ability = *body.get(10)?;
        let mut network = Network {
            access_point,
            name: Vec::new(),
            channel: heard.channel,
            strength: heard.strength,
            security: if ability & NEEDS_KEY != 0 { Security::Wep } else { Security::Open },
        };
        let mut newer = None;
        for (kind, data) in Items(body.get(FIXED..)?) {
            match (kind, data) {
                (0, name) if name.len() <= LONGEST_NAME && name.iter().any(|byte| *byte != 0) => network.name = name.to_vec(),
                // (One can be heard on the channel next to its own.)
                (3, &[channel]) | (61, &[channel, ..]) if channel != 0 => network.channel = channel as u16,
                (48, item) => newer = Some(security(item).unwrap_or(Security::Other)),
                (221, item) if item.starts_with(&WPA) => network.security = Security::Wpa,
                _ => {}
            }
        }
        network.security = newer.unwrap_or(network.security);
        Some(network)
    }

    /// Its name for people to read. Nothing in it can control a terminal.
    pub fn shown_name(&self) -> String {
        if self.name.is_empty() {
            return String::from("(hidden)");
        }
        String::from_utf8_lossy(&self.name).chars().map(|c| if c.is_control() { '?' } else { c }).collect()
    }
}

/// The networks found so far.
#[derive(Default)]
pub struct Networks(Vec<Network>);

impl Networks {
    /// More than this aren't kept.
    pub const MOST: usize = 256;

    pub fn add(&mut self, network: Network) {
        let full = self.0.len() >= Self::MOST;
        match self.0.iter_mut().find(|known| known.access_point == network.access_point) {
            Some(known) => {
                known.strength = known.strength.max(network.strength);
                if known.name.is_empty() {
                    known.name = network.name;
                }
            }
            None if full => {}
            None => self.0.push(network),
        }
    }

    /// The strongest first.
    pub fn sorted(mut self) -> Vec<Network> {
        self.0.sort_by_key(|network| core::cmp::Reverse(network.strength));
        self.0
    }
}
