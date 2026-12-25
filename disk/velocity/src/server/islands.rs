//! The two islands at the top. The long one says what time it is and how busy
//! this PC is; the short one has the battery, Wi-Fi, and the button to turn
//! off, with the panel that opens from it.

use super::Desktop;
use super::look;
use super::panels::{Item, MARGIN, ONCE_MORE};
use super::windows::LEFT_BUTTON;
use crate::font::{self, BODY, NOTE, TITLE};
use crate::icon::{self, Icon};
use crate::monitor::Status;
use crate::picture::{Area, Picture, mix};
use crate::style::{Palette, ROUND_BUTTON};

pub const HEIGHT: i32 = 40;
const PADDING: i32 = 16;
const GAP: i32 = 24;
const SIGN: i32 = 16;
const METER: (i32, i32) = (56, 4);
/// The power button is a square in the corner.
const BUTTON: i32 = 32;

/// The battery's picture, and the bolt beside it.
const BATTERY: (i32, i32) = (22, 12);
const BOLT: i32 = 12;

/// The panel: a row for each.
const PANEL: (i32, i32) = (200, 8);
const ROW: i32 = 32;

const ESCAPE: u32 = 1;
const ENTER: [u32; 2] = [28, 96];
const UP: u32 = 103;
const DOWN: [u32; 2] = [15, 108];

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Islands {
    pub long: Area,
    pub short: Area,
    status: Status,
    /// The pointer is on the power button, and its panel is open.
    on: bool,
    open: bool,
}

/// Something that's measured.
struct Reading {
    icon: &'static Icon,
    name: &'static str,
    /// Of a hundred, if there's an end to it.
    part: Option<u32>,
    text: String,
    /// The widest that the text gets, so that nothing jumps about.
    widest: &'static str,
}

impl Reading {
    fn width(&self) -> i32 {
        SIGN + 8 + font::width(self.name, NOTE) + 8 + self.part.map_or(0, |_| METER.0 + 8) + font::width(self.widest, BODY)
    }

    /// All that this PC tells, the most useful first.
    fn all(status: &Status) -> Vec<Reading> {
        let part = |icon, name, part: Option<u32>| part.map(|part| Reading { icon, name, part: Some(part), text: format!("{part}%"), widest: "100%" });
        let network = status.network.map(|bytes| Reading { icon: &icon::NETWORK, name: "Network", part: None, text: speed(bytes), widest: "888 KB/s" });
        [part(&icon::PROCESSOR, "Processor", status.processor), part(&icon::MEMORY, "Memory", status.memory), part(&icon::DISK, "Disk", status.disk), network].into_iter().flatten().collect()
    }
}

/// Bytes in a second, in no more than three digits.
fn speed(bytes: u64) -> String {
    let kilobytes = bytes.div_ceil(1000);
    match kilobytes {
        0..1000 => format!("{kilobytes} KB/s"),
        1000..10_000 => format!("{}.{} MB/s", kilobytes / 1000, kilobytes % 1000 / 100),
        _ => format!("{} MB/s", kilobytes / 1000),
    }
}

impl Status {
    fn battery_width(&self) -> Option<i32> {
        self.battery.map(|(percent, on)| if on { BOLT + 2 } else { 0 } + BATTERY.0 + 8 + font::width(&format!("{percent}%"), BODY))
    }

    /// How wide the short island is.
    fn short(&self) -> i32 {
        let parts = [self.wifi.map(|_| SIGN), self.battery_width()];
        let parts: i32 = parts.into_iter().flatten().map(|width| width + PADDING).sum();
        if parts == 0 { HEIGHT } else { PADDING + parts + BUTTON + (HEIGHT - BUTTON) / 2 }
    }
}

impl Islands {
    /// What's drawn on each.
    pub fn on_long(&self) -> impl PartialEq + use<> {
        let Status { clock, processor, memory, disk, network, .. } = self.status.clone();
        (self.long, clock, processor, memory, disk, network)
    }

    pub fn on_short(&self) -> impl PartialEq + use<> {
        (self.short, self.status.battery, self.status.wifi, self.on, self.open)
    }

    fn power_button(&self) -> Area {
        let gap = (HEIGHT - BUTTON) / 2;
        Area { left: self.short.right - gap - BUTTON, top: self.short.top + gap, right: self.short.right - gap, bottom: self.short.bottom - gap }
    }

    /// (Up to the corner of the screen, where the mouse stops by itself.)
    fn is_power(&self, x: i32, y: i32) -> bool {
        x >= self.power_button().left && y < self.short.bottom
    }

