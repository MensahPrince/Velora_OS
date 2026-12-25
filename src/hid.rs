// ============================================================
// hid.rs
// Mice, keyboards, touchpads and the like that describe themselves, by USB
// or I2C ("human interface devices": the HID specification, 1.11, and its
// usage tables). Such a device hands out a description of its reports: which
// bits are what. With that, one driver does for all of them, whoever made
// them.
//
//   Layout    a description, read
//   Decoder   makes news of a device's reports: keys, movements, buttons
//   keys.rs   what's typed on such a keyboard, for the terminal and programs
//
// The descriptions and reports come from whatever somebody plugged in, so
// nothing in them is trusted. Nothing here touches a device, so tests/hid.rs
// can play one. The drivers are usb/xhci/inputs.rs and i2c/touch.rs.
// ============================================================

pub mod keys;

use crate::input::{self, Change, Device, EV_ABS, EV_KEY, EV_REL};
use alloc::vec::Vec;

/// What something in a report is: a page of the usage tables, and a number
/// in it.
pub type Usage = u32;

const fn usage(page: u32, number: u32) -> Usage {
    page << 16 | number
}

const POINTER: Usage = usage(1, 0x01);
const MOUSE: Usage = usage(1, 0x02);
const KEYBOARD: Usage = usage(1, 0x06);
const KEYPAD: Usage = usage(1, 0x07);
const X: Usage = usage(1, 0x30);
const Y: Usage = usage(1, 0x31);
const WHEEL: Usage = usage(1, 0x38);
const SIDEWAYS: Usage = usage(0xC, 0x238);
const PEN: Usage = usage(0xD, 0x02);
/// A touchpad's own reports of its fingers, which it sends only if it's asked
/// to. If not, it's a mouse.
const TOUCHPAD: Usage = usage(0xD, 0x05);
const SCREEN: Usage = usage(0xD, 0x04);
/// A pen or finger touches it.
const TIP: Usage = usage(0xD, 0x42);
const KEYS_PAGE: u32 = 7;
const BUTTONS_PAGE: u32 = 9;
const MEDIA_PAGE: u32 = 0xC;
/// Power, sleep and wake up.
const SYSTEM_KEYS: core::ops::RangeInclusive<Usage> = usage(1, 0x81)..=usage(1, 0x83);

/// The longest report that's believed, in bytes, and the most things in all
/// of a device's reports.
pub const LONGEST: usize = 1024;
const MOST_ELEMENTS: usize = 4096;
const MOST_FIELDS: usize = 256;
const MOST_HELD: usize = 64;
/// How far the range of an absolute position goes, whatever the device's.
pub const FARTHEST: i32 = 32767;

/// Some bits of a report: `count` elements of `size` bits each.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Field {
    report: u8,
    /// From the report's first bit after its number.
    bit: usize,
    size: usize,
    count: usize,
    min: i32,
    max: i32,
    /// Each element is one thing. If not, each says which of the things is on.
    variable: bool,
    relative: bool,
    /// What the elements are, as ranges, in their order.
    usages: Vec<(Usage, Usage)>,
    /// What the part of the device is that it belongs to.
    application: Usage,
}

impl Field {
    /// What number `index` of its usages is. With too few of them the last
    /// counts for the rest.
    fn usage(&self, index: usize, last_for_rest: bool) -> Option<Usage> {
        let mut left = index;
        for &(first, last) in &self.usages {
            let count = (last - first) as usize + 1;
            if left < count {
                return Some(first + left as u32);
            }
            left -= count;
        }
        self.usages.last().filter(|_| last_for_rest).map(|&(_, last)| last)
    }

    fn has(&self, usage: Usage) -> bool {
        self.usages.iter().any(|&(first, last)| (first..=last).contains(&usage))
    }

    /// Whether positions in it are places on a screen, not movements.
    fn is_place(&self) -> bool {
        !self.relative && matches!(self.application, POINTER | MOUSE | PEN | SCREEN)
    }

    /// Element `index` in a report, if the report goes that far.
    fn value(&self, report: &[u8], index: usize) -> Option<i32> {
        let start = self.bit + index * self.size;
        let mut value = 0u64;
        for (i, at) in (start / 8..(start + self.size).div_ceil(8)).enumerate() {
            value |= (*report.get(at)? as u64) << (8 * i);
        }
        let value = (value >> (start % 8)) & ((1u64 << self.size) - 1);
        // The top bit is a sign if there can be negative ones.
        let unused = 64 - self.size;
        Some(if self.min < 0 { ((value << unused) as i64 >> unused) as i32 } else { value as i32 })
    }
}

/// What a device's reports look like.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Each report begins with a byte that says which one it is.
    numbered: bool,
    fields: Vec<Field>,
    /// How long the longest is, in bytes, with that number.
    pub longest: usize,
}

