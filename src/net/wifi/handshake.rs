// ============================================================
// net/wifi/handshake.rs
// WPA2's handshake, our side of it: showing the access point that we know
// the password, seeing that it does, and agreeing on keys. From the 802.11
// standard (key frames, the 4-way and the group key handshake).
//
//   1. It sends a random number.
//   2. We send ours, with a checksum only the password's holder can make.
//   3. It sends one too, and the key for what's sent to everybody.
//   4. We confirm, and both start encrypting.
//
// Later it may give everybody a new group key, or start all over.
//
// Anybody nearby can send these frames, so a frame is only believed once
// its checksum is right, and none twice. A key that's in use is never given
// out to be installed again, for that would start its counters anew and
// give away what's encrypted ("KRACK", 2017).
//
// This only makes and reads frames, "EAPOL" ones: who carries them isn't
// known here.
// ============================================================

use super::super::Mac;
use super::{crypto, tkip};
use alloc::vec::Vec;

/// WPA2's item, in beacons and when joining, and one of a maker's own.
const ITEM_SECURITY: u8 = 48;
const ITEM_OWN: u8 = 221;
/// The 802.11 standard's own number, before a kind of cipher or proof.
const STANDARD: [u8; 3] = [0x00, 0x0F, 0xAC];
const CIPHER_TKIP: u8 = 2;
const CIPHER_AES: u8 = 4;
const PROOF_PASSWORD: u8 = 2;

pub type Key = [u8; 16];
pub type Nonce = [u8; 32];

/// The key made from the password and the network's name.
#[derive(Clone)]
pub struct MasterKey([u8; 32]);

