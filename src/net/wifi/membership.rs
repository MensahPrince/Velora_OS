// ============================================================
// net/wifi/membership.rs
// What Intel's firmware for daily use is told to join a network and to be
// in one, as bytes: no card is needed here (join.rs has what's said to the
// network itself). Which commands there are, their order and their fields
// are known from Linux's iwlwifi (mvm/ and fw/api/), read as reference
// only.
//
// The firmware deals in things with numbers, of which there's one each
// here, number 0: a radio channel, an identity on it, bound together, and
// a "station", which is the access point.
//
// For now it sends at Wi-Fi's older speeds, up to 54 Mb/s, one frame at a
// time, and never dozes.
// ============================================================

use super::daily::{self, needed, put, saving, spare, words, Step, COMMON};
use super::join::{self, Kind};
use super::networks::{Beat, Network};
use super::settings::Radio;
use alloc::vec;
use alloc::vec::Vec;

const ADD: u32 = 1;
const CHANGE: u32 = 2;
const NOTHING: u32 = !0;
const LOW_BAND: u16 = 14;

/// The queues for what's sent: one for what's about joining, and one for
/// the rest.
pub const QUEUES: [u8; 2] = [5, 10];
/// What a queue is for, as the firmware counts it: a priority, or this.
const MANAGEMENT: u8 = 8;
const NORMAL: u8 = 0;

/// The access point's number as a station.
const STATION: u8 = 0;

// Messages about it all, by their number (none has a group).
pub const SENT: u8 = 0x1C;
pub const TIME: u8 = 0x2A;
pub const MISSED_BEACONS: u8 = 0xA2;

/// The queue a frame goes in, as an index of `QUEUES`.
pub fn queue(kind: Kind) -> usize {
    match kind {
        Kind::Management | Kind::Request => 0,
        Kind::Proof | Kind::Data => 1,
    }
}

/// Up to being on its channel, for long enough to join.
pub fn before_joining(mac: [u8; 6], radio: &Radio, network: &Network) -> Vec<Step> {
    let mut steps = vec![
        needed("its channel", (COMMON, 0x08), channel(radio, network)),
        needed("tying itself to the channel", (COMMON, 0x2B), words(&[0, ADD, 0, NOTHING, NOTHING, 0])),
        needed("which network it is", daily::IDENTITY, identity(mac, network, None)),
        needed("the access point", daily::ADD_STATION, station(network, 0, false, 0)),
        speeds(radio, network),
    ];
    for (index, queue) in QUEUES.into_iter().enumerate() {
        steps.push(needed("a queue", (COMMON, 0x1D), queue_settings(queue)));
        let queues = QUEUES[..=index].iter().fold(0, |all, queue| all | 1 << queue);
        steps.push(needed("the access point's queues", daily::ADD_STATION, station(network, queues, true, 0)));
    }
    steps.push(needed("time on the channel", (COMMON, 0x29), time()));
    steps
}

/// Once it has been taken, as member `number`.
pub fn once_taken(mac: [u8; 6], radio: &Radio, network: &Network, number: u16, beat: Beat) -> Vec<Step> {
    /// In use, and how it's shared out: all of it to the one channel.
    const ALL: u32 = 128;
    const IN: u32 = 1;
    const FULL: u32 = 4096;
    const WAIT: [u32; 2] = [2016, 320];
    const WAIT_FOR_ALL: [u32; 2] = [10_016, 2016];
    let mut shares = vec![0, ALL, 0, 0];
    shares.extend([[NOTHING, 0, 0, 0]; 3].concat());
    let queues = QUEUES.iter().fold(0, |all, queue| all | 1 << queue);
    vec![
        needed("that it has joined", daily::IDENTITY, identity(mac, network, Some((number, beat)))),
        needed("the access point's member", daily::ADD_STATION, station(network, queues, true, number)),
        needed("its share of the time", (COMMON, 0x2C), words(&shares)),
        saving(IN, FULL, [WAIT, WAIT, WAIT_FOR_ALL, WAIT, WAIT]),
        // Not to doze, but to show now and then that it's still there.
        spare("its use of power in the network", (COMMON, 0xA9), power()),
        spare("what's for groups", (COMMON, 0xD0), groups(network)),
        speeds(radio, network),
    ]
}

