// ============================================================
// net/wifi/join.rs
// Joining a network, and what's sent and heard in one: Wi-Fi frames as the
// 802.11 standard has them. No card is needed here: `Member` takes the
// frames a card hears, and says what is to be done.
//
//   1. We ask whether we may talk to the access point; anybody may.
//   2. We ask to join, saying which speeds and which security we have.
//   3. WPA2's handshake proves that both know the password (handshake.rs).
//   4. From then on everything is encrypted, and Ethernet's frames go in
//      Wi-Fi's.
//
// Our own traffic is always in AES, which the card does; what's for
// everybody may be in TKIP, which is read here (tkip.rs). Every encrypted
// frame has a number that only goes up: one that doesn't is a copy
// somebody has made.
// ============================================================

use super::super::Mac;
use super::handshake::{self, Handshake, Key, MasterKey, Nonce, Secret};
use super::networks::{Network, Security};
use super::tkip::Tkip;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// What to do with a frame that's to be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// About joining or leaving.
    Management,
    /// Asking to join, whose answer takes longer.
    Request,
    /// The handshake's.
    Proof,
    Data,
}

/// A frame to send: its header, the numbers if it's encrypted, and the
/// rest, which the card encrypts with `key`.
pub struct Frame {
    pub kind: Kind,
    pub bytes: Vec<u8>,
    pub key: Option<Key>,
}

/// What's to be done.
pub enum Act {
    Send(Frame),
    /// It has taken us, as this member: the card has to know.
    Taken(u16),
    /// The card is to decrypt with this key: for what's between the two of
    /// us, or (with its index) what's for everybody.
    Install(Key, Option<u8>),
    /// We're in: frames can come and go.
    In,
    /// An Ethernet frame for the PC.
    Deliver(Vec<u8>),
}

/// How it ended.
#[derive(Clone, Debug, PartialEq)]
pub struct End {
    pub why: String,
    /// Whether it's any use trying again.
    pub again: bool,
}

fn end(why: impl Into<String>, again: bool) -> End {
    End { why: why.into(), again }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Asking,
    Joining,
    Proving,
    In,
}

/// The number of the last frame believed, for each priority.
type Heard = [u64; 16];

enum Group {
    Aes(Heard),
    Tkip(Tkip),
}

pub struct Member {
    us: Mac,
    them: Mac,
    network: Network,
    our_item: Vec<u8>,
    /// None in a network without a password.
    handshake: Option<Handshake>,
    stage: Stage,
    /// When this stage began, when we last asked, and how often.
    since: u64,
    asked: u64,
    times: u32,
    /// Our key, the number of the last frame sent with it, and theirs.
    key: Option<Key>,
    sent: u64,
    heard: Heard,
    /// By index.
    groups: [Option<Group>; 4],
}

/// The speeds we have, in halves of a megabit: 1 to 11 Mb/s, on 2.4 GHz
/// only, and 6 to 54.
const SLOW: [u8; 4] = [2, 4, 11, 22];
const FAST: [u8; 8] = [12, 18, 24, 36, 48, 72, 96, 108];
const EVERYBODY_HAS: u8 = 0x80;

const HEADER: usize = 24;
const FRAME_ASK: u8 = 0xB0;
const FRAME_JOIN: u8 = 0x00;
const FRAME_JOINED: u8 = 0x10;
const FRAME_LEAVE: u8 = 0xC0;
const FRAME_LEFT: u8 = 0xA0;
const FRAME_DATA: u8 = 0x08;
// In a frame's second byte.
const TO_ACCESS_POINT: u8 = 1 << 0;
const FROM_ACCESS_POINT: u8 = 1 << 1;
const MORE_PIECES: u8 = 1 << 2;
const ENCRYPTED: u8 = 1 << 6;
const MORE_HEADER: u8 = 1 << 7;
/// Before what Ethernet has as a frame's type (and as some old ones had it).
const NO_VENDOR: [u8; 6] = [0xAA, 0xAA, 3, 0, 0, 0];
const OLD_ETHERNET: [u8; 6] = [0xAA, 0xAA, 3, 0, 0, 0xF8];
const TYPE_PROOF: [u8; 2] = [0x88, 0x8E];
/// The number and the key's index before what's encrypted, and AES's
/// checksum after it.
const NUMBERS: usize = 8;
const LONG_NUMBER: u8 = 1 << 5;
const CHECKSUM: usize = 8;