impl MasterKey {
    /// The password is 8 to 63 characters, or the key itself as 64 hex
    /// digits. Takes a while: it's 16,000 checksums.
    pub fn new(password: &[u8], name: &[u8]) -> Result<MasterKey, &'static str> {
        const ROUNDS: u32 = 4096;
        let mut key = [0; 32];
        match password.len() {
            64 => {
                for (byte, digits) in key.iter_mut().zip(password.chunks_exact(2)) {
                    let digit = |at: usize| (digits[at] as char).to_digit(16).ok_or("a password of 64 characters has to be hex digits");
                    *byte = (digit(0)? << 4 | digit(1)?) as u8;
                }
            }
            8..=63 if password.iter().all(|byte| matches!(byte, b' '..=b'~')) => crypto::stretch(password, name, ROUNDS, &mut key),
            8..=63 => return Err("the password has characters that Wi-Fi doesn't allow"),
            _ => return Err("the password has to have 8 to 63 characters"),
        }
        Ok(MasterKey(key))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Our answer to what an access point offers (its security item's content):
/// a whole item to join with, or why it can't be joined.
pub fn choose(offer: &[u8]) -> Result<Vec<u8>, &'static str> {
    /// It insists on protecting its management frames too.
    const MUST_PROTECT: u8 = 1 << 6;
    const CUT: &str = "what it says of its security is cut short";
    let list = |at: usize| {
        let count = u16::from_le_bytes(offer.get(at..at + 2)?.try_into().ok()?) as usize;
        offer.get(at + 2..at + 2 + 4 * count)
    };
    let is = |kind: &[u8], number: u8| kind[..3] == STANDARD && kind[3] == number;
    let group = offer.get(2..6).ok_or(CUT)?;
    let ciphers = list(6).ok_or(CUT)?;
    let proofs = list(8 + ciphers.len()).ok_or(CUT)?;
    // (May be left out.)
    let abilities = offer.get(10 + ciphers.len() + proofs.len()).copied().unwrap_or(0);
    if offer[..2] != [1, 0] {
        return Err("its kind of security isn't known");
    }
    if !proofs.chunks_exact(4).any(|proof| is(proof, PROOF_PASSWORD)) {
        return Err("it doesn't take a WPA2 password");
    }
    if !ciphers.chunks_exact(4).any(|cipher| is(cipher, CIPHER_AES)) {
        return Err("it only has old, unsafe encryption (TKIP): set the router to WPA2 with AES");
    }
    // What's for everybody may be in TKIP, in a "WPA/WPA2 mixed" network:
    // that's only read (tkip.rs), and our own traffic is in AES.
    if !is(group, CIPHER_AES) && !is(group, CIPHER_TKIP) {
        return Err("what it sends to everybody is in an encryption that isn't known");
    }
    if abilities & MUST_PROTECT != 0 {
        return Err("it insists on protected management frames, which aren't written yet");
    }
    let [a, b, c] = STANDARD;
    Ok([
        &[ITEM_SECURITY, 20, 1, 0][..],
        &[a, b, c, group[3]],
        &[1, 0, a, b, c, CIPHER_AES],
        &[1, 0, a, b, c, PROOF_PASSWORD],
        &[0, 0],
    ].concat())
}

/// A key, by what it's for.
#[derive(Clone, PartialEq)]
pub enum Secret {
    Aes(Key),
    Tkip([u8; tkip::KEY]),
}

impl Secret {
    fn read(cipher: u8, key: &[u8]) -> Option<Secret> {
        match cipher {
            CIPHER_AES => key.try_into().ok().map(Secret::Aes),
            CIPHER_TKIP => key.try_into().ok().map(Secret::Tkip),
            _ => None,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Secret::Aes(key) => key,
            Secret::Tkip(key) => key,
        }
    }
}

/// The key for what's sent to everybody.
#[derive(Clone, PartialEq)]
pub struct GroupKey {
    pub index: u8,
    pub key: Secret,
    /// The number of the last frame sent with it: older ones are replays.
    pub counter: [u8; 6],
}

/// What a frame leads to: an answer to send, then keys to install.
pub struct Outcome {
    pub reply: Vec<u8>,
    /// For what's between the two of us.
    pub own: Option<Key>,
    pub group: Option<GroupKey>,
}

/// The keys two random numbers lead to.
#[derive(Clone)]
struct Agreed {
    theirs: Nonce,
    ours: Nonce,
    /// For checksums, for wrapping keys, and for the traffic.
    check: Key,
    wrap: Key,
    traffic: Key,
}

pub struct Handshake {
    master: MasterKey,
    us: Mac,
    them: Mac,
    /// The security items: the one we joined with, whole, and the content of
    /// the one in its beacons.
    our_item: Vec<u8>,
    their_item: Vec<u8>,
    /// From the last first message. Anybody can have sent that, so what's in
    /// use stays apart.
    offered: Option<Agreed>,
    current: Option<Agreed>,
    group: Option<GroupKey>,
    /// The highest number in a frame that was believed.
    counter: Option<u64>,
}

// What a key frame is, in its `info`.
const VERSION: u16 = 0b111;
/// HMAC-SHA1, and AES for wrapping.
const VERSION_SHA1_AES: u16 = 2;
const PAIR: u16 = 1 << 3;
const INSTALL: u16 = 1 << 6;
const WANTS_ANSWER: u16 = 1 << 7;
const CHECKED: u16 = 1 << 8;
const SECURE: u16 = 1 << 9;
const ERROR: u16 = 1 << 10;
const REQUEST: u16 = 1 << 11;
const WRAPPED: u16 = 1 << 12;

// Where its parts are, from the start of the frame.
const TYPE_KEY: u8 = 3;
const DESCRIPTOR_WPA2: u8 = 2;
const INFO: usize = 5;
const COUNTER: usize = 9;
const NONCE: usize = 17;
const SEQUENCE: usize = 65;
const CHECKSUM: usize = 81;
const LENGTH: usize = 97;
const DATA: usize = 99;

/// A key frame, its lengths looked at and nothing else.
struct Frame<'a> {
    /// All of it, without what a carrier may have added.
    whole: &'a [u8],
    info: u16,
    counter: u64,
    nonce: Nonce,
    data: &'a [u8],
}

impl<'a> Frame<'a> {
    fn read(bytes: &'a [u8]) -> Option<Frame<'a>> {
        let length = u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?) as usize;
        let whole = bytes.get(..4 + length)?;
        if whole.len() < DATA || whole[1] != TYPE_KEY || whole[4] != DESCRIPTOR_WPA2 {
            return None;
        }
        let length = u16::from_be_bytes([whole[LENGTH], whole[LENGTH + 1]]) as usize;
        Some(Frame {
            whole,
            info: u16::from_be_bytes([whole[INFO], whole[INFO + 1]]),
            counter: u64::from_be_bytes(whole[COUNTER..COUNTER + 8].try_into().ok()?),
            nonce: whole[NONCE..NONCE + 32].try_into().ok()?,
            data: whole.get(DATA..DATA + length)?,
        })
    }

