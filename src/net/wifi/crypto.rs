// ============================================================
// net/wifi/crypto.rs
// The mathematics of WPA2 with a password: SHA-1 (FIPS 180-4), HMAC (RFC
// 2104), PBKDF2 (RFC 8018), the 802.11 standard's way to make more key out
// of less, and AES (FIPS 197) as far as unwrapping keys needs it (RFC 3394).
// Each is tested with its published values in tests/wifi.rs.
//
// SHA-1 is broken for signatures, but not as it's used here, and WPA2
// doesn't leave the choice. The card encrypts the traffic itself.
// ============================================================

use alloc::vec::Vec;

const BLOCK: usize = 64;
pub const DIGEST: usize = 20;

#[derive(Clone)]
struct Sha1 {
    state: [u32; 5],
    block: [u8; BLOCK],
    length: u64,
}

impl Sha1 {
    fn new() -> Sha1 {
        Sha1 { state: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0], block: [0; BLOCK], length: 0 }
    }

    fn add(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let filled = self.length as usize % BLOCK;
            let (now, later) = data.split_at(data.len().min(BLOCK - filled));
            self.block[filled..filled + now.len()].copy_from_slice(now);
            self.length += now.len() as u64;
            if filled + now.len() == BLOCK {
                self.mix();
            }
            data = later;
        }
    }

    fn mix(&mut self) {
        let mut words = [0u32; 80];
        for (word, bytes) in words.iter_mut().zip(self.block.chunks_exact(4)) {
            *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for at in 16..80 {
            words[at] = (words[at - 3] ^ words[at - 8] ^ words[at - 14] ^ words[at - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (at, word) in words.into_iter().enumerate() {
            let (choice, constant) = match at {
                0..20 => (b & c | !b & d, 0x5A82_7999),
                20..40 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..60 => (b & c | b & d | c & d, 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let next = a.rotate_left(5).wrapping_add(choice).wrapping_add(e).wrapping_add(constant).wrapping_add(word);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (word, new) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *word = word.wrapping_add(new);
        }
    }

    fn finish(mut self) -> [u8; DIGEST] {
        let bits = self.length * 8;
        self.add(&[0x80]);
        while self.length as usize % BLOCK != BLOCK - 8 {
            self.add(&[0]);
        }
        self.add(&bits.to_be_bytes());
        let mut digest = [0; DIGEST];
        for (bytes, word) in digest.chunks_exact_mut(4).zip(self.state) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

pub fn sha1(data: &[u8]) -> [u8; DIGEST] {
    let mut hash = Sha1::new();
    hash.add(data);
    hash.finish()
}

/// HMAC-SHA1 with one key, for many messages.
pub struct Hmac {
    inner: Sha1,
    outer: Sha1,
}

impl Hmac {
    pub fn new(key: &[u8]) -> Hmac {
        let mut block = [0; BLOCK];
        if key.len() > BLOCK {
            block[..DIGEST].copy_from_slice(&sha1(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let keyed = |with: u8| {
            let mut hash = Sha1::new();
            hash.add(&block.map(|byte| byte ^ with));
            hash
        };
        Hmac { inner: keyed(0x36), outer: keyed(0x5C) }
    }

    /// Of the parts as if they were one.
    pub fn of(&self, parts: &[&[u8]]) -> [u8; DIGEST] {
        let mut inner = self.inner.clone();
        parts.iter().for_each(|part| inner.add(part));
        let mut outer = self.outer.clone();
        outer.add(&inner.finish());
        outer.finish()
    }
}

/// Fill `key` from a password (PBKDF2): slow on purpose, for whoever guesses.
pub fn stretch(password: &[u8], salt: &[u8], rounds: u32, key: &mut [u8]) {
    let hmac = Hmac::new(password);
    for (index, piece) in key.chunks_mut(DIGEST).enumerate() {
        let mut last = hmac.of(&[salt, &(index as u32 + 1).to_be_bytes()]);
        let mut all = last;
        for _ in 1..rounds {
            last = hmac.of(&[&last]);
            all.iter_mut().zip(last).for_each(|(byte, new)| *byte ^= new);
        }
        piece.copy_from_slice(&all[..piece.len()]);
    }
}

/// Fill `out` from a key (the 802.11 standard's PRF).
pub fn expand(key: &[u8], label: &[u8], data: &[u8], out: &mut [u8]) {
    let hmac = Hmac::new(key);
    for (index, piece) in out.chunks_mut(DIGEST).enumerate() {
        piece.copy_from_slice(&hmac.of(&[label, &[0], data, &[index as u8]])[..piece.len()]);
    }
}

/// Whether they're the same, taking as long wherever they differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && core::hint::black_box(a.iter().zip(b).fold(0, |all, (a, b)| all | a ^ b)) == 0
}

// ---- AES with a key of 128 bits ----

const ROUNDS: usize = 10;

/// Twice `a`, in the field AES counts in.
pub const fn double(a: u8) -> u8 {
    a << 1 ^ if a & 0x80 != 0 { 0x1B } else { 0 }
}

const fn times(mut a: u8, mut b: u8) -> u8 {
    let mut all = 0;
    while b != 0 {
        if b & 1 != 0 {
            all ^= a;
        }
        a = double(a);
        b >>= 1;
    }
    all
}

/// What each byte is replaced by, and back: worked out from the definition.
static BOXES: ([u8; 256], [u8; 256]) = {
    let (mut there, mut back) = ([0; 256], [0; 256]);
    // `power` goes through all of the field but 0, and `inverse` with it:
    // 3 and 0xF6 are each other's inverse.
    let (mut power, mut inverse) = (1u8, 1u8);
    loop {
        let new = inverse ^ inverse.rotate_left(1) ^ inverse.rotate_left(2) ^ inverse.rotate_left(3) ^ inverse.rotate_left(4) ^ 0x63;
        there[power as usize] = new;
        back[new as usize] = power;
        power = times(power, 3);
        inverse = times(inverse, 0xF6);
        if power == 1 {
            break;
        }
    }
    there[0] = 0x63;
    back[0x63] = 0;
    (there, back)
};

/// What AES replaces `byte` by.
pub fn replaced(byte: u8) -> u8 {
    BOXES.0[byte as usize]
}

struct Aes([[u8; 16]; ROUNDS + 1]);

impl Aes {
    fn new(key: &[u8; 16]) -> Aes {
        let mut keys = [*key; ROUNDS + 1];
        let mut constant = 1;
        for round in 1..=ROUNDS {
            let before = keys[round - 1];
            let mut word = [13, 14, 15, 12].map(|at| BOXES.0[before[at] as usize]);
            word[0] ^= constant;
            constant = double(constant);
            for at in 0..16 {
                word[at % 4] ^= before[at];
                keys[round][at] = word[at % 4];
            }
        }
        Aes(keys)
    }

    fn decrypt(&self, block: &mut [u8; 16]) {
        let add = |block: &mut [u8; 16], round: usize| block.iter_mut().zip(self.0[round]).for_each(|(byte, key)| *byte ^= key);
        add(block, ROUNDS);
        for round in (0..ROUNDS).rev() {
            // Shift the rows back, and replace the bytes back.
            let before = *block;
            for (at, byte) in block.iter_mut().enumerate() {
                *byte = BOXES.1[before[(at + 16 - 4 * (at % 4)) % 16] as usize];
            }
            add(block, round);
            if round != 0 {
                for column in block.chunks_exact_mut(4) {
                    let [a, b, c, d] = [column[0], column[1], column[2], column[3]];
                    let mixed = |a, b, c, d| times(a, 14) ^ times(b, 11) ^ times(c, 13) ^ times(d, 9);
                    column.copy_from_slice(&[mixed(a, b, c, d), mixed(b, c, d, a), mixed(c, d, a, b), mixed(d, a, b, c)]);
                }
            }
        }
    }
}

/// What was wrapped with `key`; None if it was another key, or it was changed.
pub fn unwrap(key: &[u8; 16], wrapped: &[u8]) -> Option<Vec<u8>> {
    const PIECE: usize = 8;
    const CHECK: [u8; PIECE] = [0xA6; PIECE];
    if wrapped.len() < 3 * PIECE || wrapped.len() % PIECE != 0 {
        return None;
    }
    let aes = Aes::new(key);
    let (check, data) = wrapped.split_at(PIECE);
    let mut check: [u8; PIECE] = check.try_into().ok()?;
    let mut data = data.to_vec();
    let count = data.len() / PIECE;
    for step in (1..=6 * count).rev() {
        let piece = &mut data[(step - 1) % count * PIECE..][..PIECE];
        let mut block = [0; 16];
        block[..PIECE].copy_from_slice(&(u64::from_be_bytes(check) ^ step as u64).to_be_bytes());
        block[PIECE..].copy_from_slice(piece);
        aes.decrypt(&mut block);
        check.copy_from_slice(&block[..PIECE]);
        piece.copy_from_slice(&block[PIECE..]);
    }
    same(&check, &CHECK).then_some(data)
}
