// ============================================================
// net/wifi/daily.rs
// What Intel's firmware for daily use is told before it can look for
// networks, as bytes: no card is needed here. Which commands there are,
// their order and their fields are known from Linux's iwlwifi (mvm/ and
// fw/api/), read as reference only; the formats are those of the firmware
// for the 8000 series that `Firmware::is_understood` accepts.
//
// Looking for networks is only listening here: every access point says ten
// times a second that it's there. Nothing is sent, so no country's rules
// can be broken.
// ============================================================

use super::settings::Radio;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

/// Most commands' group; others have their own.
pub const COMMON: u8 = 1;
const HEAT: u8 = 4;
const DATA: u8 = 5;

/// The command that takes calibration results, one each.
pub const CALIBRATION: (u8, u8) = (COMMON, 0x6C);
pub const COUNTRY: (u8, u8) = (COMMON, 0xC8);
pub const ADD_STATION: (u8, u8) = (COMMON, 0x18);
pub const IDENTITY: (u8, u8) = (COMMON, 0x28);

/// A command, by its group and number.
pub struct Step {
    pub what: &'static str,
    pub id: (u8, u8),
    pub data: Vec<u8>,
    /// Whether networks can't be looked for without it.
    pub needed: bool,
}

pub fn needed(what: &'static str, id: (u8, u8), data: Vec<u8>) -> Step {
    Step { what, id, data, needed: true }
}

pub fn spare(what: &'static str, id: (u8, u8), data: Vec<u8>) -> Step {
    Step { what, id, data, needed: false }
}

pub fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// Put `bytes` in at `at`.
pub fn put<const N: usize>(data: &mut [u8], at: usize, bytes: [u8; N]) {
    data[at..at + N].copy_from_slice(&bytes);
}

// ---- The part of the program that stays in the PC's memory ----

pub const FETCHED_PAGE: usize = 4096;
/// It's fetched by blocks of 8 pages.
pub const FETCHED_BLOCK: usize = 8 * FETCHED_PAGE;
const FETCHED_BLOCKS: usize = 32;

/// Where it is: its signature, in a page, and the program, in a row.
pub fn fetched(signature: u64, program: u64, length: usize) -> Result<Step, &'static str> {
    let blocks = length.div_ceil(FETCHED_BLOCK);
    if length == 0 || length % FETCHED_PAGE != 0 || blocks > FETCHED_BLOCKS {
        return Err("the part of its firmware that stays in memory has a wrong size");
    }
    let pages_in_last = (length - (blocks - 1) * FETCHED_BLOCK) / FETCHED_PAGE;
    let mut data = vec![0; 12 + 4 * (1 + FETCHED_BLOCKS)];
    // (Signed, and in use.)
    put(&mut data, 0, (1u32 << 9 | 1 << 8 | pages_in_last as u32).to_le_bytes());
    put(&mut data, 4, FETCHED_BLOCK.ilog2().to_le_bytes());
    put(&mut data, 8, (blocks as u32).to_le_bytes());
    put(&mut data, 12, ((signature / FETCHED_PAGE as u64) as u32).to_le_bytes());
    for block in 0..blocks {
        let at = program + (block * FETCHED_BLOCK) as u64;
        put(&mut data, 16 + 4 * block, ((at / FETCHED_PAGE as u64) as u32).to_le_bytes());
    }
    Ok(needed("the rest of its program", (COMMON, 0x4F), data))
}

// ---- Getting it ready ----

/// The calibration results as the daily program is to get them: by kind,
/// then by group of channels, the last of each.
pub fn calibration<'a>(results: impl Iterator<Item = &'a [u8]>) -> Result<Vec<Vec<u8>>, &'static str> {
    /// Its settings, and what's the same for all channels.
    const GENERAL: [u16; 2] = [1, 2];
    /// By groups of channels.
    const GROUPED: [u16; 2] = [4, 5];
    let mut sorted = BTreeMap::new();
    for result in results {
        let word = |at: usize| Some(u16::from_le_bytes(result.get(at..at + 2)?.try_into().ok()?));
        let (Some(kind), Some(length)) = (word(0), word(2)) else { return Err("a result is too short") };
        let whole = result.get(..4 + length as usize).ok_or("a result is cut short")?;
        if GENERAL.contains(&kind) {
            sorted.insert((kind, 0), whole.to_vec());
        } else if GROUPED.contains(&kind) && length >= 2 {
            sorted.insert((kind, word(4).unwrap_or(0)), whole.to_vec());
        }
    }
    if GENERAL.iter().any(|kind| !sorted.contains_key(&(*kind, 0))) {
        return Err("a result is missing");
    }
    Ok(sorted.into_values().collect())
}