    fn is_checked_by(&self, key: &Key) -> bool {
        let sum = checksum(key, self.whole);
        self.info & CHECKED != 0 && crypto::same(&sum, &self.whole[CHECKSUM..LENGTH])
    }
}

/// A frame's checksum, as if it had none in it.
fn checksum(key: &Key, whole: &[u8]) -> Key {
    let sum = crypto::Hmac::new(key).of(&[&whole[..CHECKSUM], &[0; 16], &whole[LENGTH..]]);
    core::array::from_fn(|at| sum[at])
}

/// One of ours.
fn write(key: &Key, info: u16, counter: u64, nonce: &Nonce, data: &[u8]) -> Vec<u8> {
    /// Of 802.1X, as it was when WPA2 came: all take it.
    const EDITION: u8 = 1;
    let mut frame = alloc::vec![0; DATA];
    frame[0] = EDITION;
    frame[1] = TYPE_KEY;
    frame[2..4].copy_from_slice(&((DATA - 4 + data.len()) as u16).to_be_bytes());
    frame[4] = DESCRIPTOR_WPA2;
    frame[INFO..INFO + 2].copy_from_slice(&(info | CHECKED | VERSION_SHA1_AES).to_be_bytes());
    frame[COUNTER..COUNTER + 8].copy_from_slice(&counter.to_be_bytes());
    frame[NONCE..NONCE + 32].copy_from_slice(nonce);
    frame[LENGTH..].copy_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend(data);
    let sum = checksum(key, &frame);
    frame[CHECKSUM..LENGTH].copy_from_slice(&sum);
    frame
}

/// The items in unwrapped key data: a kind, a length and that many bytes.
/// What fills it up at the end is an empty one.
fn items(mut data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    core::iter::from_fn(move || {
        let (&[kind, length], rest) = data.split_first_chunk()?;
        let (item, rest) = rest.split_at_checked(length as usize)?;
        data = rest;
        (kind != ITEM_OWN || length != 0).then_some((kind, item))
    })
}

impl Handshake {
    pub fn new(master: MasterKey, us: Mac, them: Mac, our_item: Vec<u8>, their_item: Vec<u8>) -> Handshake {
        Handshake { master, us, them, our_item, their_item, offered: None, current: None, group: None, counter: None }
    }

    /// Whether both sides have shown that they know the password.
    pub fn is_done(&self) -> bool {
        self.current.is_some()
    }

