// ============================================================
// net/wifi/tkip.rs
// Reading what's encrypted with TKIP, the 802.11 standard's repair of WEP
// from 2002. It's unsafe, and Velora doesn't join a network that would use
// it for our own traffic. But a router set to "WPA/WPA2 mixed" still sends
// what's for everybody with it, for the sake of its oldest guests: ARP's
// questions, and some of DHCP. So this only reads, only what's for
// everybody, and there's nothing here to send with.
//
// Done here rather than by the card: there's little of it, and so it's the
// same for every card. A frame's key is mixed from the group's key, the
// sender and the frame's number; RC4 with that key gives the text, a
// checksum ("Michael") and a CRC.
// ============================================================

use super::super::Mac;
use super::crypto;
use alloc::vec::Vec;

/// A key for everybody: 16 bytes to encrypt with, 8 for the checksums of
/// what the access point sends, and 8 for what it's sent (not used).
pub const KEY: usize = 32;

/// Why a frame wasn't read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not for everybody, not from an access point, or not with this key.
    NotThis,
    /// Heard before, or older than one that was.
    Old,
    /// It arrived damaged, or it's for another key.
    Damaged,
    /// Whole, but with a wrong checksum: somebody may be trying to forge
    /// frames. The standard wants the access point told of it.
    Forged,
}

pub struct Tkip {
    index: u8,
    key: [u8; 16],
    check: [u8; 8],
    /// The highest number believed. (One for all priorities: what's for
    /// everybody is seldom sent with any.)
    last: u64,
}

impl Tkip {
    /// `counter`: the number of the last frame sent, lowest byte first.
    pub fn new(index: u8, key: &[u8; KEY], counter: [u8; 6]) -> Tkip {
        Tkip {
            index,
            key: core::array::from_fn(|at| key[at]),
            check: core::array::from_fn(|at| key[16 + at]),
            last: number(counter),
        }
    }

    /// What's in a whole Wi-Fi frame, without its header and encryption.
    pub fn open(&mut self, frame: &[u8]) -> Result<Vec<u8>, Refused> {
        const DATA: u8 = 0b10 << 2;
        const KIND: u8 = 0b0111_1111; // all but whether it has a priority
        const HAS_PRIORITY: u8 = 0x80;
        const FROM_ACCESS_POINT: u8 = 0b10;
        const DIRECTION: u8 = 0b11;
        const MORE_PIECES: u8 = 1 << 2;
        const ENCRYPTED: u8 = 1 << 6;
        const MORE_HEADER: u8 = 1 << 7;
        const HEADER: usize = 24;
        const NUMBERS: usize = 8;
        const LONG_NUMBER: u8 = 1 << 5;
        const CHECKSUM: usize = 8;
        const CRC: usize = 4;

        let (header, _) = frame.split_first_chunk::<HEADER>().ok_or(Refused::NotThis)?;
        let to_everybody = header[4] & 1 != 0;
        // (What's for everybody never comes in pieces.)
        let is_piece = header[1] & MORE_PIECES != 0 || header[22] & 0xF != 0;
        if header[0] & KIND != DATA || header[1] & DIRECTION != FROM_ACCESS_POINT || header[1] & ENCRYPTED == 0 || !to_everybody || is_piece {
            return Err(Refused::NotThis);
        }
        let mut start = HEADER;
        let mut priority = 0;
        if header[0] & HAS_PRIORITY != 0 {
            priority = frame.get(HEADER).ok_or(Refused::NotThis)? & 0xF;
            start += if header[1] & MORE_HEADER != 0 { 6 } else { 2 };
        }
        let (numbers, rest) = frame.get(start..).and_then(|rest| rest.split_first_chunk::<NUMBERS>()).ok_or(Refused::NotThis)?;
        if numbers[3] & LONG_NUMBER == 0 || numbers[3] >> 6 != self.index || rest.len() < CHECKSUM + CRC {
            return Err(Refused::NotThis);
        }
        let number = number([numbers[2], numbers[0], numbers[4], numbers[5], numbers[6], numbers[7]]);
        if number <= self.last {
            return Err(Refused::Old);
        }

        let sender = core::array::from_fn(|at| header[10 + at]);
        let mut text = rest.to_vec();
        rc4(&frame_key(&self.key, sender, number), &mut text);
        let (body, sum) = text.split_at(text.len() - CRC);
        if crc(body).to_le_bytes() != sum {
            return Err(Refused::Damaged);
        }
        let (body, sum) = body.split_at(body.len() - CHECKSUM);
        // Whom it's for, who it's from (behind the access point), and how
        // urgent it is, are under the checksum too.
        let about = [&header[4..10], &header[16..22], &[priority, 0, 0, 0]].concat();
        if !crypto::same(&checksum(&self.check, &[&about, body]), sum) {
            return Err(Refused::Forged);
        }
        self.last = number;
        text.truncate(text.len() - CRC - CHECKSUM);
        Ok(text)
    }
}