/// How it saves up what it receives before telling the PC: until there's so
/// much of it, or by kind until it has waited so long.
pub fn saving(state: u32, full: u32, waits: [[u32; 2]; 5]) -> Step {
    const FULL_IN_SEARCH: u32 = 4096;
    const LONG_WAIT: u32 = 1_000_000;
    let mut saving = vec![state, FULL_IN_SEARCH, full];
    saving.extend([LONG_WAIT; 10]);
    saving.extend(waits.concat());
    spare("how to save up what it receives", (COMMON, 0xD1), words(&saving))
}

/// Before the calibration: how it saves up what it receives, and which
/// antennas there are.
pub fn before_calibration(radio: &Radio) -> [Step; 2] {
    /// Not joined to a network.
    const ALONE: u32 = 3;
    const FULL: u32 = 8192;
    /// At most, and with nothing coming, in microseconds.
    const SHORT_WAIT: [u32; 2] = [400, 160];
    [
        saving(ALONE, FULL, [SHORT_WAIT; 5]),
        needed("its antennas", (COMMON, 0x98), words(&[radio.send as u32])),
    ]
}

/// The queue and the "station" that looking for networks is done as.
const SEARCH_QUEUE: u8 = 1;
const SEARCH_STATION: u8 = 1;

/// After the calibration, up to asking for the country's rules.
pub fn after_calibration(radio: &Radio, firmware: u32, calibrate: [u32; 2]) -> Vec<Step> {
    const SHARE_WITH_BLUETOOTH: u32 = 1;
    /// Priorities, calls, and 5 GHz left to Wi-Fi.
    const SHARING: u32 = 1 << 0 | 1 << 2 | 1 << 4;
    /// The search isn't of any network's address.
    const NO_NETWORK: u8 = 4;
    const NO_TRAFFIC_CLASS: u8 = 8;
    const WAY: u8 = 5;
    const FOR_SEARCHING: u8 = 4;

    let queue = [0, SEARCH_STATION, NO_TRAFFIC_CLASS, SEARCH_QUEUE, 1, 0, WAY, 64, 0, 0, 0, 0];
    let mut station = vec![0; 48];
    put(&mut station, 2, [0xFF; 2]);
    station[4] = NO_NETWORK;
    station[16] = SEARCH_STATION;
    station[35] = FOR_SEARCHING;
    put(&mut station, 40, (1u32 << SEARCH_QUEUE).to_le_bytes());

    vec![
        needed("its radio's settings", (COMMON, 0x6A), words(&[radio.config(firmware), calibrate[0], calibrate[1]])),
        spare("sharing with Bluetooth", (COMMON, 0x9B), words(&[SHARE_WITH_BLUETOOTH, SHARING])),
        needed("where its commands come from", (DATA, 0x00), words(&[0])),
        needed("a queue for searching", (COMMON, 0x1D), queue.to_vec()),
        needed("a station for searching", ADD_STATION, station),
        // (It looks after its own heat if there's nothing to report.)
        spare("no reports of its heat", (HEAT, 0x04), vec![0; 20]),
        // It isn't to doze.
        spare("its use of power", (COMMON, 0x77), vec![0; 4]),
    ]
}

/// The tail of the ring of the queue for searching, for the card's register.
pub const SEARCH_QUEUE_EMPTY: u32 = (SEARCH_QUEUE as u32) << 8;

/// Whether the station was added.
pub fn station_added(answer: &[u8]) -> bool {
    answer.first() == Some(&1)
}

// ---- Which channels there are ----

/// The channels the card knows, in the order it lists them.
const CHANNELS: [u8; 51] = {
    let mut channels = [0; 51];
    let mut at = 0;
    while at < 51 {
        channels[at] = match at {
            0..14 => at + 1,
            14..42 => 36 + (at - 14) * 4,
            _ => 149 + (at - 42) * 4,
        } as u8;
        at += 1;
    }
    channels
};
const LOW_BAND: usize = 14;
/// In a channel's flags: it may be used where the PC is.
const MAY_USE: u16 = 1;