    /// Take a frame from the access point. `random` is asked for a number
    /// nobody can guess. An error says why the frame is ignored.
    pub fn hear(&mut self, bytes: &[u8], random: impl FnOnce() -> Nonce) -> Result<Outcome, &'static str> {
        let frame = Frame::read(bytes).ok_or("not a whole key frame")?;
        if frame.info & VERSION != VERSION_SHA1_AES {
            return Err("a kind of checksum that wasn't agreed on");
        }
        if frame.info & WANTS_ANSWER == 0 || frame.info & (ERROR | REQUEST) != 0 {
            return Err("not for us to answer");
        }
        if self.counter.is_some_and(|last| frame.counter <= last) {
            return Err("an old frame");
        }
        match (frame.info & PAIR != 0, frame.info & CHECKED != 0) {
            (true, false) => Ok(self.first(&frame, random)),
            (true, true) => self.third(&frame),
            (false, true) => self.new_group(&frame),
            (false, false) => Err("a group key without a checksum"),
        }
    }

    /// Its random number. Nothing in it is certain, so nothing in use changes.
    fn first(&mut self, frame: &Frame, random: impl FnOnce() -> Nonce) -> Outcome {
        // (Sent again if our answer was lost: that's the same handshake.)
        let agreed = match self.offered.take() {
            Some(offered) if offered.theirs == frame.nonce => offered,
            _ => self.agree(frame.nonce, random()),
        };
        let reply = write(&agreed.check, PAIR, frame.counter, &agreed.ours, &self.our_item);
        self.offered = Some(agreed);
        Outcome { reply, own: None, group: None }
    }

    fn agree(&self, theirs: Nonce, ours: Nonce) -> Agreed {
        // Both sides put them in the same order.
        let data = [
            &self.us.min(self.them)[..], &self.us.max(self.them),
            &theirs.min(ours), &theirs.max(ours),
        ].concat();
        let mut keys = [0; 48];
        crypto::expand(&self.master.0, b"Pairwise key expansion", &data, &mut keys);
        let key = |at: usize| core::array::from_fn(|index| keys[at + index]);
        Agreed { theirs, ours, check: key(0), wrap: key(16), traffic: key(32) }
    }

    /// It knows the password too, and sends the group key.
    fn third(&mut self, frame: &Frame) -> Result<Outcome, &'static str> {
        let agreed = self.offered.clone().filter(|agreed| agreed.theirs == frame.nonce).ok_or("a third message without its first")?;
        if !frame.is_checked_by(&agreed.check) {
            return Err("a wrong checksum");
        }
        if frame.info & (INSTALL | SECURE | WRAPPED) != INSTALL | SECURE | WRAPPED {
            return Err("a third message without keys");
        }
        let data = crypto::unwrap(&agreed.wrap, frame.data).ok_or("keys that can't be unwrapped")?;
        // Somebody may have changed the beacons to make us use less.
        let item = items(&data).find(|(kind, _)| *kind == ITEM_SECURITY).map(|(_, item)| item);
        if item != Some(&self.their_item[..]) {
            return Err("its beacons said something else about its security");
        }
        let group = self.group_key(&data, frame).ok_or("a third message without a group key")?;

        self.counter = Some(frame.counter);
        let reply = write(&agreed.check, PAIR | SECURE, frame.counter, &[0; 32], &[]);
        // (Sent again if our answer was lost: it's answered, but the keys
        // are in use already.)
        let is_new = self.current.as_ref().is_none_or(|current| !crypto::same(&current.traffic, &agreed.traffic));
        let own = is_new.then_some(agreed.traffic);
        self.current = Some(agreed);
        Ok(Outcome { reply, own, group: self.if_new(group) })
    }

    /// A new key for what's sent to everybody.
    fn new_group(&mut self, frame: &Frame) -> Result<Outcome, &'static str> {
        let current = self.current.as_ref().ok_or("a group key before the handshake")?;
        if !frame.is_checked_by(&current.check) {
            return Err("a wrong checksum");
        }
        if frame.info & (SECURE | WRAPPED) != SECURE | WRAPPED {
            return Err("a group key that isn't wrapped");
        }
        let data = crypto::unwrap(&current.wrap, frame.data).ok_or("keys that can't be unwrapped")?;
        let group = self.group_key(&data, frame).ok_or("a group message without a key")?;
        let reply = write(&current.check, SECURE, frame.counter, &[0; 32], &[]);
        self.counter = Some(frame.counter);
        Ok(Outcome { reply, own: None, group: self.if_new(group) })
    }

    /// The group key, unless it's the one in use.
    fn if_new(&mut self, group: GroupKey) -> Option<GroupKey> {
        if self.group.as_ref().is_some_and(|known| known.index == group.index && crypto::same(known.key.bytes(), group.key.bytes())) {
            return None;
        }
        self.group = Some(group.clone());
        Some(group)
    }

    /// The group key among unwrapped items, of the kind that was agreed on.
    fn group_key(&self, data: &[u8], frame: &Frame) -> Option<GroupKey> {
        /// In an item of the standard's own: a group key.
        const GROUP_KEY: u8 = 1;
        let [a, b, c] = STANDARD;
        let item = items(data).find_map(|(kind, item)| item.strip_prefix(&[a, b, c, GROUP_KEY]).filter(|_| kind == ITEM_OWN))?;
        let (&[index, _], key) = item.split_first_chunk()?;
        let cipher = *self.our_item.get(7)?;
        let counter = frame.whole[SEQUENCE..SEQUENCE + 6].try_into().ok()?;
        Some(GroupKey { index: index & 3, key: Secret::read(cipher, key)?, counter })
    }
}