    pub fn has(&self, x: i32, y: i32) -> bool {
        self.long.has(x, y) || self.short.has(x, y) || self.is_power(x, y)
    }

    pub fn draw_long(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        let area = self.long;
        let line = area.top + (HEIGHT - BODY.line) / 2;
        let clock = font::shortened(&self.status.clock, TITLE, area.width() - PADDING * 2);
        font::write(to, area.left + PADDING, line, &clock, TITLE, palette.words, clip);
        // As many as there's room for.
        let mut room = area.width() - PADDING * 2 - font::width(&clock, TITLE);
        let readings: Vec<Reading> = Reading::all(&self.status).into_iter().take_while(|reading| {
            room -= GAP + reading.width();
            room >= 0
        }).collect();
        let mut left = area.right - PADDING + GAP - readings.iter().map(|reading| reading.width() + GAP).sum::<i32>();
        for reading in readings {
            let end = left + reading.width();
            icon::draw(to, Area::new(left, area.top + (HEIGHT - SIGN) / 2, SIGN, SIGN), reading.icon, palette.accent, clip);
            left += SIGN + 8;
            font::write(to, left, area.top + (HEIGHT - NOTE.line) / 2, reading.name, NOTE, palette.faint, clip);
            left += font::width(reading.name, NOTE) + 8;
            if let Some(part) = reading.part {
                let meter = Area::new(left, area.top + (HEIGHT - METER.1) / 2, METER.0, METER.1);
                look::draw_panel(to, meter, METER.1 / 2, palette.words, 50, clip);
                let full = (METER.0 * part.min(100) as i32 + 50) / 100;
                look::draw_panel(to, Area { right: meter.left + full, ..meter }, METER.1 / 2, palette.accent, 255, clip);
                left = meter.right + 8;
            }
            font::write(to, left, line, &reading.text, BODY, palette.words, clip);
            left = end + GAP;
        }
    }

    pub fn draw_short(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        let area = self.short;
        let mut left = area.left + PADDING;
        if let Some(joined) = self.status.wifi {
            let sign = Area::new(left, area.top + (HEIGHT - SIGN) / 2, SIGN, SIGN);
            icon::draw(to, sign, if joined { &icon::WIFI } else { &icon::NO_WIFI }, if joined { palette.words } else { palette.faint }, clip);
            left += SIGN + PADDING;
        }
        if let Some((percent, on)) = self.status.battery {
            if on {
                icon::draw(to, Area::new(left, area.top + (HEIGHT - BOLT) / 2, BOLT, BOLT), &icon::BOLT, palette.accent, clip);
                left += BOLT + 2;
            }
            draw_battery(to, left, area.top + (HEIGHT - BATTERY.1) / 2, percent, palette, clip);
            font::write(to, left + BATTERY.0 + 8, area.top + (HEIGHT - BODY.line) / 2, &format!("{percent}%"), BODY, palette.words, clip);
        }
        let button = self.power_button();
        if self.open || self.on {
            look::draw_panel(to, button, ROUND_BUTTON, if self.open { palette.soft } else { mix(palette.sunk, palette.words, 16) }, 255, clip);
        }
        icon::draw(to, button.grown(-7), &icon::POWER, palette.words, clip);
    }
}

fn draw_battery(to: &mut Picture, x: i32, y: i32, percent: u32, palette: &Palette, clip: Area) {
    let body = Area::new(x, y, BATTERY.0 - 3, BATTERY.1);
    look::draw_panel(to, body, 3, palette.words, 255, clip);
    look::draw_panel(to, body.grown(-1), 2, palette.ground, 255, clip);
    look::draw_panel(to, Area::new(body.right + 1, y + 4, 2, 4), 0, palette.words, 255, clip);
    let inside = body.grown(-2);
    let full = (inside.width() * percent.min(100) as i32 + 99) / 100;
    let colour = if percent <= 15 { palette.danger } else { palette.words };
    look::draw_panel(to, Area { right: inside.left + full, ..inside }, 1, colour, 255, clip);
}

/// The panel for turning off, while it's open.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Power {
    /// The row that's picked, and that it's to be chosen once more, to be
    /// sure.
    picked: Option<usize>,
    sure: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SeenPower {
    pub area: Area,
    rows: Vec<Item>,
    power: Power,
}

