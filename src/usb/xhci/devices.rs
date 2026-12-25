// ============================================================
// usb/xhci/devices.rs
// What's plugged into a controller's ports (the xHCI specification, 4.3,
// 4.6 and 4.11.2.2). For each, in order:
//
//   1. Reset it, so that it listens. (USB 3 does that by itself.) At
//      480 Mb/s, ask it something and reset it once more: see FIRST_LOOK.
//   2. Have the controller make room for it (a "slot") and give it an
//      address.
//   3. Ask what it is, by its control endpoint, which all devices have.
//
// Then its driver switches it on, if there's one: sticks.rs,
// hubs.rs or inputs.rs.
//
// A device that doesn't do its part is tried again, and then left alone. It
// doesn't cost the controller, and with that the other devices, anything.
// ============================================================

use super::sticks::Stick;
use super::*;
use crate::usb::{describe, storage};
use core::sync::atomic::fence;

// Kinds of entry: commands, and the steps of a control transfer.
const ENABLE_SLOT: u32 = 9;
const DISABLE_SLOT: u32 = 10;
const ADDRESS_DEVICE: u32 = 11;
const EVALUATE_CONTEXT: u32 = 13;
pub const RESET_ENDPOINT: u32 = 14;
const STOP_ENDPOINT: u32 = 15;
const SET_DEQUEUE: u32 = 16;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS: u32 = 4;
pub const TRANSFER_DONE: u32 = 32;

pub const TELL_IF_SHORT: u32 = 1 << 2;
pub const TELL_WHEN_DONE: u32 = 1 << 5;
/// The entry has the data itself, not its address.
const IMMEDIATE: u32 = 1 << 6;
const TO_US: u32 = 1 << 16;
const SETUP_THEN_TO_US: u32 = 3 << 16;

// How a transfer ended. (The first isn't the controller's.)
const NOT_IN_TIME: u32 = 0;
const NOT_ANSWERED: u32 = 4;
pub const REFUSED: u32 = 6;
pub const SHORT: u32 = 13;

/// The control endpoint's number for the controller.
const CONTROL: u32 = 1;
/// Asking a device for a block about itself.
pub const GET_DESCRIPTION: u32 = 0x80 | 6 << 8;

/// How often a device is tried, and how long it's left alone after the first
/// time that failed, in milliseconds: twice as long after each other one.
/// Some take a while after they get power.
const TRIES: u32 = 5;
const BEFORE_AGAIN: u64 = 100;
/// So much is asked of a device at 480 Mb/s before it has an address, after
/// which it's reset. The specification doesn't want that, but Windows and
/// Linux do it, and there are sticks that were never tried with anything
/// else. Every other try is without.
const FIRST_LOOK: usize = 64;
/// For ADDRESS_DEVICE: get ready for it, but don't give it an address yet.
const NO_ADDRESS_YET: u32 = 1 << 9;
const RESET_TIME: u64 = 1000 * MILLISECOND;
/// It has half a second for each part of an answer.
const ANSWER_TIME: u64 = 1000 * MILLISECOND;
/// How often a hub is asked whether a device that keeps us waiting is still
/// there.
const ASK_HUB: u64 = 200 * MILLISECOND;
/// What it may take to get over a reset, and to take its address, in
/// milliseconds: more than the 10 and 2 of the specification.
const AFTER_RESET: u64 = 50;
const AFTER_ADDRESS: u64 = 10;

/// A device with an address.
pub struct Device {
    pub slot: u32,
    pub port: usize,
    pub speed: u32,
    /// Where it is and how fast, as the controller is told each time.
    pub place: [u32; 3],
    /// What the controller keeps about it, and the ring to its control
    /// endpoint: a page each.
    context: u64,
    ring: u64,
    control: Ring,
    /// If it's a stick, and switched on.
    pub stick: Option<Stick>,
}

/// The part of a device that Velora has a driver for.
enum Driver {
    Stick(describe::Storage),
    Hub(describe::Watch),
    /// Mice and keyboards: a device may be several at once.
    Inputs(Vec<describe::Input>),
}

/// Whose fault it was.
pub enum Fault {
    Controller(String),
    Device(String),
    /// A sector that can't be read. The rest may well be fine.
    Sector(storage::Trouble),
    /// What was in the device isn't there any more.
    Medium(storage::Trouble),
}

/// (What `command` and `listen` report.)
impl From<String> for Fault {
    fn from(why: String) -> Fault {
        Fault::Controller(why)
    }
}

pub fn device_fault(why: &str) -> Fault {
    Fault::Device(String::from(why))
}

