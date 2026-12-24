// ============================================================
// net/wifi/settings.rs
// What Intel's Wi-Fi firmware is told and says, apart from the card:
// commands as bytes, and the settings a card was made with, which it hands
// over in sections. Linux's iwl-nvm-parse.c was read as reference only.
// ============================================================

use alloc::string::String;
use alloc::vec::Vec;

/// The sections of settings that are used.
pub const SECTION_VERSION: u16 = 1;
/// Which channels may be used.
pub const SECTION_RULES: u16 = 3;
pub const SECTION_ADDRESS: u16 = 11;
pub const SECTION_RADIO: u16 = 12;
/// How much of a section is asked for at a time.
pub const PIECE: u16 = 2048;
/// No card has as much as this.
pub const MOST: usize = 32 << 10;

/// A command: its group and what it is, a number that its answer repeats,
/// and what it says. Those of a group (not 0) have a longer header, with
/// the length.
pub fn command((group, command): (u8, u8), number: u16, data: &[u8]) -> Vec<u8> {
    let [low, high] = number.to_le_bytes();
    let [short, long] = (data.len() as u16).to_le_bytes();
    let header = [command, group, low, high, short, long, 0, 0];
    [&header[..if group == 0 { 4 } else { 8 }], data].concat()
}

/// The first piece of a command is this long at most, and the others.
const FIRST_PIECE: usize = 20;
const NEXT_PIECES: usize = 2048;

/// The pieces a command of so many bytes at `at` is sent in.
pub fn pieces(at: u64, length: usize) -> Vec<(u64, usize)> {
    let mut pieces = alloc::vec![(at, length.min(FIRST_PIECE))];
    let rest = (FIRST_PIECE..length).step_by(NEXT_PIECES);
    pieces.extend(rest.map(|from| (at + from as u64, NEXT_PIECES.min(length - from))));
    pieces
}

/// An entry of a send ring: where the pieces of what's to be sent are.
pub fn ring_entry(pieces: &[(u64, usize)]) -> [u8; 128] {
    let mut entry = [0; 128];
    entry[3] = pieces.len() as u8;
    for ((at, length), slot) in pieces.iter().zip(entry[4..124].chunks_exact_mut(6)) {
        slot[..4].copy_from_slice(&(*at as u32).to_le_bytes());
        slot[4..].copy_from_slice(&((*length as u16) << 4 | (at >> 32) as u16 & 0xF).to_le_bytes());
    }
    entry
}

/// Ask for a piece of a section.
pub fn ask_for(section: u16, from: u16) -> [u8; 8] {
    let ([a, b], [c, d], [e, f]) = (section.to_le_bytes(), from.to_le_bytes(), PIECE.to_le_bytes());
    [0, 0, a, b, c, d, e, f]
}

/// The piece in an answer; None if the section ends before `from`, or
/// isn't there.
pub fn piece(answer: &[u8], from: u16) -> Result<Option<&[u8]>, &'static str> {
    let word = |at: usize| answer.get(at..at + 2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
    let (Some(offset), Some(length), Some(status)) = (word(0), word(2), word(6)) else {
        return Err("too short");
    };
    if status != 0 {
        return Ok(None);
    }
    if offset != from || length > PIECE {
        return Err("not what was asked for");
    }
    answer.get(8..8 + length as usize).map(Some).ok_or("cut short")
}

/// What the radio can do.
#[derive(Debug, PartialEq)]
pub struct Radio {
    /// A bit for each antenna.
    pub send: u8,
    pub receive: u8,
    pub low_band: bool,
    pub high_band: bool,
}

impl Radio {
    /// From its section, and the antennas the firmware can use.
    pub fn read(section: &[u8], firmware: u32) -> Option<Radio> {
        let word = |at: usize| Some(u32::from_le_bytes(section.get(at..at + 4)?.try_into().ok()?));
        let (config, can) = (word(0)?, word(4)?);
        // (None set: it doesn't say.)
        let both = |card: u32, firmware: u32| (if card & 0xF == 0 { firmware & 0xF } else { card & firmware & 0xF }) as u8;
        Some(Radio {
            send: both(config >> 24, firmware >> 16),
            receive: both(config >> 28, firmware >> 20),
            low_band: can & 1 != 0,
            high_band: can & 2 != 0,
        })
    }

    /// The firmware's word on its radio, with the antennas there are.
    pub fn config(&self, firmware: u32) -> u32 {
        firmware & !0x00FF_0000 | (self.send as u32) << 16 | (self.receive as u32) << 20
    }

    pub fn describe(&self) -> String {
        let bands = match (self.low_band, self.high_band) {
            (true, true) => "2.4 and 5 GHz",
            (true, false) => "2.4 GHz",
            (false, true) => "5 GHz",
            (false, false) => "no band",
        };
        alloc::format!("{bands}, {} antennas to send and {} to receive", self.send.count_ones(), self.receive.count_ones())
    }
}

/// The address the PC's maker gave it instead of its own, if any.
pub fn address(section: &[u8]) -> Option<[u8; 6]> {
    /// What's there if none was given.
    const NONE: [u8; 6] = [0x02, 0xCC, 0xAA, 0xFF, 0xEE, 0x00];
    let address: [u8; 6] = section.get(2..8)?.try_into().ok()?;
    (address != NONE && address != [0; 6] && address[0] & 1 == 0).then_some(address)
}