/// How long to wait for an answer, how often to ask, and how long the
/// handshake may take, in milliseconds.
const ANSWER: u64 = 200;
const TIMES: u32 = 3;
const PROVING: u64 = 10_000;

const LISTEN_EVERY: u16 = 10;

fn header(kind: u8, flags: u8, to: Mac, from: Mac, third: Mac) -> Vec<u8> {
    // (The card fills in how long it takes, and the frame's number.)
    [&[kind, flags, 0, 0][..], &to, &from, &third, &[0, 0]].concat()
}

/// Whether we could join, or why not. Its answer is the security item to
/// join with, empty if it needs no password.
pub fn check(network: &Network) -> Result<Vec<u8>, &'static str> {
    if network.name.is_empty() {
        return Err("it hides its name, which isn't supported yet");
    }
    let known = |speed: &u8| SLOW.contains(&(speed & !EVERYBODY_HAS)) || FAST.contains(&(speed & !EVERYBODY_HAS));
    if network.terms.speeds.iter().any(|speed| speed & EVERYBODY_HAS != 0 && !known(speed)) || !network.terms.speeds.iter().any(|speed| known(speed)) {
        return Err("it only takes devices with newer speeds, which aren't written yet");
    }
    // (The firmware can't cope with less.)
    if network.terms.interval < 16 {
        return Err("it sends its beacons too often");
    }
    match network.security {
        Security::Open => Ok(Vec::new()),
        Security::Wpa2 | Security::Wpa2And3 => handshake::choose(&network.terms.item),
        Security::Wep => Err("its security, WEP, is broken: set the router to WPA2"),
        Security::Wpa => Err("its security, WPA, is outdated: set the router to WPA2"),
        Security::Wpa3 => Err("it only takes WPA3, which isn't written yet"),
        Security::Company => Err("it wants a user name, which isn't supported yet"),
        Security::Other => Err("its kind of security isn't known"),
    }
}

/// The speeds both know, from the slowest.
pub fn speeds(network: &Network) -> Vec<u8> {
    let slow = SLOW.into_iter().filter(|_| network.channel <= 14);
    slow.chain(FAST).filter(|speed| network.terms.speeds.iter().any(|theirs| theirs & !EVERYBODY_HAS == *speed)).collect()
}

impl Member {
    /// `network` has passed `check`, which gave `our_item`. `master` is
    /// needed if it has a password.
    pub fn new(us: Mac, network: Network, our_item: Vec<u8>, master: Option<MasterKey>) -> Member {
        let them = network.access_point;
        let handshake = master.filter(|_| !our_item.is_empty()).map(|master| Handshake::new(master, us, them, our_item.clone(), network.terms.item.clone()));
        Member {
            us, them, network, our_item, handshake,
            stage: Stage::Asking, since: 0, asked: 0, times: 0,
            key: None, sent: 0, heard: [0; 16], groups: [const { None }; 4],
        }
    }

    pub fn is_in(&self) -> bool {
        self.stage == Stage::In
    }

    /// Begin. `now` is in milliseconds, here and below.
    pub fn start(&mut self, now: u64) -> Act {
        self.enter(Stage::Asking, now);
        self.ask(now)
    }

    fn enter(&mut self, stage: Stage, now: u64) {
        (self.stage, self.since, self.times) = (stage, now, 0);
    }

    /// Ask what this stage is about, again if need be.
    fn ask(&mut self, now: u64) -> Act {
        (self.asked, self.times) = (now, self.times + 1);
        let (kind, first, body) = match self.stage {
            // Openly, the first message, no error.
            Stage::Asking => (Kind::Management, FRAME_ASK, vec![0, 0, 1, 0, 0, 0]),
            _ => (Kind::Request, FRAME_JOIN, self.request()),
        };
        Act::Send(Frame { kind, bytes: [header(first, 0, self.them, self.us, self.them), body].concat(), key: None })
    }