fn number(bytes: [u8; 6]) -> u64 {
    bytes.iter().rev().fold(0, |all, byte| all << 8 | *byte as u64)
}

/// AES's replacement of bytes, and its mixing of two of them.
fn replace(word: u16) -> u16 {
    let one = |byte: u8| {
        let new = crypto::replaced(byte);
        u16::from_be_bytes([crypto::double(new), crypto::double(new) ^ new])
    };
    let [high, low] = word.to_be_bytes();
    one(low) ^ one(high).swap_bytes()
}

/// The key for one frame.
pub fn frame_key(key: &[u8; 16], sender: Mac, number: u64) -> [u8; 16] {
    const ROUNDS: u16 = 8;
    let pair = |bytes: &[u8], at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let low = number as u16;

    // First from the sender and the number's upper part.
    let mut mix = [(number >> 16) as u16, (number >> 32) as u16, pair(&sender, 0), pair(&sender, 2), pair(&sender, 4)];
    for round in 0..ROUNDS {
        let odd = 2 * (round as usize & 1);
        for at in 0..5 {
            let part = pair(key, (4 * at) % 16 + odd);
            mix[at] = mix[at].wrapping_add(replace(mix[(at + 4) % 5] ^ part));
        }
        mix[4] = mix[4].wrapping_add(round);
    }

    // Then with the lower part.
    let mut words = [mix[0], mix[1], mix[2], mix[3], mix[4], mix[4].wrapping_add(low)];
    for at in 0..6 {
        words[at] = words[at].wrapping_add(replace(words[(at + 5) % 6] ^ pair(key, 2 * at)));
    }
    for at in 0..6 {
        let part = if at < 2 { pair(key, 12 + 2 * at) } else { 0 };
        words[at] = words[at].wrapping_add((words[(at + 5) % 6] ^ part).rotate_right(1));
    }

    // The first three bytes are sent openly, and avoid RC4's worst keys.
    let [high, less] = low.to_be_bytes();
    let mut all = [0; 16];
    all[..4].copy_from_slice(&[high, (high | 0x20) & 0x7F, less, ((words[5] ^ pair(key, 0)) >> 1) as u8]);
    for (bytes, word) in all[4..].chunks_exact_mut(2).zip(words) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
    all
}

/// "Michael", of the parts as if they were one.
pub fn checksum(key: &[u8; 8], parts: &[&[u8]]) -> [u8; 8] {
    const END: u8 = 0x5A;
    let half = |at: usize| u32::from_le_bytes([key[at], key[at + 1], key[at + 2], key[at + 3]]);
    let (mut left, mut right) = (half(0), half(4));
    let mut data = parts.concat();
    data.push(END);
    // At least four zeros more, and then up to a whole word.
    data.resize((data.len() + 4).next_multiple_of(4), 0);
    for word in data.chunks_exact(4) {
        left ^= u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        right ^= left.rotate_left(17);
        left = left.wrapping_add(right);
        right ^= (left & 0xFF00_FF00) >> 8 | (left & 0x00FF_00FF) << 8;
        left = left.wrapping_add(right);
        right ^= left.rotate_left(3);
        left = left.wrapping_add(right);
        right ^= left.rotate_right(2);
        left = left.wrapping_add(right);
    }
    let mut sum = [0; 8];
    sum[..4].copy_from_slice(&left.to_le_bytes());
    sum[4..].copy_from_slice(&right.to_le_bytes());
    sum
}

pub fn rc4(key: &[u8; 16], data: &mut [u8]) {
    let mut state: [u8; 256] = core::array::from_fn(|at| at as u8);
    let mut other = 0u8;
    for at in 0..256 {
        other = other.wrapping_add(state[at]).wrapping_add(key[at % 16]);
        state.swap(at, other as usize);
    }
    let (mut at, mut other) = (0u8, 0u8);
    for byte in data {
        at = at.wrapping_add(1);
        other = other.wrapping_add(state[at as usize]);
        state.swap(at as usize, other as usize);
        *byte ^= state[state[at as usize].wrapping_add(state[other as usize]) as usize];
    }
}

/// Ethernet's.
pub fn crc(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |all, byte| (0..8).fold(all ^ *byte as u32, |all, _| all >> 1 ^ if all & 1 != 0 { 0xEDB8_8320 } else { 0 }))
}