fn channel(radio: &Radio, network: &Network) -> Vec<u8> {
    // Listen with two antennas if there are two, always.
    let listening = radio.receive.count_ones().min(2);
    let low = network.channel <= LOW_BAND;
    let mut data = words(&[0, ADD, 0, 0, 0, radio.send as u32, (radio.receive as u32) << 1 | listening << 10 | listening << 12, 0, 0]);
    // (20 MHz wide, so its own part of it is the first.)
    put(&mut data, 16, [low as u8, network.channel as u8, 0, 0]);
    data
}

/// The card as a member of this network, or about to be.
fn identity(mac: [u8; 6], network: &Network, member: Option<(u16, Beat)>) -> Vec<u8> {
    const FOR_EVERYBODY: u32 = 1 << 2;
    const BEACONS: u32 = 1 << 6;
    const ANNOUNCE: u32 = 1 << 3;
    const SHORT_SLOTS: u32 = 1 << 4;
    let terms = &network.terms;
    let mut data = daily::identity(mac);
    put(&mut data, 4, CHANGE.to_le_bytes());
    put(&mut data, 24, network.access_point);
    let [slow, fast] = answers(network);
    put(&mut data, 32, slow.to_le_bytes());
    put(&mut data, 36, fast.to_le_bytes());
    put(&mut data, 40, if terms.announce { ANNOUNCE } else { 0 }.to_le_bytes());
    put(&mut data, 48, if terms.short_slots || network.channel > LOW_BAND { SHORT_SLOTS } else { 0 }.to_le_bytes());
    put(&mut data, 52, if member.is_some() { FOR_EVERYBODY } else { FOR_EVERYBODY | BEACONS }.to_le_bytes());
    let interval = terms.interval as u32;
    put(&mut data, 116, interval.to_le_bytes());
    put(&mut data, 124, (interval * terms.every as u32).to_le_bytes());
    if let Some((number, beat)) = member {
        let until = beat.left as u32 * interval * 1024;
        put(&mut data, 100, 1u32.to_le_bytes());
        put(&mut data, 104, beat.ours.wrapping_add(until).to_le_bytes());
        put(&mut data, 108, beat.theirs.wrapping_add(until as u64).to_le_bytes());
        put(&mut data, 136, (number as u32).to_le_bytes());
        put(&mut data, 140, beat.ours.to_le_bytes());
    }
    data
}

/// The speeds to answer at, a bit each: those everybody has to know, and
/// the standard's own that are slower than all of those.
fn answers(network: &Network) -> [u32; 2] {
    const SLOW: [u8; 4] = [2, 4, 11, 22];
    const FAST: [u8; 8] = [12, 18, 24, 36, 48, 72, 96, 108];
    let of = |all: &[u8], always: &[u8]| {
        let has_to = |speed: &u8| network.terms.speeds.contains(&(speed | 0x80));
        let lowest = all.iter().copied().find(has_to).unwrap_or(u8::MAX);
        let chosen = |speed: &u8| has_to(speed) || *speed == always[0] || always.contains(speed) && *speed < lowest;
        all.iter().enumerate().filter(|(_, speed)| chosen(speed)).fold(0, |bits, (index, _)| bits | 1 << index)
    };
    [of(&SLOW, &SLOW), of(&FAST, &[12, 24, 48])]
}

fn station(network: &Network, queues: u32, change: bool, number: u16) -> Vec<u8> {
    /// What the flags say of its speeds: none of the newer ones.
    const OF_SPEEDS: u32 = 3 << 26 | 3 << 28 | 1 << 17;
    const QUEUES: u8 = 1 << 7;
    let mut data = vec![0; 48];
    data[0] = change as u8;
    // (Frames one by one.)
    put(&mut data, 2, [0xFF; 2]);
    put(&mut data, 8, network.access_point);
    data[16] = STATION;
    data[17] = if change { QUEUES } else { 0 };
    put(&mut data, 24, OF_SPEEDS.to_le_bytes());
    put(&mut data, 36, number.to_le_bytes());
    put(&mut data, 40, queues.to_le_bytes());
    data
}