/// What stays in force from one item of a description to the next.
#[derive(Clone, Copy, Default)]
struct Globals {
    page: u32,
    min: i32,
    /// As it was written, and whether that has a sign is known by `min`.
    max: (u32, usize),
    size: usize,
    count: usize,
    report: u8,
}

/// A number of `size` bytes with a sign.
fn signed(value: u32, size: usize) -> i32 {
    match size {
        1 => value as u8 as i8 as i32,
        2 => value as u16 as i16 as i32,
        _ => value as i32,
    }
}

impl Layout {
    /// Read a description. None if there's nothing in it that Velora can use.
    pub fn read(description: &[u8]) -> Option<Layout> {
        const LONG: u8 = 0xFE;
        let mut layout = Layout::default();
        let mut globals = Globals::default();
        let mut kept: Vec<Globals> = Vec::new();
        let mut usages: Vec<(Usage, Usage)> = Vec::new();
        let mut from: Option<(u32, usize)> = None;
        let mut collections: Vec<Usage> = Vec::new();
        // How many bits each report has so far.
        let mut lengths: Vec<(u8, usize)> = Vec::new();
        let mut elements = 0;
        let mut rest = description;
        while let Some((&prefix, after)) = rest.split_first() {
            if prefix == LONG {
                // Nobody has defined any.
                let length = *after.first()? as usize + 2;
                rest = after.get(length..)?;
                continue;
            }
            let size = [0, 1, 2, 4][prefix as usize & 3];
            // (Cut short: what came before may be enough.)
            let Some(bytes) = after.get(..size) else { break };
            rest = &after[size..];
            let value = bytes.iter().rev().fold(0u32, |value, byte| value << 8 | *byte as u32);
            // (A short one is in the page that's in force when it's used.)
            let whole = |page: u32, (value, size): (u32, usize)| if size == 4 { value } else { usage(page, value) };
            match prefix & 0xFC {
                0x04 => globals.page = value & 0xFFFF,
                0x14 => globals.min = signed(value, size),
                0x24 => globals.max = (value, size),
                0x74 => globals.size = value as usize,
                0x84 => globals.report = value as u8,
                0x94 => globals.count = value as usize,
                0xA4 if kept.len() < 16 => kept.push(globals),
                0xB4 => globals = kept.pop().unwrap_or(globals),
                0x08 if usages.len() < MOST_FIELDS => usages.push((whole(globals.page, (value, size)), whole(globals.page, (value, size)))),
                0x18 => from = Some((value, size)),
                0x28 => {
                    if let Some(first) = from.take() {
                        let (first, last) = (whole(globals.page, first), whole(globals.page, (value, size)));
                        if first <= last && usages.len() < MOST_FIELDS {
                            usages.push((first, last));
                        }
                    }
                }
                0xA0 => {
                    if collections.len() >= 64 {
                        return None;
                    }
                    // An application counts for all that's inside it.
                    const APPLICATION: u32 = 1;
                    let outer = collections.last().copied().unwrap_or(0);
                    collections.push(if value == APPLICATION { usages.first().map_or(0, |&(first, _)| first) } else { outer });
                }
                0xC0 => {
                    collections.pop();
                }
                0x80 => {
                    const CONSTANT: u32 = 1 << 0;
                    const VARIABLE: u32 = 1 << 1;
                    const RELATIVE: u32 = 1 << 2;
                    let index = match lengths.iter().position(|(report, _)| *report == globals.report) {
                        Some(index) => index,
                        None => {
                            lengths.push((globals.report, 0));
                            lengths.len() - 1
                        }
                    };
                    let bit = lengths[index].1;
                    let end = globals.size.checked_mul(globals.count)?.checked_add(bit)?;
                    if end > LONGEST * 8 {
                        return None;
                    }
                    lengths[index].1 = end;
                    layout.numbered |= globals.report != 0;
                    let (max, size) = globals.max;
                    let useful = value & CONSTANT == 0 && !usages.is_empty() && (1..=32).contains(&globals.size) && globals.count > 0
                        && collections.last() != Some(&TOUCHPAD);
                    if useful && layout.fields.len() < MOST_FIELDS && elements + globals.count <= MOST_ELEMENTS {
                        elements += globals.count;
                        layout.fields.push(Field {
                            report: globals.report,
                            bit,
                            size: globals.size,
                            count: globals.count,
                            min: globals.min,
                            max: if globals.min < 0 { signed(max, size) } else { max.min(i32::MAX as u32) as i32 },
                            variable: value & VARIABLE != 0,
                            relative: value & RELATIVE != 0,
                            usages: core::mem::take(&mut usages),
                            application: collections.last().copied().unwrap_or(0),
                        });
                    }
                }
                _ => {}
            }
            // These last only up to the next of the main items.
            if prefix >> 2 & 3 == 0 {
                usages.clear();
                from = None;
            }
        }
        let longest = lengths.iter().map(|(_, bits)| bits.div_ceil(8)).max()?;
        layout.longest = longest + layout.numbered as usize;
        let kinds = layout.kinds();
        (kinds != Kinds::default()).then_some(layout)
    }