    /// The request to join.
    fn request(&self) -> Vec<u8> {
        const MEMBER: u16 = 1 << 0;
        const WITH_KEY: u16 = 1 << 4;
        const SHORT_SLOTS: u16 = 1 << 10;
        const FIRST_SPEEDS: usize = 8;
        let secure = !self.our_item.is_empty();
        let low = self.network.channel <= 14;
        let able = MEMBER | if secure { WITH_KEY } else { 0 } | if low { SHORT_SLOTS } else { 0 };
        let mut body = [able.to_le_bytes(), LISTEN_EVERY.to_le_bytes()].concat();
        let mut item = |kind: u8, data: &[u8]| {
            body.extend([kind, data.len() as u8]);
            body.extend(data);
        };
        item(0, &self.network.name);
        let has_to = |speed: &u8| self.network.terms.speeds.contains(&(speed | EVERYBODY_HAS));
        let speeds: Vec<u8> = speeds(&self.network).iter().map(|speed| if has_to(speed) { speed | EVERYBODY_HAS } else { *speed }).collect();
        let (first, more) = speeds.split_at(speeds.len().min(FIRST_SPEEDS));
        item(1, first);
        if !more.is_empty() {
            item(50, more);
        }
        body.extend(&self.our_item);
        body
    }

    /// Time passes: ask again, or give up.
    pub fn tick(&mut self, now: u64) -> Result<Option<Act>, End> {
        match self.stage {
            Stage::In => Ok(None),
            Stage::Asking | Stage::Joining if now < self.asked + ANSWER => Ok(None),
            Stage::Asking | Stage::Joining if self.times < TIMES => Ok(Some(self.ask(now))),
            Stage::Asking => Err(end("it doesn't answer", true)),
            Stage::Joining => Err(end("it doesn't answer the request to join", true)),
            Stage::Proving if now >= self.since + PROVING => Err(self.unproven()),
            Stage::Proving => Ok(None),
        }
    }

    /// The handshake ended before it was done.
    fn unproven(&self) -> End {
        end("it doesn't accept the password (or nobody answers): check that it's right", false)
    }

    /// A goodbye, to be sent before leaving.
    pub fn leave(&mut self) -> Frame {
        const LEAVING: [u8; 2] = [3, 0];
        Frame { kind: Kind::Management, bytes: [header(FRAME_LEAVE, 0, self.them, self.us, self.them), LEAVING.to_vec()].concat(), key: None }
    }

    /// An Ethernet frame to send. None if it can't be: we aren't in, or it
    /// isn't one.
    pub fn wrap(&mut self, ethernet: &[u8]) -> Option<Frame> {
        const LEAST: usize = 14;
        if self.stage != Stage::In || ethernet.len() < LEAST {
            return None;
        }
        let to = ethernet[..6].try_into().ok()?;
        Some(self.data(Kind::Data, to, &ethernet[12..], self.key))
    }

    /// `rest`: from Ethernet's type on.
    fn data(&mut self, kind: Kind, to: Mac, rest: &[u8], key: Option<Key>) -> Frame {
        let flags = TO_ACCESS_POINT | if key.is_some() { ENCRYPTED } else { 0 };
        let mut bytes = header(FRAME_DATA, flags, self.them, self.us, to);
        if key.is_some() {
            self.sent += 1;
            let [a, b, c, d, e, f, ..] = self.sent.to_le_bytes();
            bytes.extend([a, b, 0, LONG_NUMBER, c, d, e, f]);
        }
        bytes.extend(NO_VENDOR);
        bytes.extend(rest);
        Frame { kind, bytes, key }
    }