/// In the settings' section on countries: whether the firmware keeps their
/// rules itself. Its place depends on the settings' version.
fn keeps_rules(section: &[u8], version: u32) -> bool {
    let at = 2 * if version & 0xFFFF < 0xE39 { 0x4C7 } else { 0x507 };
    section.get(at).is_some_and(|byte| byte & 7 != 0)
}

/// The rules of the country the PC is in.
#[derive(Debug, PartialEq)]
pub struct Rules {
    /// Its two letters, if they're known.
    pub country: Option<[u8; 2]>,
    channels: Vec<u8>,
}

impl Rules {
    fn new(country: Option<[u8; 2]>, flags: impl Iterator<Item = u16>) -> Rules {
        let channels = CHANNELS.into_iter().zip(flags).filter(|(_, flags)| flags & MAY_USE != 0).map(|(channel, _)| channel);
        Rules { country, channels: channels.collect() }
    }

    /// The rules in the settings, if the firmware doesn't keep them.
    pub fn from_settings(section: &[u8], version: u32) -> Option<Rules> {
        (!keeps_rules(section, version)).then(|| Rules::new(None, section.chunks_exact(2).map(|two| u16::from_le_bytes([two[0], two[1]]))))
    }

    /// Ask for the ones the firmware goes by now.
    pub fn ask() -> Step {
        /// Any country, and it's a question.
        const WHICHEVER: [u8; 2] = *b"ZZ";
        const TELL_ME: u8 = 0x10;
        let mut data = vec![0; 28];
        put(&mut data, 0, WHICHEVER);
        data[2] = TELL_ME;
        needed("the country's rules", COUNTRY, data)
    }

    pub fn from_answer(answer: &[u8]) -> Option<Rules> {
        let [low, high] = answer.get(4..6)?.try_into().ok()?;
        let count = u32::from_le_bytes(answer.get(12..16)?.try_into().ok()?) as usize;
        let flags = answer.get(16..)?.chunks_exact(4).map(|four| u16::from_le_bytes([four[0], four[1]]));
        let country = Some([high, low]).filter(|letters| letters.iter().all(u8::is_ascii_uppercase) && letters != b"ZZ");
        (flags.len() >= count).then(|| Rules::new(country, flags.take(count)))
    }

    /// The channels to listen on, `most` of them at most.
    fn to_search(&self, radio: &Radio, most: usize) -> Vec<u8> {
        let has = |channel: &u8| if *channel <= CHANNELS[LOW_BAND - 1] { radio.low_band } else { radio.high_band };
        self.channels.iter().copied().filter(has).take(most).collect()
    }
}

// ---- Looking for networks ----

/// The times to listen for on a channel, in milliseconds: having asked,
/// not having asked, in parts, and where it's busy.
const LISTEN: [u8; 4] = [10, 110, 44, 90];

/// What it needs once, before the first search: `most` channels are the
/// room there is in one.
pub fn before_searching(mac: [u8; 6], radio: &Radio, most: usize) -> [Step; 2] {
    [
        needed("how to search", (COMMON, 0x0C), search_settings(mac, radio, most)),
        needed("who it is", IDENTITY, identity(mac)),
    ]
}

/// Ask for a search. None if there's no channel to search.
pub fn search(mac: [u8; 6], radio: &Radio, rules: &Rules, most: usize) -> Option<Step> {
    let channels = rules.to_search(radio, most);
    (!channels.is_empty()).then(|| needed("a search", (COMMON, 0x0D), search_request(mac, &channels, most)))
}

fn search_settings(mac: [u8; 6], radio: &Radio, most: usize) -> Vec<u8> {
    /// On, with what it has and may ask for by itself; and which of the
    /// fields below are filled in: all of them. Not in parts.
    const SET: u32 = 1 << 0 | 1 << 3 | 0b1111 << 8 | 0b111 << 13 | 1 << 17;
    /// Every rate there is, as those it has and those it has to have.
    const RATES: u32 = 0x0FFF_0FFF;
    /// Quick looks at which channels are in use, and asking on those where
    /// that's only allowed if somebody is there.
    const QUICK: u8 = 0b1111;
    // (All it knows, for the rules may change.)
    let count = CHANNELS.len().min(most).min(63);
    let mut data = words(&[SET | (count as u32) << 26, radio.send as u32, radio.receive as u32, RATES, 0, 0]);
    data.extend(LISTEN);
    data.extend(mac);
    data.extend([SEARCH_STATION, QUICK]);
    data.extend(&CHANNELS[..count]);
    data.resize(36 + most, 0);
    data
}