pub fn ended(code: u32) -> String {
    match code {
        NOT_ANSWERED => String::from("it doesn't answer"),
        NOT_IN_TIME => String::from("it doesn't answer in time"),
        REFUSED => String::from("it refuses to answer"),
        code => format!("asking it failed, with code {code}"),
    }
}

/// Say at which step a device failed.
fn step<T>(name: &str, result: Result<T, Fault>) -> Result<T, Fault> {
    result.map_err(|fault| match fault {
        Fault::Device(why) => Fault::Device(format!("{name}: {why}")),
        fault => fault,
    })
}

impl Controller<'_> {
    /// Something has been plugged into port `number`: find out what. With
    /// `reset`, it's there already, and has to begin from the beginning.
    pub fn greet(&mut self, number: usize, reset: bool) -> Result<(), String> {
        let mut last = String::new();
        for attempt in 0..TRIES {
            if attempt > 0 {
                crate::serial_println!("[usb]   {}: port {} (USB {}): try {} failed: {}", self.name, self.port_name(number), self.ports[number - 1].usb, attempt, last);
                pause(BEFORE_AGAIN << (attempt - 1));
                self.listen(|_| {})?;
                if !self.connected(number)? {
                    return Ok(());
                }
            }
            match self.set_up(number, reset || attempt > 0, attempt % 2 == 0, attempt + 1 == TRIES) {
                Ok(()) => return Ok(()),
                Err(Fault::Controller(why)) => return Err(why),
                Err(Fault::Device(why)) => last = why,
                Err(Fault::Sector(why) | Fault::Medium(why)) => last = format!("it can't be read ({why:?})"),
            }
            if !self.connected(number)? {
                return Ok(()); // pulled out again, which the port will tell
            }
        }
        crate::serial_println!("[usb]   {}: port {} (USB {}): something that can't be used: {}", self.name, self.port_name(number), self.ports[number - 1].usb, last);
        self.switch_off(number)?;
        Ok(())
    }

    fn set_up(&mut self, number: usize, again: bool, look: bool, last: bool) -> Result<(), Fault> {
        let speed = self.reset_port(number, again)?;
        let (context, ring) = (self.buffers.page()?, self.buffers.page()?);
        let answer = self.command(Entry::new(ENABLE_SLOT, 0, 0, 0))?;
        let slot = answer.0[3] >> 24;
        if answer.code() != SUCCESS {
            self.buffers.spare.extend([context, ring]);
            return Err(Fault::Device(format!("the controller has no room for it (code {})", answer.code())));
        }
        if slot == 0 || slot > self.slots {
            return Err(Fault::Controller(format!("it gave out place {slot}")));
        }
        let control = unsafe { Ring::new(virt(ring) as *mut Entry, ring, ENTRIES) };
        let way = self.way(number, speed);
        let place = [way.route | speed << 20, (way.root as u32) << 16, way.translator.map_or(0, |(slot, port)| slot | (port as u32) << 8)];
        let mut device = Device { slot, port: number, speed, place, context, ring, control, stick: None };
        match self.introduce(&mut device, look).and_then(|(text, driver)| self.switch_on(&mut device, text, driver, last)) {
            Ok(text) => {
                crate::serial_println!("[usb]   {}: port {} (USB {}): {}", self.name, self.port_name(number), self.ports[number - 1].usb, text);
                crate::usb::add_to_list(self.index, slot, text);
                self.ports[number - 1].device = Some(device);
                Ok(())
            }
            Err(Fault::Controller(why)) => Err(Fault::Controller(why)),
            Err(fault) => {
                self.forget(device)?;
                Err(fault)
            }
        }
    }

    /// Start the driver for it, if there's one. What to say about it. If the
    /// driver can't after all the tries, it's at least known what it is.
    fn switch_on(&mut self, device: &mut Device, text: String, driver: Option<Driver>, last: bool) -> Result<String, Fault> {
        let started = match driver {
            None => return Ok(text),
            Some(Driver::Stick(parts)) => self.start_stick(device, &parts, &text),
            Some(Driver::Hub(watch)) => self.start_hub(device, &watch),
            Some(Driver::Inputs(parts)) => self.start_inputs(device, &parts),
        };
        match started {
            Ok(what) => Ok(format!("{text}: {what}")),
            Err(Fault::Controller(why)) => Err(Fault::Controller(why)),
            Err(fault) if last => {
                storage::remove(self.index, Some(device.port));
                Ok(match fault {
                    Fault::Controller(why) | Fault::Device(why) => format!("{text}: can't be used: {why}"),
                    Fault::Sector(why) | Fault::Medium(why) => format!("{text}: can't be read ({why:?})"),
                })
            }
            Err(fault) => Err(fault),
        }
    }

    /// Reset what's in a port, if it needs it, and give its speed.
    fn reset_port(&mut self, number: usize, again: bool) -> Result<u32, Fault> {
        let usb = self.ports[number - 1].usb;
        let state = self.port_state(number)?;
        if usb == 2 || again || state & ports::ENABLED == 0 {
            self.begin_reset(number)?;
            let until = uptime_nanos() + RESET_TIME;
            loop {
                pause(10);
                self.listen(|_| {})?;
                let state = self.port_state(number)?;
                if state & (ports::RESET | ports::ENABLED) == ports::ENABLED {
                    break;
                }
                // (With USB 3 the connection may be gone for a moment.)
                if usb == 2 && state & ports::CONNECTED == 0 {
                    return Err(device_fault("it's gone again"));
                }
                if uptime_nanos() >= until {
                    return Err(device_fault("it doesn't come back from its reset"));
                }
            }
            pause(AFTER_RESET);
            self.listen(|_| {})?;
            if self.ports[number - 1].hub.is_some() {
                self.hub_port_changed(number)?;
            }
            // That was the reset, not somebody plugging in another one.
            self.ports[number - 1].replaced = false;
        }
        let state = self.port_state(number)?;
        if state & ports::CONNECTED == 0 || state & ports::ENABLED == 0 {
            return Err(device_fault("it's gone again"));
        }
        match ports::speed(state) {
            0 => Err(device_fault("its speed isn't known")),
            speed => Ok(speed),
        }
    }

    /// Ask a device something before it has an address, and reset it (see
    /// FIRST_LOOK). What it says doesn't matter: it's asked again later.
    fn first_look(&mut self, device: &mut Device, packet: u32) -> Result<(), Fault> {
        self.write_device(device, packet, true);
        self.ask_controller(Entry::new(ADDRESS_DEVICE, self.buffers.input, 0, device.slot << 24 | NO_ADDRESS_YET))?;
        self.ask(device, describe::DEVICE, 0, 0, FIRST_LOOK)?;
        if self.reset_port(device.port, true)? != device.speed {
            return Err(device_fault("its speed isn't the same after a reset"));
        }
        Ok(())
    }

    /// Give it an address, and have it say what it is, and what
    /// driver it needs.
    fn introduce(&mut self, device: &mut Device, look: bool) -> Result<(String, Option<Driver>), Fault> {
        let first = describe::first_packet(device.speed);
        unsafe { (virt(self.buffers.devices) as *mut u64).add(device.slot as usize).write_volatile(device.context) };
        if look && device.speed == describe::HIGH {
            step("the first look", self.first_look(device, first))?;
        }
        // (That also has the controller go on where its ring is by now.)
        self.write_device(device, first, true);
        step("its address", self.ask_controller(Entry::new(ADDRESS_DEVICE, self.buffers.input, 0, device.slot << 24)))?;
        pause(AFTER_ADDRESS);

        // How long its packets may be is in the first 8 bytes, which fit in
        // one of any length.
        let begin = step("its first 8 bytes", self.ask(device, describe::DEVICE, 0, 0, 8))?;
        let packet = describe::packet(&begin, device.speed).ok_or_else(|| device_fault("what it says of itself makes no sense"))?;
        if packet != first {
            self.write_device(device, packet, false);
            self.ask_controller(Entry::new(EVALUATE_CONTEXT, self.buffers.input, 0, device.slot << 24))?;
        }
        let about = step("what it is", self.ask(device, describe::DEVICE, 0, 0, describe::DEVICE_LENGTH))?;
        let about = describe::device(&about).ok_or_else(|| device_fault("what it says of itself makes no sense"))?;

        let begin = step("its parts", self.ask(device, describe::CONFIGURATION, 0, 0, describe::CONFIGURATION_LENGTH))?;
        let length = describe::configuration_length(&begin).ok_or_else(|| device_fault("what it says of its parts makes no sense"))?;
        let configuration = step("its parts", self.ask(device, describe::CONFIGURATION, 0, 0, length.min(PAGE as usize)))?;
        let parts = describe::parts(&configuration);

        let (mut maker, mut name) = (None, None);
        if about.maker != 0 || about.name != 0 {
            // It may have no texts after all, which is no fault.
            let languages = self.ask_if_it_has(device, 0, 0, 255)?;
            if let Some(language) = languages.and_then(|bytes| describe::language(&bytes)) {
                maker = self.text(device, about.maker, language)?;
                name = self.text(device, about.name, language)?;
            }
        }
        let mut text = format!("ID {:04x}:{:04x} ", about.vendor, about.product);
        // (Many have their maker's name in their own too.)
        if let Some(maker) = maker.filter(|maker| !name.as_ref().is_some_and(|name| name.starts_with(maker.as_str()))) {
            text += &maker;
            text.push(' ');
        }
        if let Some(name) = name {
            text += &name;
            text.push(' ');
        }
        text += &format!("({}, {})", describe::kind(about.class, &parts), ports::speed_name(device.speed));
        let driver = match describe::storage(&configuration, device.speed) {
            Some(parts) => Some(Driver::Stick(parts)),
            None => describe::hub(&configuration).map(Driver::Hub).or_else(|| {
                let parts = describe::inputs(&configuration);
                (!parts.is_empty()).then_some(Driver::Inputs(parts))
            }),
        };
        Ok((text, driver))
    }

    /// What the controller is to know about the device: all, or only how
    /// long its packets are.
    fn write_device(&self, device: &Device, packet: u32, all: bool) {
        self.clear_input();
        let write = |part, word, value| self.write_input(part, word, value);
        write(0, 1, if all { 0b11 } else { 0b10 });
        if all {
            const ONE_ENDPOINT: u32 = 1 << 27;
            write(1, 0, ONE_ENDPOINT | device.place[0]);
            write(1, 1, device.place[1]);
            write(1, 2, device.place[2]);
        }
        const THREE_TRIES: u32 = 3 << 1;
        const IS_CONTROL: u32 = 4 << 3;
        let ring = device.control.start();
        write(2, 1, THREE_TRIES | IS_CONTROL | packet << 16);
        write(2, 2, ring as u32);
        write(2, 3, (ring >> 32) as u32);
        write(2, 4, 8); // about how long its transfers are
        fence(Ordering::SeqCst);
    }

    pub fn clear_input(&self) {
        unsafe { core::ptr::write_bytes(virt(self.buffers.input), 0, PAGE as usize) };
    }

    /// One word of what the controller is told: part 0 says which parts
    /// follow, 1 is the device, and the rest are its endpoints.
    pub fn write_input(&self, part: usize, word: usize, value: u32) {
        unsafe { (virt(self.buffers.input) as *mut u32).add(part * self.context_size / 4 + word).write_volatile(value) };
    }

    /// A command about a device, whose fault it is if it fails.
    pub fn ask_controller(&mut self, command: Entry) -> Result<(), Fault> {
        match self.command(command)?.code() {
            SUCCESS => Ok(()),
            NOT_ANSWERED => Err(Fault::Device(ended(NOT_ANSWERED))),
            code => Err(Fault::Device(format!("command {} failed, with code {}", command.kind(), code))),
        }
    }

    /// One of its texts, if it has it.
    fn text(&mut self, device: &mut Device, number: u8, language: u16) -> Result<Option<String>, Fault> {
        if number == 0 {
            return Ok(None);
        }
        if let Some(text) = self.ask_if_it_has(device, number, language, 255)?.and_then(|bytes| describe::text(&bytes)) {
            return Ok(Some(text));
        }
        // Some answer only if they're asked for the right length.
        let length = self.ask_if_it_has(device, number, language, 2)?.and_then(|bytes| bytes.first().copied()).unwrap_or(0);
        if length <= 2 {
            return Ok(None);
        }
        Ok(self.ask_if_it_has(device, number, language, length as usize)?.and_then(|bytes| describe::text(&bytes)))
    }

    fn ask_if_it_has(&mut self, device: &mut Device, number: u8, language: u16, length: usize) -> Result<Option<Vec<u8>>, Fault> {
        match self.ask(device, describe::TEXT, number, language, length) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Fault::Device(why)) => if self.connected(device.port)? { Ok(None) } else { Err(Fault::Device(why)) },
            Err(fault) => Err(fault),
        }
    }

    /// Ask a device for a block about itself: at most `length` bytes, which
    /// is at most a page. It may answer with fewer.
    fn ask(&mut self, device: &mut Device, kind: u8, number: u8, language: u16, length: usize) -> Result<Vec<u8>, Fault> {
        let request = GET_DESCRIPTION | (number as u32) << 16 | (kind as u32) << 24;
        let length = self.control(device, request, language as u32, length)?;
        Ok(unsafe { core::slice::from_raw_parts(virt(self.buffers.data), length) }.to_vec())
    }

    /// A request to a device's control endpoint: its kind, number and value,
    /// and what it's about. Up to `length` bytes come back, into the page
    /// for what devices say. How many it was.
    pub fn control(&mut self, device: &mut Device, request: u32, about: u32, length: usize) -> Result<usize, Fault> {
        let to = self.buffers.data;
        self.control_to(device, request, about, to, length)
    }

    /// The same, with what comes back going to `to`.
    pub fn control_to(&mut self, device: &mut Device, request: u32, about: u32, to: u64, length: usize) -> Result<usize, Fault> {
        let setup = request as u64 | (about as u64) << 32 | (length as u64) << 48;
        let answer = [
            Entry::new(SETUP, setup, 8, IMMEDIATE | SETUP_THEN_TO_US),
            Entry::new(DATA, to, length as u32, TO_US | TELL_IF_SHORT),
            Entry::new(STATUS, 0, 0, TELL_WHEN_DONE),
        ];
        let no_answer = [Entry::new(SETUP, setup, 8, IMMEDIATE), Entry::new(STATUS, 0, 0, TELL_WHEN_DONE | TO_US)];
        let entries = if length == 0 { &no_answer[..] } else { &answer[..] };
        let last = device.control.add(entries).ok_or_else(|| device_fault("the question doesn't fit"))?;
        self.doorbells.write(device.slot as u64 * 4, CONTROL);
        match self.finish(device.slot, device.port, CONTROL, last, ANSWER_TIME)? {
            Ok(missing) => Ok(length.saturating_sub(missing)),
            Err(code) => {
                let how = if code == NOT_IN_TIME { STOP_ENDPOINT } else { RESET_ENDPOINT };
                self.recover(device.slot, CONTROL, device.control.start(), how)?;
                Err(Fault::Device(ended(code)))
            }
        }
    }

    /// Wait until a transfer has ended: how many bytes are missing from what
    /// was asked for, or how it failed. `last` is its last entry.
    pub fn finish(&mut self, slot: u32, port: usize, endpoint: u32, last: u64, time: u64) -> Result<Result<usize, u32>, Fault> {
        let give_up = uptime_nanos() + time;
        let (mut missing, mut end) = (0, None);
        let mut ask_again = 0;
        loop {
            let look = Wait::new(&[channel(self.index)], Some(uptime_nanos() + LOOK));
            self.listen(|event| {
                let from = event.0[3];
                if event.kind() != TRANSFER_DONE || from >> 24 != slot || from >> 16 & 0x1F != endpoint {
                    return;
                }
                let code = event.code();
                if code == SHORT {
                    missing = (event.0[2] & 0xFF_FFFF) as usize;
                }
                match code {
                    SUCCESS | SHORT if event.address() == last => end = Some(SUCCESS),
                    SUCCESS | SHORT => {}
                    code => end = Some(code),
                }
            })?;
            match end {
                Some(SUCCESS) => {
                    fence(Ordering::SeqCst);
                    return Ok(Ok(missing));
                }
                Some(code) => return Ok(Err(code)),
                None if !self.root_connected(port) => return Err(device_fault("it's gone again")),
                // If it was pulled out of a hub, that has told us. (Not all
                // transfers to what isn't there fail by themselves.)
                None if uptime_nanos() >= ask_again && self.hub_has_news(port) => {
                    ask_again = uptime_nanos() + ASK_HUB;
                    if !self.connected(port)? {
                        return Err(device_fault("it's gone again"));
                    }
                }
                None if uptime_nanos() >= give_up => return Ok(Err(NOT_IN_TIME)),
                None => look.sleep(),
            }
        }
    }

    /// After a transfer that failed: have the endpoint go on at `start`. If
    /// that fails too, so will the next transfer, and nothing is lost by
    /// trying.
    pub fn recover(&mut self, slot: u32, endpoint: u32, start: u64, how: u32) -> Result<(), String> {
        let which = slot << 24 | endpoint << 16;
        self.command(Entry::new(how, 0, 0, which))?;
        self.command(Entry::new(SET_DEQUEUE, start, 0, which))?;
        Ok(())
    }

    /// It has been pulled out, or can't be used.
    pub fn forget(&mut self, device: Device) -> Result<(), String> {
        let hub = self.forget_hub(device.slot)?;
        let inputs = self.forget_inputs(device.slot);
        crate::usb::take_off_list(self.index, Some(device.slot));
        storage::remove(self.index, Some(device.port));
        // Without that its memory may still be written to, so it's kept.
        if self.command(Entry::new(DISABLE_SLOT, 0, 0, device.slot << 24))?.code() == SUCCESS {
            unsafe { (virt(self.buffers.devices) as *mut u64).add(device.slot as usize).write_volatile(0) };
            self.buffers.spare.extend([device.context, device.ring]);
            self.buffers.spare.extend(device.stick.iter().flat_map(Stick::pages));
            self.buffers.spare.extend(hub);
            self.buffers.spare.extend(inputs);
        }
        Ok(())
    }
}
