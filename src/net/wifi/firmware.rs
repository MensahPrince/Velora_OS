// ============================================================
// net/wifi/firmware.rs
// Intel's Wi-Fi firmware files: a header, then items of a kind, a length
// and that many bytes, padded to 4. Linux's iwl-drv.c and fw/file.h were
// read as reference only.
//
// A file has several programs ("images"): the one for setting the card up,
// and the one for daily use. Each is a list of sections, with the address
// in the card each goes to. Two addresses that aren't addresses separate
// the list: what's for the card's first processor, for its second, and
// what stays in the PC's memory for the second to fetch when needed.
// ============================================================

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

pub const MAGIC: u32 = 0x0A4C_5749; // "IWL\n"
pub const HEADER: usize = 88;
const NAME: Range<usize> = 8..72;

pub const KIND_DAILY: u32 = 19;
pub const KIND_SETUP: u32 = 20;
pub const KIND_CALIBRATE: u32 = 22;
pub const KIND_RADIO: u32 = 23;
/// Words of flags, each with its place: how commands look, and what it can do.
pub const KIND_FORMATS: u32 = 29;
pub const KIND_ABILITIES: u32 = 30;
pub const KIND_CHANNELS: u32 = 31;

/// Which image a `KIND_CALIBRATE` is about.
const CALIBRATE_DAILY: u32 = 0;
const CALIBRATE_SETUP: u32 = 1;

/// The flags that `net::wifi::daily` goes by: searches of this version (7),
/// stations with a kind; searches as commands, and queues of this kind.
const FORMATS_NEEDED: [u32; 2] = [1 << 30, 1 << 0];
/// Later versions of the search.
const FORMATS_UNKNOWN: [u32; 2] = [0, 1 << (42 - 32) | 1 << (56 - 32) | 1 << (58 - 32)];
const ABILITIES_NEEDED: u32 = 1 << 2 | 1 << 12;

pub const NEXT_PROCESSOR: u32 = 0xFFFF_CCCC;
pub const FETCHED: u32 = 0xAAAA_BBBB;

/// Some bytes for the card, at `address` in it.
#[derive(Debug, PartialEq)]
pub struct Section {
    pub address: u32,
    data: Range<usize>,
}

pub struct Firmware {
    file: Vec<u8>,
    pub version: String,
    /// Which radio it's for: a kind, a step and a dash, of 2 bits each; and
    /// from bits 16 and 20 on, which antennas it can send and receive with.
    pub radio: u32,
    /// What the setup image is to calibrate: at once, and on events.
    pub calibrate: [u32; 2],
    /// The same for the daily one.
    pub calibrate_daily: [u32; 2],
    /// How many channels there's room for in a search.
    pub channels: usize,
    formats: [u32; 2],
    abilities: u32,
    setup: Vec<Section>,
    daily: Vec<Section>,
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

impl Firmware {
    pub fn parse(file: Vec<u8>) -> Result<Firmware, &'static str> {
        if file.len() < HEADER || word(&file, 0) != Some(0) || word(&file, 4) != Some(MAGIC) {
            return Err("it isn't Intel Wi-Fi firmware");
        }
        let name = file[NAME].split(|byte| *byte == 0).next().unwrap_or_default();
        let version = String::from_utf8_lossy(name).into_owned();
        let (mut radio, mut calibrate, mut setup, mut daily) = (None, [[0; 2]; 2], Vec::new(), Vec::new());
        // (As many as there are if it doesn't say.)
        let (mut channels, mut formats, mut abilities) = (40, [0; 2], 0);
        let mut at = HEADER;
        while at < file.len() {
            let (Some(kind), Some(length)) = (word(&file, at), word(&file, at + 4)) else {
                return Err("it's cut short");
            };
            let start = at + 8;
            let end = start + length as usize;
            if end > file.len() {
                return Err("it's cut short");
            }
            match kind {
                KIND_DAILY | KIND_SETUP => {
                    if length < 4 {
                        return Err("a section has no address");
                    }
                    let section = Section { address: word(&file, start).unwrap_or(0), data: start + 4..end };
                    if kind == KIND_SETUP { setup.push(section) } else { daily.push(section) }
                }
                KIND_CALIBRATE if length >= 12 => {
                    if let Some(image @ (CALIBRATE_DAILY | CALIBRATE_SETUP)) = word(&file, start) {
                        calibrate[image as usize] = [4, 8].map(|at| word(&file, start + at).unwrap_or(0));
                    }
                }
                KIND_CHANNELS if length >= 4 => channels = word(&file, start).unwrap_or(0) as usize,
                KIND_FORMATS | KIND_ABILITIES if length >= 8 => {
                    let flags = word(&file, start + 4).unwrap_or(0);
                    match (kind, word(&file, start)) {
                        (KIND_FORMATS, Some(place @ 0..2)) => formats[place as usize] = flags,
                        (KIND_ABILITIES, Some(0)) => abilities = flags,
                        _ => {}
                    }
                }
                KIND_RADIO if length >= 4 => radio = word(&file, start),
                _ => {}
            }
            at = end.next_multiple_of(4);
        }
        let radio = radio.ok_or("it doesn't say which radio it's for")?;
        let [calibrate_daily, calibrate] = calibrate;
        let firmware = Firmware { file, version, radio, calibrate, calibrate_daily, channels, formats, abilities, setup, daily };
        for sections in [&firmware.setup, &firmware.daily] {
            if firmware.parts(sections).iter().any(|part| part.is_empty()) {
                return Err("a part of it is missing");
            }
        }
        Ok(firmware)
    }

    /// What's to be put in the card, for its first processor and its
    /// second, of the image for setting it up.
    pub fn setup(&self) -> [&[Section]; 2] {
        self.parts(&self.setup)
    }

    /// The same of the image for daily use.
    pub fn daily(&self) -> [&[Section]; 2] {
        self.parts(&self.daily)
    }

    /// What stays in the PC's memory of the daily image: its signature, and
    /// the program.
    pub fn fetched(&self) -> Option<[&Section; 2]> {
        let at = self.daily.iter().position(|section| section.address == FETCHED)?;
        Some([self.daily.get(at + 1)?, self.daily.get(at + 2)?])
    }

    /// Whether `net::wifi::daily` has its commands the way it wants them.
    pub fn is_understood(&self) -> bool {
        let formats = [0, 1].iter().all(|at| {
            self.formats[*at] & FORMATS_NEEDED[*at] == FORMATS_NEEDED[*at] && self.formats[*at] & FORMATS_UNKNOWN[*at] == 0
        });
        formats && self.abilities & ABILITIES_NEEDED == ABILITIES_NEEDED && (1..=100).contains(&self.channels)
    }

    fn parts<'a>(&self, sections: &'a [Section]) -> [&'a [Section]; 2] {
        let mut parts = sections.split(|section| section.address == NEXT_PROCESSOR);
        let first = parts.next().unwrap_or_default();
        let second = parts.next().unwrap_or_default();
        let loaded = second.iter().position(|section| section.address == FETCHED).unwrap_or(second.len());
        [first, &second[..loaded]]
    }

    pub fn data(&self, section: &Section) -> &[u8] {
        &self.file[section.data.clone()]
    }
}
