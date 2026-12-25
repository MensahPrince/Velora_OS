// ============================================================
// i2c/mod.rs
// Touchpads, touch screens and keyboards on a laptop's own board, where most
// since about 2015 are on an I2C bus (see touchpad.md). They speak as USB's
// do (hid.rs), by Microsoft's "HID over I2C protocol specification", 1.0.
//
//   firmware.rs   where they are, which only the firmware knows
//   bus.rs        the bus's controller
//   pins.rs       the pin that tells there's something to read
//
// One thread sees to all of them. It looks for news every few milliseconds,
// and less often while nobody touches anything.
// ============================================================

mod bus;
mod firmware;
mod pins;

use crate::hid::{Decoder, Layout};
use crate::scheduler::{self, Wait};
use crate::time::uptime_nanos;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use bus::Bus;
use firmware::{Controller, Found};
use pins::Pin;
use spin::Mutex;

const MILLISECOND: u64 = 1_000_000;
/// The firmware's programs nest deeply (aml.rs), so whoever runs them needs
/// more room than others: about 100 KiB at the depth where aml.rs gives up.
const ROOM: usize = 512 * 1024;
/// If there's such a file, they're left alone.
const LEAVE_ALONE: &str = "/etc/no-touchpad";

/// What the first thread found, for the second.
static FOUND: Mutex<Vec<Found>> = Mutex::new(Vec::new());

/// Look for them. Once, at boot, when the files are there.
pub fn init() {
    if crate::fs::read_file(LEAVE_ALONE).is_some() {
        crate::serial_println!("[touch] left alone, because there's {}", LEAVE_ALONE);
    } else {
        scheduler::spawn_with_stack(look, ROOM);
    }
}

/// The first thread: reads the firmware's tables, and ends.
fn look() -> ! {
    scheduler::set_current_name(b"firmware");
    let found = firmware::look();
    if !found.is_empty() {
        *FOUND.lock() = found;
        scheduler::spawn(run);
    }
    scheduler::exit_current_thread();
}

fn pause(microseconds: u64) {
    let until = uptime_nanos() + microseconds * 1000;
    // (The clock that wakes threads ticks every 4 ms.)
    if microseconds < 1000 {
        while uptime_nanos() < until {
            core::hint::spin_loop();
        }
    }
    while uptime_nanos() < until {
        Wait::new(&[], Some(until)).sleep();
    }
}

/// The second.
fn run() -> ! {
    scheduler::set_current_name(b"touch");
    let mut found = core::mem::take(&mut *FOUND.lock());
    // (A bus is as fast as the slowest on it.)
    found.sort_by_key(|one| one.speed);
    // Those on the same bus, together.
    let mut buses: Vec<(Controller, Bus, Vec<Device>)> = Vec::new();
    for one in found {
        let name = one.name.clone();
        if let Err(why) = start(one, &mut buses) {
            crate::serial_println!("[touch] {}: {}", name, why);
        }
    }
    buses.retain(|(_, _, devices)| !devices.is_empty());
    if buses.is_empty() {
        scheduler::exit_current_thread();
    }
    loop {
        let mut next = u64::MAX;
        for (_, bus, devices) in &mut buses {
            next = next.min(see_to(bus, devices));
        }
        Wait::new(&[], Some(next)).sleep();
    }
}

fn start(found: Found, buses: &mut Vec<(Controller, Bus, Vec<Device>)>) -> Result<(), String> {
    let at = match buses.iter().position(|(controller, ..)| *controller == found.controller) {
        Some(at) => at,
        None => {
            let bus = Bus::new(&found.controller, found.timing, found.speed).map_err(|why| format!("its bus, {}: {why}", found.controller.name))?;
            buses.push((found.controller.clone(), bus, Vec::new()));
            buses.len() - 1
        }
    };
    let (_, bus, devices) = &mut buses[at];
    // (Some only wake up from being asked.)
    let device = Device::new(bus, &found).or_else(|_| {
        pause(100_000);
        Device::new(bus, &found)
    })?;
    devices.push(device);
    Ok(())
}

/// Ask something, and wait for the answer.
fn ask(bus: &mut Bus, address: u16, send: &[u8], length: usize) -> Result<Vec<u8>, String> {
    bus.begin(address, send, length)?;
    loop {
        if let Some(result) = bus.look() {
            return result;
        }
        pause(200);
    }
}

// Commands, for its command register.
const RESET: [u8; 2] = [0x00, 0x01];
const WAKE_UP: [u8; 2] = [0x00, 0x08];

/// What a device says about itself first, in 16-bit words.
struct Description {
    layout_length: usize,
    layout: u16,
    input_length: usize,
    command: u16,
    vendor: u16,
    product: u16,
}

impl Description {
    const LENGTH: usize = 30;