/// The card as a member of a network, though it isn't in one yet.
pub fn identity(mac: [u8; 6]) -> Vec<u8> {
    const ADD: u32 = 1;
    const MEMBER: u32 = 5;
    /// The slow rates that answers are given at: 1 to 11 Mb/s, and 6, 12, 24.
    const RATES: [u32; 2] = [0xF, 0x15];
    /// Hear what's for everybody, and beacons.
    const HEAR: u32 = 1 << 2 | 1 << 6;
    /// For background, normal, video and voice: the shortest and longest
    /// waits before sending, the pause, and for how long (the 802.11
    /// standard's defaults).
    const TURNS: [(u16, u16, u8, u16); 4] = [(15, 1023, 7, 0), (15, 1023, 3, 0), (7, 15, 2, 3008), (3, 7, 2, 1504)];
    const LISTEN_EVERY: u32 = 10;
    let mut data = vec![0; 148];
    put(&mut data, 4, ADD.to_le_bytes());
    put(&mut data, 8, MEMBER.to_le_bytes());
    put(&mut data, 16, mac);
    put(&mut data, 32, RATES[0].to_le_bytes());
    put(&mut data, 36, RATES[1].to_le_bytes());
    put(&mut data, 52, HEAR.to_le_bytes());
    for (index, (shortest, longest, pause, time)) in TURNS.into_iter().enumerate() {
        let at = 60 + 8 * index;
        put(&mut data, at, shortest.to_le_bytes());
        put(&mut data, at + 2, longest.to_le_bytes());
        put(&mut data, at + 4, [pause, 1 << index]);
        put(&mut data, at + 6, time.to_le_bytes());
    }
    put(&mut data, 132, LISTEN_EVERY.to_le_bytes());
    data
}

fn search_request(mac: [u8; 6], channels: &[u8], most: usize) -> Vec<u8> {
    const URGENCY: u32 = 6;
    /// Tell of all networks, only listen, and stay longer where there are many.
    const HOW: u16 = 1 << 2 | 1 << 3 | 1 << 13;
    /// How many networks make it "many": usually, and on channels 1, 6, 11.
    const MANY: [u8; 2] = [2, 10];
    const LONGER_AT_MOST: u16 = 300;
    /// The question that would be asked: its header and an empty name.
    const QUESTION: usize = 26;
    let tail = 48 + 8 * most;
    let mut data = vec![0; tail + 12 + 16 + 512 + 20 * 34];
    put(&mut data, 8, URGENCY.to_le_bytes());
    put(&mut data, 12, HOW.to_le_bytes());
    data[16..19].copy_from_slice(&LISTEN[..3]);
    put(&mut data, 19, MANY);
    put(&mut data, 22, LONGER_AT_MOST.to_le_bytes());
    put(&mut data, 40, URGENCY.to_le_bytes());
    data[45] = channels.len() as u8;
    for (index, channel) in channels.iter().enumerate() {
        put(&mut data, 48 + 8 * index + 4, [*channel, 1]);
    }
    // Once.
    data[tail + 2] = 1;
    // Where the question's parts are: its header, and three that are empty.
    let question = tail + 12;
    put(&mut data, question + 2, (QUESTION as u16).to_le_bytes());
    for part in 1..4 {
        put(&mut data, question + 4 * part, (QUESTION as u16).to_le_bytes());
    }
    let frame = question + 16;
    data[frame] = 0x40;
    put(&mut data, frame + 4, [0xFF; 6]);
    put(&mut data, frame + 10, mac);
    put(&mut data, frame + 16, [0xFF; 6]);
    data
}

/// In a message's group and number: the search is over.
pub fn is_search_over(group: u8, command: u8) -> bool {
    group <= COMMON && command == 0x0F
}

/// Whether it went through all channels.
pub fn search_went_well(message: &[u8]) -> bool {
    message.get(6) == Some(&1)
}