impl SeenPower {
    fn row(&self, index: usize) -> Area {
        Area::new(self.area.left + PANEL.1, self.area.top + PANEL.1 + index as i32 * ROW, self.area.width() - PANEL.1 * 2, ROW)
    }

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.rows.len()).find(|&index| self.row(index).has(x, y))
    }

    pub fn draw(&self, to: &mut Picture, palette: &Palette, clip: Area) {
        for (index, item) in self.rows.iter().enumerate() {
            let row = self.row(index);
            let picked = self.power.picked == Some(index);
            let sure = picked && self.power.sure;
            if picked {
                look::draw_panel(to, row, ROUND_BUTTON, if sure { palette.danger } else { palette.soft }, 255, clip);
            }
            let colour = if sure { palette.ground } else { palette.words };
            let sign = Area::new(row.left + 12, row.top + (ROW - SIGN) / 2, SIGN, SIGN);
            if let Some(icon) = icon::named(&item.sign.icon) {
                icon::draw(to, sign, icon, colour, clip);
            }
            font::write(to, sign.right + 12, row.top + (ROW - BODY.line) / 2, if sure { ONCE_MORE } else { &item.name }, BODY, colour, clip);
        }
    }
}

impl Desktop {
    pub(super) fn islands(&self) -> Islands {
        let short = self.status.short();
        let right = self.width - MARGIN;
        let mut islands = Islands {
            long: Area::new(MARGIN, MARGIN, right - short - MARGIN * 2, HEIGHT),
            short: Area::new(right - short, MARGIN, short, HEIGHT),
            status: self.status.clone(),
            on: false,
            open: self.power.is_some(),
        };
        islands.on = self.grab == super::windows::Grab::None && islands.is_power(self.pointer.0, self.pointer.1);
        islands
    }

    pub(super) fn seen_power(&self) -> Option<SeenPower> {
        let power = self.power?;
        let rows: Vec<Item> = Item::finals().collect();
        let height = PANEL.1 * 2 + rows.len() as i32 * ROW;
        Some(SeenPower { area: Area::new(self.width - MARGIN - PANEL.0, MARGIN + HEIGHT + MARGIN, PANEL.0, height), rows, power })
    }

    pub(super) fn point_at_power(&mut self) {
        let Some(index) = self.seen_power().and_then(|seen| seen.at(self.pointer.0, self.pointer.1)) else { return };
        self.pick_power(index);
    }

    fn pick_power(&mut self, index: usize) {
        if let Some(power) = &mut self.power
            && power.picked != Some(index)
        {
            *power = Power { picked: Some(index), sure: false };
        }
    }

    fn choose_power(&mut self) {
        let Some(power) = &mut self.power else { return };
        let Some(item) = power.picked.and_then(|index| Item::finals().nth(index)) else { return };
        if !std::mem::replace(&mut power.sure, true) {
            return;
        }
        self.wishes.push(item.wish);
        self.close_panels();
    }

    pub(super) fn press_power(&mut self, code: u32) -> bool {
        let (x, y) = self.pointer;
        let Some(seen) = self.seen_power().filter(|seen| seen.area.has(x, y)) else { return false };
        if code == LEFT_BUTTON && seen.at(x, y).is_some() {
            self.point_at_power();
            self.choose_power();
        }
        true
    }

    pub(super) fn press_islands(&mut self, code: u32) -> bool {
        let (x, y) = self.pointer;
        let Some(islands) = self.seen.islands.as_ref().filter(|islands| islands.has(x, y)) else { return false };
        let opens = islands.is_power(x, y) && code == LEFT_BUTTON && self.power.is_none();
        self.close_panels();
        if opens {
            self.power = Some(Power::default());
        }
        true
    }

    pub(super) fn key_for_power(&mut self, code: u32) {
        let Some(power) = self.power else { return };
        let count = Item::finals().count();
        match code {
            ESCAPE => self.close_panels(),
            UP => self.pick_power(power.picked.map_or(count - 1, |index| (index + count - 1) % count)),
            code if DOWN.contains(&code) => self.pick_power(power.picked.map_or(0, |index| (index + 1) % count)),
            code if ENTER.contains(&code) => self.choose_power(),
            _ => {}
        }
    }
}

#[test]
fn speeds() {
    let all = [0, 1, 999_000, 999_001, 1_250_000, 9_999_000, 10_000_000, 123_456_789].map(speed);
    assert_eq!(all, ["0 KB/s", "1 KB/s", "999 KB/s", "1.0 MB/s", "1.2 MB/s", "9.9 MB/s", "10 MB/s", "123 MB/s"]);
}