fn queue_settings(queue: u8) -> Vec<u8> {
    const WINDOW: u8 = 64;
    // (The ways from memory into the card: 3 is for voice, 1 for the rest.)
    let (what, way, may_group) = if queue == QUEUES[0] { (MANAGEMENT, 3, 0) } else { (NORMAL, 1, 1) };
    vec![0, STATION, what, queue, 1, may_group, way, WINDOW, 0, 0, 0, 0]
}

fn time() -> Vec<u8> {
    const TO_JOIN: u32 = 0;
    const DELAY: u32 = 500;
    const LENGTH: u32 = 600;
    /// Tell when it starts and ends, and start as soon as it can.
    const HOW: u32 = 1 << 0 | 1 << 1 | 1 << 11;
    words(&[0, ADD, TO_JOIN, 0, DELAY, 0, 1, LENGTH, 1 | HOW << 16])
}

/// Whether a message on `time` says that it has started (not ended).
pub fn time_started(message: &[u8]) -> Option<bool> {
    const STARTED: u8 = 1 << 0;
    message.get(16).map(|action| action & STARTED != 0)
}

fn power() -> Vec<u8> {
    const SHOW_EVERY: u16 = 25;
    let mut data = vec![0; 40];
    put(&mut data, 6, SHOW_EVERY.to_le_bytes());
    data
}

fn groups(network: &Network) -> Vec<u8> {
    let mut data = vec![1, 0, 0, 1];
    data.extend(network.access_point);
    data.extend([0; 2]);
    data
}

/// How many beacons in a row it has missed, with nothing else heard.
pub fn missed_beacons(message: &[u8]) -> u32 {
    message.get(4..8).and_then(|four| four.try_into().ok()).map_or(0, u32::from_le_bytes)
}

// ---- Speeds ----

/// A speed, in halves of a megabit, as the card has it: a code, and which
/// antenna.
fn speed_code(speed: u8, antenna: u32) -> u32 {
    const SLOW_KIND: u32 = 1 << 9;
    let code = match speed {
        2 => 10 | SLOW_KIND,
        4 => 20 | SLOW_KIND,
        11 => 55 | SLOW_KIND,
        22 => 110 | SLOW_KIND,
        18 => 15,
        24 => 5,
        36 => 7,
        48 => 9,
        72 => 11,
        96 => 1,
        108 => 3,
        _ => 13,
    };
    code | antenna << 14
}

/// The speeds to try, one after the other, until a frame arrives: from
/// what its strength promises down to the slowest.
fn speeds(radio: &Radio, network: &Network) -> Step {
    const TRIES: usize = 16;
    const GROUP_TIME: u16 = 4000;
    /// Which fields there are (one stream).
    const VALID: u32 = 1 << 31;
    let fastest = match network.strength {
        -65.. => 108,
        -72.. => 72,
        -78.. => 48,
        -84.. => 24,
        _ => 12,
    };
    let mut known = join::speeds(network);
    let slowest = known.first().copied().unwrap_or(12);
    known.retain(|speed| *speed <= fastest);
    // The first two twice.
    let mut tries: Vec<u8> = known.iter().rev().enumerate().flat_map(|(index, speed)| vec![*speed; if index < 2 { 2 } else { 1 }]).collect();
    tries.resize(TRIES, slowest);
    // The antennas in turn.
    let antennas: Vec<u32> = [1, 2].into_iter().filter(|antenna| radio.send as u32 & antenna != 0).collect();
    let antenna = |index: usize| if antennas.is_empty() { 1 } else { antennas[index % antennas.len()] };

    let mut data = vec![0; 16];
    data[0] = STATION;
    data[6] = antenna(0) as u8;
    data[7] = 3;
    put(&mut data, 12, GROUP_TIME.to_le_bytes());
    put(&mut data, 14, [3, 63]);
    data.extend(words(&[0]));
    data.extend(tries.iter().enumerate().flat_map(|(index, speed)| speed_code(*speed, antenna(index)).to_le_bytes()));
    data.extend(VALID.to_le_bytes());
    needed("its speeds", (COMMON, 0x4E), data)
}

// ---- Keys ----