    fn read(bytes: &[u8]) -> Result<Description, String> {
        const VERSION: usize = 0x0100;
        let word = |index: usize| bytes.get(index * 2..index * 2 + 2).map_or(0, |bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
        if word(0) as usize != Self::LENGTH || word(1) as usize != VERSION {
            return Err(format!("its description makes no sense ({:02x?})", &bytes[..bytes.len().min(8)]));
        }
        let about = Description {
            layout_length: word(2) as usize,
            layout: word(3),
            input_length: word(5) as usize,
            command: word(8),
            vendor: word(10),
            product: word(11),
        };
        const LONGEST: usize = 4096;
        if !(1..=LONGEST).contains(&about.layout_length) || !(3..=LONGEST).contains(&about.input_length) {
            return Err(format!("its reports can't be so long ({} and {} bytes)", about.layout_length, about.input_length));
        }
        Ok(about)
    }
}

struct Device {
    name: String,
    address: u16,
    /// How long its longest report is, with its length before it.
    length: usize,
    decoder: Decoder,
    pin: Option<Pin>,
    /// How often in a row the pin was wrong.
    wrong: u32,
    failures: u32,
    /// Its report is being read; because its pin said so.
    reading: bool,
    by_pin: bool,
    /// When to look next; when it was last asked, and last had news.
    next: u64,
    asked: u64,
    news: u64,
}

impl Device {
    fn new(bus: &mut Bus, found: &Found) -> Result<Device, String> {
        let address = found.address;
        let command = |about: &Description, what: [u8; 2]| {
            let [low, high] = about.command.to_le_bytes();
            [low, high, what[0], what[1]]
        };
        let about = Description::read(&ask(bus, address, &found.register.to_le_bytes(), Description::LENGTH)?)?;
        // The first word may only wake it.
        if ask(bus, address, &command(&about, WAKE_UP), 0).is_err() {
            pause(1000);
            ask(bus, address, &command(&about, WAKE_UP), 0)?;
        }
        pause(60_000);
        ask(bus, address, &command(&about, RESET), 0)?;
        // It answers with a report of no length, by its pin. Without one, it's
        // given the time it may take at most to be there again.
        let until = uptime_nanos() + 1000 * MILLISECOND;
        pause(20_000);
        while uptime_nanos() < until {
            if found.pin.as_ref().and_then(Pin::asks) != Some(false)
                && ask(bus, address, &[], 2).is_ok_and(|bytes| bytes == [0, 0])
            {
                break;
            }
            pause(20_000);
        }
        ask(bus, address, &command(&about, WAKE_UP), 0)?;
        pause(10_000);
        let bytes = ask(bus, address, &about.layout.to_le_bytes(), about.layout_length)?;
        let layout = Layout::read(&bytes).ok_or("it doesn't say anything that Velora understands")?;
        crate::serial_println!(
            "[touch] {} ({:04x}:{:04x}): {}{}",
            found.name, about.vendor, about.product, layout.kinds().words(),
            if found.pin.is_some() { "" } else { ", asked all the time" },
        );
        let now = uptime_nanos();
        let pin = found.pin.clone();
        Ok(Device { name: found.name.clone(), address, length: about.input_length, decoder: Decoder::new(layout), pin, wrong: 0, failures: 0, reading: false, by_pin: false, next: now, asked: now, news: now })
    }

    /// Whether to ask it for a report now.
    fn due(&mut self, now: u64) -> bool {
        if now < self.next {
            return false;
        }
        // While it's in use, as often as threads can wake; it reports about
        // a hundred times a second. The first touch may take a bit longer.
        let idle = now.saturating_sub(self.news) > 2000 * MILLISECOND;
        // A pin costs next to nothing to look at.
        match self.pin.as_ref().and_then(Pin::asks) {
            Some(asks) => {
                self.next = now + if idle { 12 } else { 4 } * MILLISECOND;
                // Once in a while it's asked all the same: the number may
                // mean another pin than is thought here.
                asks || now.saturating_sub(self.asked) > 500 * MILLISECOND
            }
            None => {
                self.next = now + if idle { 24 } else { 8 } * MILLISECOND;
                true
            }
        }
    }

    /// What it said.
    fn heard(&mut self, result: Result<Vec<u8>, String>, now: u64) {
        self.reading = false;
        match result {
            Ok(bytes) => {
                self.failures = 0;
                let length = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
                // Nothing (or it has just been reset).
                let news = (3..=bytes.len()).contains(&length);
                if news {
                    self.news = now;
                    self.decoder.read(&bytes[2..length]).report();
                }
                if self.pin.is_some() {
                    // News that the pin didn't tell of weighs more than a
                    // call for nothing, and has it asked again at once.
                    self.wrong = match (news, self.by_pin) {
                        (true, false) => {
                            self.asked = 0;
                            self.wrong + 7
                        }
                        (false, true) => self.wrong + 1,
                        _ => 0,
                    };
                    if self.wrong > 20 {
                        crate::serial_println!("[touch] {}: its pin says nothing of use, so it's asked all the time", self.name);
                        self.pin = None;
                    }
                }
            }
            Err(why) => {
                self.failures += 1;
                self.decoder.release().report();
                // Less and less often.
                self.next = now + (100 * MILLISECOND << self.failures.min(6));
                if self.failures == 3 {
                    crate::serial_println!("[touch] {}: {}", self.name, why);
                }
            }
        }
    }
}

/// Go on with what's under way on a bus, and begin what's due. When to come
/// again.
fn see_to(bus: &mut Bus, devices: &mut [Device]) -> u64 {
    let now = uptime_nanos();
    if bus.busy() {
        let Some(result) = bus.look() else { return now + MILLISECOND };
        if let Some(device) = devices.iter_mut().find(|device| device.reading) {
            device.heard(result, now);
        }
    }
    if let Some(device) = devices.iter_mut().find_map(|device| device.due(now).then_some(device)) {
        device.asked = now;
        device.by_pin = device.pin.as_ref().and_then(Pin::asks) == Some(true);
        match bus.begin(device.address, &[], device.length) {
            Ok(()) => device.reading = true,
            Err(why) => device.heard(Err(why), now),
        }
        return now + MILLISECOND;
    }
    devices.iter().map(|device| device.next).min().unwrap_or(u64::MAX)
}
