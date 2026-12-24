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

/// Which image a `KIND_CALIBRATE` is about.
const CALIBRATE_SETUP: u32 = 1;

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
        let (mut radio, mut calibrate, mut setup, mut daily) = (None, [0; 2], Vec::new(), Vec::new());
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
                KIND_CALIBRATE if length >= 12 && word(&file, start) == Some(CALIBRATE_SETUP) => {
                    calibrate = [4, 8].map(|at| word(&file, start + at).unwrap_or(0));
                }
                KIND_RADIO if length >= 4 => radio = word(&file, start),
                _ => {}
            }
            at = end.next_multiple_of(4);
        }
        let firmware = Firmware { file, version, radio: radio.ok_or("it doesn't say which radio it's for")?, calibrate, setup, daily };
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