    /// Take a frame. `decrypted`: the card has done that, and found it
    /// genuine. What it doesn't care about is ignored.
    pub fn hear(&mut self, frame: &[u8], decrypted: bool, now: u64, random: impl FnOnce() -> Nonce) -> Result<Vec<Act>, End> {
        let Some((header, body)) = frame.split_first_chunk::<HEADER>() else { return Ok(Vec::new()) };
        let is = |at: usize, mac: Mac| header[at..at + 6] == mac;
        let to_us = is(4, self.us);
        if !is(10, self.them) || !to_us && header[4] & 1 == 0 {
            return Ok(Vec::new());
        }
        const TYPE: u8 = 0b11 << 2;
        const DATA: u8 = 0b10 << 2;
        match header[0] {
            FRAME_LEAVE | FRAME_LEFT if header[1] & ENCRYPTED == 0 => self.thrown_out(body, now),
            FRAME_ASK if to_us && self.stage == Stage::Asking => self.answered(body, now),
            FRAME_JOINED if to_us && self.stage == Stage::Joining => self.joined(body, now),
            kind if kind & TYPE == DATA => Ok(self.data_heard(frame, header, decrypted, to_us, now, random)),
            _ => Ok(Vec::new()),
        }
    }

    fn thrown_out(&self, body: &[u8], now: u64) -> Result<Vec<Act>, End> {
        let why = body.first_chunk().map_or(0, |two| u16::from_le_bytes(*two));
        Err(match (self.stage, why) {
            // "The checksum is wrong" and "the handshake takes too long":
            // what a wrong password leads to. Some say "no longer valid",
            // which at once means that it had us as a member already.
            (Stage::Proving, 14 | 15) => self.unproven(),
            (Stage::Proving, 2) if now >= self.since + ANSWER => self.unproven(),
            (Stage::In, _) => end(format!("it ended the connection (reason {why})"), true),
            _ => end(format!("it broke off (reason {why})"), true),
        })
    }

    fn answered(&mut self, body: &[u8], now: u64) -> Result<Vec<Act>, End> {
        match body.first_chunk() {
            Some([0, 0, 2, 0, 0, 0]) => {
                self.enter(Stage::Joining, now);
                Ok(vec![self.ask(now)])
            }
            Some([0, 0, 2, 0, low, high]) => Err(end(format!("it doesn't want to talk to us (status {})", u16::from_le_bytes([*low, *high])), false)),
            _ => Ok(Vec::new()),
        }
    }

    fn joined(&mut self, body: &[u8], now: u64) -> Result<Vec<Act>, End> {
        const NUMBER: u16 = 0x3FFF;
        const LATER: u16 = 30;
        let Some(&[_, _, low, high, a, b]) = body.first_chunk() else { return Ok(Vec::new()) };
        match u16::from_le_bytes([low, high]) {
            0 => {}
            17 => return Err(end("it's full: it has as many members as it takes", true)),
            LATER => return Err(end("it asks us to come back later", true)),
            status => return Err(end(format!("it refuses us (status {status})"), false)),
        }
        let taken = Act::Taken(u16::from_le_bytes([a, b]) & NUMBER);
        if self.handshake.is_some() {
            self.enter(Stage::Proving, now);
            return Ok(vec![taken]);
        }
        self.enter(Stage::In, now);
        Ok(vec![taken, Act::In])
    }

