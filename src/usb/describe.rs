// ============================================================
// usb/describe.rs
// What a device says about itself (the USB 2.0 specification, chapter 9,
// and USB 3.2's, 9.6). It answers with blocks of bytes that each begin with
// their length and kind. They come from whatever somebody plugged in, so
// every length is checked, and what doesn't add up is left out.
//
// Nothing here touches a device, so tests/usb.rs can play one.
// ============================================================

use alloc::string::String;
use alloc::vec::Vec;

/// Kinds of block, as they're asked for.
pub const DEVICE: u8 = 1;
pub const CONFIGURATION: u8 = 2;
pub const TEXT: u8 = 3;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
/// After an endpoint, with USB 3.
const MORE_ABOUT_ENDPOINT: u8 = 0x30;

pub const DEVICE_LENGTH: usize = 18;
pub const CONFIGURATION_LENGTH: usize = 9;

/// How fast, as a port's register says it.
pub const SLOW: u32 = 2;
pub const HIGH: u32 = 3;
pub const SUPER: u32 = 4;

/// What a device or one of its parts is for: class, subclass and protocol.
pub type Class = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub class: Class,
    pub vendor: u16,
    pub product: u16,
    /// Which of its texts are its maker's name and its own, 0 for none.
    pub maker: u8,
    pub name: u8,
}

fn number(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub fn device(bytes: &[u8]) -> Option<Device> {
    if bytes.len() < DEVICE_LENGTH || (bytes[0] as usize) < DEVICE_LENGTH || bytes[1] != DEVICE {
        return None;
    }
    Some(Device {
        class: [bytes[4], bytes[5], bytes[6]],
        vendor: number(bytes, 8),
        product: number(bytes, 10),
        maker: bytes[14],
        name: bytes[15],
    })
}

/// The longest packet that every device of this speed takes, to begin with.
pub fn first_packet(speed: u32) -> u32 {
    match speed {
        HIGH => 64,
        SUPER.. => 512,
        _ => 8,
    }
}

/// The longest packet it takes, from the first 8 bytes of its description.
/// None if they're no description, or if a device of its speed can't have
/// that length.
pub fn packet(bytes: &[u8], speed: u32) -> Option<u32> {
    if bytes.len() < 8 || bytes[1] != DEVICE {
        return None;
    }
    match (speed, bytes[7]) {
        // (There it's a power of two.)
        (SUPER.., 9) => Some(512),
        (HIGH, 64) => Some(64),
        (SLOW, 8) => Some(8),
        (0..SLOW, size @ (8 | 16 | 32 | 64)) => Some(size as u32),
        _ => None,
    }
}

/// How long a configuration is with all that belongs to it, from its
/// beginning.
pub fn configuration_length(bytes: &[u8]) -> Option<usize> {
    let right = bytes.len() >= CONFIGURATION_LENGTH && bytes[0] as usize >= CONFIGURATION_LENGTH && bytes[1] == CONFIGURATION;
    right.then(|| number(bytes, 2) as usize).filter(|length| *length >= CONFIGURATION_LENGTH)
}

/// What the parts of a device ("interfaces") are for, from a configuration
/// with all that belongs to it. Those cut off are left out.
pub fn parts(bytes: &[u8]) -> Vec<Class> {
    // (Other settings of the same part have a number that isn't 0.)
    blocks(bytes).filter(|b| b[1] == INTERFACE && b.len() >= 9 && b[3] == 0).map(|b| [b[5], b[6], b[7]]).collect()
}

/// The blocks of a configuration, one by one, up to where they stop making
/// sense.
fn blocks(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = &bytes[..configuration_length(bytes).unwrap_or(0).min(bytes.len())];
    core::iter::from_fn(move || {
        let length = *rest.first()? as usize;
        if length < 2 || length > rest.len() {
            return None;
        }
        let (block, after) = rest.split_at(length);
        rest = after;
        Some(block)
    })
}

/// Where a device takes or gives large amounts of data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// Its number, and 0x80 if it gives.
    pub address: u8,
    /// How long its packets are, and how many more than one it may send at
    /// a time.
    pub packet: u32,
    pub burst: u32,
}

/// The part of a device that's a disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Storage {
    /// The configuration it's in, and its number there.
    pub configuration: u8,
    pub interface: u8,
    pub gives: Endpoint,
    pub takes: Endpoint,
}

/// A disk that takes SCSI commands in the simple wrapper, which even those
/// that know a faster way do.
const DISK: Class = [0x08, 0x06, 0x50];

pub fn storage(bytes: &[u8], speed: u32) -> Option<Storage> {
    let configuration = *bytes.get(5)?;
    let mut interface = None;
    let mut endpoints: Vec<Endpoint> = Vec::new();
    for block in blocks(bytes) {
        match block[1] {
            INTERFACE if interface.is_some() => break,
            INTERFACE if block.len() >= 9 && block[3] == 0 && [block[5], block[6], block[7]] == DISK => interface = Some(block[2]),
            // (Only those for large amounts.)
            ENDPOINT if interface.is_some() && block.len() >= 7 && block[3] & 0b11 == 2 => {
                endpoints.push(Endpoint { address: block[2] & 0x8F, packet: number(block, 4) as u32 & 0x7FF, burst: 0 });
            }
            MORE_ABOUT_ENDPOINT if block.len() >= 6 => {
                if let Some(endpoint) = endpoints.last_mut() {
                    endpoint.burst = block[2].min(15) as u32;
                }
            }
            _ => {}
        }
    }
    let right = |packet: u32| match speed {
        SUPER.. => packet == 1024,
        HIGH => packet == 512,
        _ => matches!(packet, 8 | 16 | 32 | 64),
    };
    let find = |gives: bool| endpoints.iter().copied().find(|e| (e.address & 0x80 != 0) == gives && e.address & 0xF != 0 && right(e.packet));
    Some(Storage { configuration, interface: interface?, gives: find(true)?, takes: find(false)? })
}