    /// The simple format that a mouse or keyboard can be told to speak, for
    /// one whose description makes no sense (HID 1.11, appendix B).
    pub fn simple(keyboard: bool) -> Layout {
        let field = |bit, size, count, max, variable, usages: &[(Usage, Usage)]| Field {
            report: 0, bit, size, count, max, variable,
            min: if size == 8 && variable { -127 } else { 0 },
            relative: size == 8 && variable,
            usages: usages.to_vec(),
            application: if keyboard { KEYBOARD } else { MOUSE },
        };
        if keyboard {
            let fields = alloc::vec![
                field(0, 1, 8, 1, true, &[(usage(KEYS_PAGE, 0xE0), usage(KEYS_PAGE, 0xE7))]),
                field(16, 8, 6, 0xFF, false, &[(usage(KEYS_PAGE, 0), usage(KEYS_PAGE, 0xFF))]),
            ];
            return Layout { numbered: false, fields, longest: 8 };
        }
        let fields = alloc::vec![
            field(0, 1, 3, 1, true, &[(usage(BUTTONS_PAGE, 1), usage(BUTTONS_PAGE, 3))]),
            field(8, 8, 2, 127, true, &[(X, X), (Y, Y)]),
        ];
        Layout { numbered: false, fields, longest: 3 }
    }

    pub fn kinds(&self) -> Kinds {
        let any = |test: &dyn Fn(&Field) -> bool| self.fields.iter().any(test);
        let keys = |f: &Field| f.usages.iter().any(|&(first, last)| (first..=last.min(first + 0xFF)).any(|key| keys::code(key).is_some()));
        Kinds {
            mouse: any(&|f| f.variable && f.relative && (f.has(X) || f.has(Y))),
            keyboard: any(&|f| matches!(f.application, KEYBOARD | KEYPAD) && keys(f)),
            places: any(&|f| f.variable && f.is_place() && f.has(X)),
            // (On their own: most keyboards have those too.)
            more_keys: any(&|f| !matches!(f.application, KEYBOARD | KEYPAD) && keys(f)),
        }
    }
}

/// What a device is good for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    pub mouse: bool,
    pub keyboard: bool,
    /// It says places on the screen: a drawing tablet, a touch screen, or a
    /// virtual PC's mouse.
    pub places: bool,
    /// Keys for loudness and the like.
    pub more_keys: bool,
}

impl Kinds {
    pub fn words(self) -> &'static str {
        match self {
            Kinds { mouse: true, keyboard: true, .. } => "a mouse and a keyboard",
            Kinds { mouse: true, .. } => "a mouse",
            Kinds { keyboard: true, .. } => "a keyboard",
            Kinds { places: true, .. } => "a tablet or touch screen",
            Kinds { more_keys: true, .. } => "some keys",
            _ => "nothing Velora can use",
        }
    }

    pub fn and(self, other: Kinds) -> Kinds {
        Kinds {
            mouse: self.mouse | other.mouse,
            keyboard: self.keyboard | other.keyboard,
            places: self.places | other.places,
            more_keys: self.more_keys | other.more_keys,
        }
    }
}

/// What a report says has happened.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct News {
    /// Keys that went down or up.
    pub keys: Vec<(Usage, bool)>,
    pub mouse: Vec<Change>,
    pub places: Vec<Change>,
}

impl News {
    /// Pass it on, to the terminal and to the programs that listen.
    pub fn report(&self) {
        for &(key, down) in &self.keys {
            keys::typed(key, down);
        }
        Device::Mouse.report(&self.mouse);
        Device::Tablet.report(&self.places);
    }
}

/// Something that's held down: in which report, what, and whether it's on a
/// device that says places.
type Held = (u8, Usage, bool);

/// A device's layout, and what's held down on it.
pub struct Decoder {
    pub layout: Layout,
    held: Vec<Held>,
}

impl Decoder {
    pub fn new(layout: Layout) -> Decoder {
        Decoder { layout, held: Vec::new() }
    }