    fn data_heard(&mut self, frame: &[u8], header: &[u8; HEADER], decrypted: bool, to_us: bool, now: u64, random: impl FnOnce() -> Nonce) -> Vec<Act> {
        const EMPTY: u8 = 1 << 6;
        const HAS_PRIORITY: u8 = 1 << 7;
        const SEVERAL: u8 = 1 << 7;
        const DIRECTION: u8 = TO_ACCESS_POINT | FROM_ACCESS_POINT;
        let nothing = Vec::new;
        let from: Mac = core::array::from_fn(|at| header[16 + at]);
        let is_piece = header[1] & MORE_PIECES != 0 || header[22] & 0xF != 0;
        // (We hear our own broadcasts from it too.)
        if !matches!(self.stage, Stage::Proving | Stage::In) || header[1] & DIRECTION != FROM_ACCESS_POINT || header[0] & EMPTY != 0 || is_piece || from == self.us {
            return nothing();
        }
        let (mut start, mut priority) = (HEADER, 0);
        if header[0] & HAS_PRIORITY != 0 {
            let Some(&first) = frame.get(HEADER) else { return nothing() };
            // (Several in one weren't agreed on.)
            if first & SEVERAL != 0 {
                return nothing();
            }
            priority = (first & 0xF) as usize;
            start += if header[1] & MORE_HEADER != 0 { 6 } else { 2 };
        }
        let encrypted = header[1] & ENCRYPTED != 0;
        let opened;
        let body = if !encrypted {
            frame.get(start..)
        } else if decrypted {
            self.unnumber(frame.get(start..).unwrap_or_default(), priority, to_us)
        } else {
            opened = self.groups.iter_mut().flatten().find_map(|group| match group {
                Group::Tkip(tkip) if !to_us => tkip.open(frame).ok(),
                _ => None,
            });
            opened.as_deref()
        };
        let Some((vendor, rest)) = body.and_then(|body| body.split_first_chunk::<6>()) else { return nothing() };
        if *vendor != NO_VENDOR && *vendor != OLD_ETHERNET || rest.len() < 2 {
            return nothing();
        }
        if rest[..2] == TYPE_PROOF {
            return if to_us { self.proof(&rest[2..], encrypted, now, random) } else { nothing() };
        }
        // In a network with a password, nothing else comes in the clear.
        if self.stage != Stage::In || !encrypted && self.handshake.is_some() {
            return nothing();
        }
        vec![Act::Deliver([&header[4..10], &from, rest].concat())]
    }

    /// Without what encryption put around it, if its number is a new one.
    fn unnumber<'a>(&mut self, body: &'a [u8], priority: usize, to_us: bool) -> Option<&'a [u8]> {
        let (&[a, b, _, index, c, d, e, f], rest) = body.split_first_chunk::<NUMBERS>()?;
        let text = rest.get(..rest.len().checked_sub(CHECKSUM)?)?;
        let number = u64::from_le_bytes([a, b, c, d, e, f, 0, 0]);
        let heard = if to_us {
            self.key.and(Some(&mut self.heard))?
        } else {
            match &mut self.groups[(index >> 6) as usize] {
                Some(Group::Aes(heard)) => heard,
                _ => return None,
            }
        };
        let last = &mut heard[priority];
        if index & LONG_NUMBER == 0 || number <= *last {
            return None;
        }
        *last = number;
        Some(text)
    }

    /// A frame of the handshake. What isn't right about one is only logged:
    /// anybody can send them.
    fn proof(&mut self, bytes: &[u8], encrypted: bool, now: u64, random: impl FnOnce() -> Nonce) -> Vec<Act> {
        let Some(handshake) = &mut self.handshake else { return Vec::new() };
        let outcome = match handshake.hear(bytes, random) {
            Ok(outcome) => outcome,
            Err(why) => {
                crate::serial_println!("[wifi]  a handshake frame is ignored: {}", why);
                return Vec::new();
            }
        };
        let done = handshake.is_done();
        // It goes as the question came: the access point may not have the
        // new key in use yet. (There's nothing secret in it.)
        let key = self.key.filter(|_| encrypted);
        let mut acts = vec![Act::Send(self.data(Kind::Proof, self.them, &[&TYPE_PROOF, &outcome.reply[..]].concat(), key))];
        if let Some(key) = outcome.own {
            (self.key, self.sent, self.heard) = (Some(key), 0, [0; 16]);
            acts.push(Act::Install(key, None));
        }
        if let Some(group) = outcome.group {
            let [a, b, c, d, e, f] = group.counter;
            let slot = &mut self.groups[(group.index & 3) as usize];
            match group.key {
                Secret::Aes(key) => {
                    *slot = Some(Group::Aes([u64::from_le_bytes([a, b, c, d, e, f, 0, 0]); 16]));
                    acts.push(Act::Install(key, Some(group.index)));
                }
                Secret::Tkip(key) => *slot = Some(Group::Tkip(Tkip::new(group.index, &key, group.counter))),
            }
        }
        if done && self.stage == Stage::Proving {
            self.enter(Stage::In, now);
            acts.push(Act::In);
        }
        acts
    }
}