/// A key to decrypt with: for what's between the two, or for everybody,
/// with its index.
pub fn install(key: &[u8; 16], group: Option<u8>) -> Step {
    const AES: u16 = 2;
    const OF_STATION: u16 = 1 << 3;
    const GROUP: u16 = 1 << 14;
    let flags = AES | OF_STATION | group.map_or(0, |index| GROUP | (index as u16) << 8);
    let mut data = vec![0; 64];
    data[0] = STATION;
    // Where it's kept: ours in the first place.
    data[1] = group.map_or(0, |index| 1 + index);
    put(&mut data, 2, flags.to_le_bytes());
    put(&mut data, 4, *key);
    needed("a key", (COMMON, 0x17), data)
}

// ---- Sending ----

/// What's before a Wi-Fi frame in memory, with the header of the command
/// it is. `at`: where in memory this will be.
pub const BEFORE_FRAME: usize = 60;
/// What a frame's header has.
const FRAME_HEADER: usize = 24;

pub fn send(network: &Network, radio: &Radio, frame: &join::Frame, number: u16, at: u64) -> Vec<u8> {
    const WANT_ANSWER: u32 = 1 << 3;
    const BY_TABLE: u32 = 1 << 4;
    /// Before Bluetooth.
    const FIRST: u32 = 3 << 11;
    const NUMBER_IT: u32 = 1 << 13;
    const AES: u8 = 2;
    /// Of asking whether it's free, and of the frame.
    const TRIES: [u8; 2] = [60, 15];
    let low = network.channel <= LOW_BAND;
    let about = frame.kind != Kind::Data;
    let mut flags = WANT_ANSWER | NUMBER_IT;
    let mut speed = 0;
    if about {
        let slowest = join::speeds(network).first().copied().unwrap_or(12);
        speed = speed_code(slowest, if radio.send & 1 != 0 { 1 } else { 2 });
        flags |= if low { FIRST } else { 0 };
    } else {
        flags |= BY_TABLE;
    }
    let mut data = vec![0; BEFORE_FRAME];
    let [number, queue] = number.to_le_bytes();
    put(&mut data, 0, [SENT, 0, number, queue]);
    put(&mut data, 4, (frame.bytes.len() as u16).to_le_bytes());
    put(&mut data, 8, flags.to_le_bytes());
    put(&mut data, 16, speed.to_le_bytes());
    data[20] = STATION;
    if let Some(key) = frame.key {
        data[21] = AES;
        put(&mut data, 24, key);
    }
    put(&mut data, 44, NOTHING.to_le_bytes());
    // Where it notes how often it has tried.
    let [a, b, c, d, e, ..] = (at + 12).to_le_bytes();
    put(&mut data, 48, [a, b, c, d, e]);
    put(&mut data, 53, TRIES);
    data[55] = if queue == QUEUES[0] { MANAGEMENT } else { NORMAL };
    // How long the access point's answer may take: it isn't to doze then.
    data[56] = match frame.kind {
        Kind::Data => 0,
        Kind::Management | Kind::Proof => 2,
        Kind::Request => 3,
    };
    data.extend(&frame.bytes);
    data
}

/// The pieces it's sent in: its beginning, up to the frame's header, and
/// what's in it.
pub fn send_pieces(at: u64, length: usize) -> [(u64, usize); 3] {
    const FIRST: usize = 20;
    const HEAD: usize = BEFORE_FRAME + FRAME_HEADER;
    [(at, FIRST), (at + FIRST as u64, HEAD - FIRST), (at + HEAD as u64, length - HEAD)]
}

/// A frame's length as the queue has it, in words: with what the card adds.
pub fn length_entry(frame: &join::Frame) -> u16 {
    const CHECK: usize = 4;
    const BETWEEN: usize = 4;
    const AES: usize = 8;
    let length = frame.bytes.len() + CHECK + BETWEEN + if frame.key.is_some() { AES } else { 0 };
    length.div_ceil(4) as u16 | (STATION as u16) << 12
}

/// Whether a frame arrived, from the message on it.
pub fn arrived(message: &[u8]) -> bool {
    message.get(36).is_some_and(|status| matches!(status, 1 | 2))
}