    /// Read a report.
    pub fn read(&mut self, report: &[u8]) -> News {
        let mut news = News::default();
        let (number, report) = match (self.layout.numbered, report.split_first()) {
            (_, None) => return news,
            (true, Some((number, rest))) => (*number, rest),
            (false, _) => (0, report),
        };
        let fields = || self.layout.fields.iter().filter(|field| field.report == number);
        if fields().next().is_none() {
            return news;
        }
        let places = fields().any(|field| field.is_place() && field.has(X));
        let mut now: Vec<Held> = Vec::new();
        let mut hold = |usage: Usage| {
            // (0 is no key at all.)
            let known = matches!(usage >> 16, KEYS_PAGE | BUTTONS_PAGE | MEDIA_PAGE) && usage & 0xFFFF != 0;
            let held = (number, usage, places);
            if (known || usage == TIP || SYSTEM_KEYS.contains(&usage)) && now.len() < MOST_HELD && !now.contains(&held) {
                now.push(held);
            }
        };
        let (mut x, mut y, mut wheel, mut sideways) = (0i32, 0i32, 0i32, 0i32);
        let mut place = [None; 2];
        for field in fields() {
            for index in 0..field.count {
                let Some(value) = field.value(report, index) else { break };
                if !field.variable {
                    // Which one is on, or a number that's none of them.
                    if value < field.min || value > field.max {
                        continue;
                    }
                    let Some(usage) = field.usage(value.abs_diff(field.min) as usize, false) else { continue };
                    // Too many keys at once for it to tell which: as before.
                    if usage == usage_of_too_many() {
                        return News::default();
                    }
                    hold(usage);
                    continue;
                }
                let Some(usage) = field.usage(index, true) else { continue };
                match usage {
                    X | Y if field.relative => {
                        let sum = if usage == X { &mut x } else { &mut y };
                        *sum = sum.saturating_add(value);
                    }
                    X | Y if field.is_place() => {
                        // (The first finger's, if there are more.)
                        let place = &mut place[(usage == Y) as usize];
                        if place.is_none() && (field.min..=field.max).contains(&value) && field.max > field.min {
                            let (from_start, range) = (value.abs_diff(field.min) as u64, field.max.abs_diff(field.min) as u64);
                            *place = Some((from_start * FARTHEST as u64 / range) as i32);
                        }
                    }
                    WHEEL if field.relative => wheel = wheel.saturating_add(value),
                    SIDEWAYS if field.relative => sideways = sideways.saturating_add(value),
                    _ if value != 0 && field.size == 1 => hold(usage),
                    _ => {}
                }
            }
        }
        self.change(number, now, &mut news);
        let limit = |value: i32| value.clamp(-0x7FFF, 0x7FFF);
        // (Away from the hand is more, here as on Linux.)
        for (code, value) in [
            (input::REL_X, limit(x)),
            (input::REL_Y, limit(y)),
        ] {
            if value != 0 {
                news.mouse.push((EV_REL, code, value));
            }
        }
        let wheels = if places { &mut news.places } else { &mut news.mouse };
        for (code, fine, value) in [
            (input::REL_WHEEL, input::REL_WHEEL_HI_RES, limit(wheel)),
            (input::REL_HWHEEL, input::REL_HWHEEL_HI_RES, limit(sideways)),
        ] {
            if value != 0 {
                wheels.extend([(EV_REL, code, value), (EV_REL, fine, value * 120)]);
            }
        }
        // Before the buttons, which are pressed there.
        if let [Some(x), Some(y)] = place {
            news.places.splice(0..0, [(EV_ABS, input::ABS_X, x), (EV_ABS, input::ABS_Y, y)]);
        }
        news
    }

    /// In report `number`, these are down now, and nothing else is.
    fn change(&mut self, number: u8, now: Vec<Held>, news: &mut News) {
        let mut tell = |&(_, usage, places): &Held, down: bool| match (usage >> 16, usage) {
            (BUTTONS_PAGE, _) | (_, TIP) => {
                let button = if usage == TIP { 0 } else { (usage & 0xFFFF).wrapping_sub(1) };
                if let Some(code) = input::BUTTONS.get(button as usize) {
                    let changes = if places { &mut news.places } else { &mut news.mouse };
                    changes.push((EV_KEY, *code, down as i32));
                }
            }
            (KEYS_PAGE | MEDIA_PAGE, _) => news.keys.push((usage, down)),
            _ if SYSTEM_KEYS.contains(&usage) => news.keys.push((usage, down)),
            _ => {}
        };
        // What went up first: Shift must be up before the next letter.
        self.held.iter().filter(|held| held.0 == number && !now.contains(held)).for_each(|held| tell(held, false));
        now.iter().filter(|held| !self.held.contains(held)).for_each(|held| tell(held, true));
        self.held.retain(|held| held.0 != number);
        self.held.extend(now);
    }

    /// It's gone: whatever was held isn't any more.
    pub fn release(&mut self) -> News {
        let mut news = News::default();
        let mut numbers: Vec<u8> = self.held.iter().map(|held| held.0).collect();
        numbers.dedup();
        for number in numbers {
            self.change(number, Vec::new(), &mut news);
        }
        news
    }
}

/// What a keyboard says for every key when too many are down.
const fn usage_of_too_many() -> Usage {
    usage(KEYS_PAGE, 1)
}