/// Where a hub reports what has changed at its ports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    pub configuration: u8,
    pub address: u8,
    pub packet: u32,
    /// How often it wants to be asked, in its own way of saying it.
    pub interval: u8,
}

pub fn hub(bytes: &[u8]) -> Option<Watch> {
    let configuration = *bytes.get(5)?;
    let mut inside = false;
    for block in blocks(bytes) {
        match block[1] {
            INTERFACE if inside => break,
            INTERFACE => inside = block.len() >= 9 && block[3] == 0 && block[5] == 0x09,
            // (One that gives, and only now and then.)
            ENDPOINT if inside && block.len() >= 7 && block[3] & 0b11 == 3 && block[2] & 0x80 != 0 && block[2] & 0xF != 0 => {
                let packet = number(block, 4) as u32 & 0x7FF;
                return (1..=1024).contains(&packet).then_some(Watch { configuration, address: block[2] & 0x8F, packet, interval: block[6] });
            }
            _ => {}
        }
    }
    None
}

/// A part of a device that's a mouse, a keyboard or the like (see hid.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Input {
    pub configuration: u8,
    pub interface: u8,
    /// It knows the simple format too: as a keyboard, or as a mouse.
    pub simple: Option<bool>,
    /// How long its description is.
    pub description: usize,
    pub address: u8,
    pub packet: u32,
    pub interval: u8,
}

/// The most of them that are used in one device.
const MOST_INPUTS: usize = 8;

pub fn inputs(bytes: &[u8]) -> Vec<Input> {
    const ABOUT_INPUT: u8 = 0x21;
    const REPORTS: u8 = 0x22;
    let mut found: Vec<Input> = Vec::new();
    let Some(&configuration) = bytes.get(5) else { return found };
    // The one that's being read, until its endpoint has come.
    let mut open: Option<Input> = None;
    for block in blocks(bytes) {
        match block[1] {
            INTERFACE => {
                let right = block.len() >= 9 && block[3] == 0 && block[5] == 0x03;
                open = right.then(|| Input {
                    configuration,
                    interface: block[2],
                    simple: (block[6] == 1 && matches!(block[7], 1 | 2)).then_some(block[7] == 1),
                    description: 0, address: 0, packet: 0, interval: 0,
                });
            }
            ABOUT_INPUT if block.len() >= 9 && let Some(input) = &mut open => {
                if let Some(entry) = block[6..].chunks_exact(3).find(|entry| entry[0] == REPORTS) {
                    input.description = number(entry, 1) as usize;
                }
            }
            ENDPOINT if block.len() >= 7 && block[3] & 0b11 == 3 && block[2] & 0x80 != 0 && block[2] & 0xF != 0 => {
                let packet = number(block, 4) as u32 & 0x7FF;
                let new = !found.iter().any(|other| other.address == block[2] & 0x8F);
                if let Some(input) = open.take().filter(|_| (1..=1024).contains(&packet) && new && found.len() < MOST_INPUTS) {
                    found.push(Input { address: block[2] & 0x8F, packet, interval: block[6], ..input });
                }
            }
            _ => {}
        }
    }
    found
}

/// The first language it has texts in, from its text number 0.
pub fn language(bytes: &[u8]) -> Option<u16> {
    (bytes.len() >= 4 && bytes[0] >= 4 && bytes[1] == TEXT).then(|| number(bytes, 2))
}

/// A text, without anything that would do something to a terminal.
pub fn text(bytes: &[u8]) -> Option<String> {
    let [length, TEXT, ..] = *bytes else { return None };
    let bytes = bytes.get(2..(length as usize).min(bytes.len()))?;
    let units = bytes.chunks_exact(2).map(|pair| number(pair, 0));
    let shown = |c: &char| !c.is_control() && !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}');
    let text: String = char::decode_utf16(units).map(|c| c.unwrap_or('?')).filter(shown).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| String::from(text))
}

/// What it is, in words, from what it says of itself as a whole and of its
/// parts.
pub fn kind(device: Class, parts: &[Class]) -> String {
    let mut words: Vec<&str> = Vec::new();
    for class in core::iter::once(&device).chain(parts) {
        if let Some(word) = word(*class)
            && !words.contains(&word)
        {
            words.push(word);
        }
    }
    if words.is_empty() { String::from("of a kind of its own") } else { words.join(", ") }
}

fn word(class: Class) -> Option<&'static str> {
    Some(match class {
        [0x01, ..] => "sound",
        [0x02, 0x02, 0x01..=0x06] => "modem",
        // (The one with 0xFF is how Windows shares a connection.)
        [0x02, 0x06 | 0x0A | 0x0C | 0x0D | 0x0E, _] | [0x02, 0x02, 0xFF] => "network",
        [0x02, ..] => "communication",
        [0x03, 1, 1] => "keyboard",
        [0x03, 1, 2] => "mouse",
        [0x03, ..] => "input",
        [0x06, ..] => "camera or phone",
        [0x07, ..] => "printer",
        [0x08, ..] => "storage",
        [0x09, ..] => "hub",
        [0x0B, ..] => "card reader",
        [0x0E, ..] => "video",
        [0xE0, 1, 1] => "Bluetooth",
        // (How Android phones share their connection.)
        [0xE0, 1, 3] | [0xEF, 4, 1] => "network",
        [0xE0, ..] => "wireless",
        _ => return None,
    })
}
