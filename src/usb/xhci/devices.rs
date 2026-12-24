// ============================================================
// usb/xhci/devices.rs
// What's plugged into a controller's ports (the xHCI specification, 4.3,
// 4.6 and 4.11.2.2). For each, in order:
//
//   1. Reset it, so that it listens. (USB 3 does that by itself.)
//   2. Have the controller make room for it (a "slot") and give it an
//      address.
//   3. Ask what it is, by its control endpoint, which all devices have.
//
// Nothing is switched on in it yet: that's for the drivers.
//
// A device that doesn't do its part is tried again, and then left alone. It
// doesn't cost the controller, and with that the other devices, anything.
// ============================================================

use super::*;
use crate::usb::describe;
use core::sync::atomic::fence;

// Kinds of entry: commands, and the steps of a control transfer.
const ENABLE_SLOT: u32 = 9;
const DISABLE_SLOT: u32 = 10;
const ADDRESS_DEVICE: u32 = 11;
const EVALUATE_CONTEXT: u32 = 13;
const RESET_ENDPOINT: u32 = 14;
const STOP_ENDPOINT: u32 = 15;
const SET_DEQUEUE: u32 = 16;
const SETUP: u32 = 2;
const DATA: u32 = 3;
const STATUS: u32 = 4;
const TRANSFER_DONE: u32 = 32;

const TELL_IF_SHORT: u32 = 1 << 2;
const TELL_WHEN_DONE: u32 = 1 << 5;
/// The entry has the data itself, not its address.
const IMMEDIATE: u32 = 1 << 6;
const TO_US: u32 = 1 << 16;
const SETUP_THEN_TO_US: u32 = 3 << 16;

// How a transfer ended.
const NOT_ANSWERED: u32 = 4;
const REFUSED: u32 = 6;
const SHORT: u32 = 13;

/// The control endpoint's number for the controller.
const CONTROL: u32 = 1;
/// Asking a device for a block about itself.
const GET_DESCRIPTION: u32 = 0x80 | 6 << 8;

const TRIES: u32 = 3;
const RESET_TIME: u64 = 1000 * MILLISECOND;
/// It has half a second for each part of an answer.
const ANSWER_TIME: u64 = 1000 * MILLISECOND;
/// What it may take to get over a reset, and to take its address, in
/// milliseconds: more than the 10 and 2 of the specification.
const AFTER_RESET: u64 = 50;
const AFTER_ADDRESS: u64 = 10;

/// A device with an address.
pub struct Device {
    slot: u32,
    port: usize,
    speed: u32,
    /// What the controller keeps about it, and the ring to its control
    /// endpoint: a page each.
    context: u64,
    ring: u64,
    control: Ring,
}

/// Whose fault it was.
enum Fault {
    Controller(String),
    Device(String),
}

/// (What `command` and `listen` report.)
impl From<String> for Fault {
    fn from(why: String) -> Fault {
        Fault::Controller(why)
    }
}

fn device_fault(why: &str) -> Fault {
    Fault::Device(String::from(why))
}

fn ended(code: u32) -> String {
    match code {
        NOT_ANSWERED => String::from("it doesn't answer"),
        REFUSED => String::from("it refuses to answer"),
        code => format!("asking it failed, with code {code}"),
    }
}

impl Controller<'_> {
    /// Something has been plugged into port `number`: find out what.
    pub fn greet(&mut self, number: usize) -> Result<(), String> {
        let mut last = String::new();
        for attempt in 0..TRIES {
            match self.set_up(number, attempt > 0) {
                Ok(()) => return Ok(()),
                Err(Fault::Controller(why)) => return Err(why),
                Err(Fault::Device(why)) => last = why,
            }
            if self.run.read(port_register(number)) & ports::CONNECTED == 0 {
                return Ok(()); // pulled out again, which the port will tell
            }
        }
        crate::serial_println!("[usb]   {}: port {} (USB {}): something that can't be used: {}", self.name, number, self.ports[number - 1].usb, last);
        Ok(())
    }

    fn set_up(&mut self, number: usize, again: bool) -> Result<(), Fault> {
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
        let mut device = Device { slot, port: number, speed, context, ring, control };
        match self.introduce(&mut device) {
            Ok(text) => {
                crate::serial_println!("[usb]   {}: port {} (USB {}): {}", self.name, number, self.ports[number - 1].usb, text);
                crate::usb::add_to_list(self.index, slot, text);
                self.ports[number - 1].device = Some(device);
                Ok(())
            }
            Err(Fault::Device(why)) => {
                self.forget(device)?;
                Err(Fault::Device(why))
            }
            Err(fault) => Err(fault),
        }
    }

    /// Reset what's in a port, if it needs it, and give its speed.
    fn reset_port(&mut self, number: usize, again: bool) -> Result<u32, Fault> {
        let (at, usb) = (port_register(number), self.ports[number - 1].usb);
        let state = self.run.read(at);
        if usb == 2 || again || state & ports::ENABLED == 0 {
            self.run.write(at, ports::with(state, if usb == 3 { ports::RESET_ALL } else { ports::RESET }));
            let until = uptime_nanos() + RESET_TIME;
            loop {
                pause(10);
                self.listen(|_| {})?;
                let state = self.run.read(at);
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
            // That was the reset, not somebody plugging in another one.
            self.ports[number - 1].replaced = false;
        }
        let state = self.run.read(at);
        if state & ports::CONNECTED == 0 || state & ports::ENABLED == 0 {
            return Err(device_fault("it's gone again"));
        }
        match ports::speed(state) {
            0 => Err(device_fault("its speed isn't known")),
            speed => Ok(speed),
        }
    }

    /// Give it an address, and have it say what it is.
    fn introduce(&mut self, device: &mut Device) -> Result<String, Fault> {
        let first = describe::first_packet(device.speed);
        self.write_input(device, first, true);
        unsafe { (virt(self.buffers.devices) as *mut u64).add(device.slot as usize).write_volatile(device.context) };
        self.ask_controller(Entry::new(ADDRESS_DEVICE, self.buffers.input, 0, device.slot << 24))?;
        pause(AFTER_ADDRESS);

        // How long its packets may be is in the first 8 bytes, which fit in
        // one of any length.
        let begin = self.ask(device, describe::DEVICE, 0, 0, 8)?;
        let packet = describe::packet(&begin, device.speed).ok_or_else(|| device_fault("what it says of itself makes no sense"))?;
        if packet != first {
            self.write_input(device, packet, false);
            self.ask_controller(Entry::new(EVALUATE_CONTEXT, self.buffers.input, 0, device.slot << 24))?;
        }
        let about = self.ask(device, describe::DEVICE, 0, 0, describe::DEVICE_LENGTH)?;
        let about = describe::device(&about).ok_or_else(|| device_fault("what it says of itself makes no sense"))?;

        let begin = self.ask(device, describe::CONFIGURATION, 0, 0, describe::CONFIGURATION_LENGTH)?;
        let length = describe::configuration_length(&begin).ok_or_else(|| device_fault("what it says of its parts makes no sense"))?;
        let parts = describe::parts(&self.ask(device, describe::CONFIGURATION, 0, 0, length.min(PAGE as usize))?);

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
        Ok(text)
    }

    /// What the controller is to know about the device: all, or only how
    /// long its packets are.
    fn write_input(&self, device: &Device, packet: u32, all: bool) {
        let input = virt(self.buffers.input) as *mut u32;
        unsafe { core::ptr::write_bytes(input as *mut u8, 0, PAGE as usize) };
        // First which parts follow, then the device, then its endpoints.
        let write = |part: usize, word: usize, value: u32| unsafe {
            input.add(part * self.context_size / 4 + word).write_volatile(value);
        };
        write(0, 1, if all { 0b11 } else { 0b10 });
        if all {
            const ONE_ENDPOINT: u32 = 1 << 27;
            write(1, 0, ONE_ENDPOINT | device.speed << 20);
            write(1, 1, (device.port as u32) << 16);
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

    /// A command about a device, whose fault it is if it fails.
    fn ask_controller(&mut self, command: Entry) -> Result<(), Fault> {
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
            Err(Fault::Device(_)) if self.run.read(port_register(device.port)) & ports::CONNECTED != 0 => Ok(None),
            Err(fault) => Err(fault),
        }
    }

    /// Ask a device for a block about itself: at most `length` bytes, which
    /// is at most a page. It may answer with fewer.
    fn ask(&mut self, device: &mut Device, kind: u8, number: u8, language: u16, length: usize) -> Result<Vec<u8>, Fault> {
        let data = self.buffers.data;
        let setup = [GET_DESCRIPTION | (number as u32) << 16 | (kind as u32) << 24, language as u32 | (length as u32) << 16];
        let entries = [
            Entry::new(SETUP, setup[0] as u64 | (setup[1] as u64) << 32, 8, IMMEDIATE | SETUP_THEN_TO_US),
            Entry::new(DATA, data, length as u32, TO_US | TELL_IF_SHORT),
            Entry::new(STATUS, 0, 0, TELL_WHEN_DONE),
        ];
        let last = device.control.add(&entries).ok_or_else(|| device_fault("the question doesn't fit"))?;
        self.doorbells.write(device.slot as u64 * 4, CONTROL);

        let give_up = uptime_nanos() + ANSWER_TIME;
        let (mut missing, mut end) = (0, None);
        loop {
            let look = Wait::new(&[channel(self.index)], Some(uptime_nanos() + LOOK));
            self.listen(|event| {
                let from = event.0[3];
                if event.kind() != TRANSFER_DONE || from >> 24 != device.slot || from >> 16 & 0x1F != CONTROL {
                    return;
                }
                match event.code() {
                    SHORT if event.address() != last => missing = (event.0[2] & 0xFF_FFFF) as usize,
                    SUCCESS | SHORT if event.address() == last => end = Some(SUCCESS),
                    SUCCESS => {}
                    code => end = Some(code),
                }
            })?;
            match end {
                Some(SUCCESS) => break,
                Some(code) => {
                    self.recover(device, RESET_ENDPOINT)?;
                    return Err(Fault::Device(ended(code)));
                }
                None if self.run.read(port_register(device.port)) & ports::CONNECTED == 0 => return Err(device_fault("it's gone again")),
                None if uptime_nanos() >= give_up => {
                    self.recover(device, STOP_ENDPOINT)?;
                    return Err(Fault::Device(ended(NOT_ANSWERED)));
                }
                None => look.sleep(),
            }
        }
        fence(Ordering::SeqCst);
        let length = length.saturating_sub(missing);
        Ok(unsafe { core::slice::from_raw_parts(virt(data), length) }.to_vec())
    }

    /// After a transfer that failed: go on behind it. If that fails too, so
    /// will the next transfer, and nothing is lost by trying.
    fn recover(&mut self, device: &Device, how: u32) -> Result<(), String> {
        let endpoint = device.slot << 24 | CONTROL << 16;
        self.command(Entry::new(how, 0, 0, endpoint))?;
        self.command(Entry::new(SET_DEQUEUE, device.control.start(), 0, endpoint))?;
        Ok(())
    }

    /// It has been pulled out, or can't be used.
    pub fn forget(&mut self, device: Device) -> Result<(), String> {
        crate::usb::take_off_list(self.index, Some(device.slot));
        // Without that its memory may still be written to, so it's kept.
        if self.command(Entry::new(DISABLE_SLOT, 0, 0, device.slot << 24))?.code() == SUCCESS {
            unsafe { (virt(self.buffers.devices) as *mut u64).add(device.slot as usize).write_volatile(0) };
            self.buffers.spare.extend([device.context, device.ring]);
        }
        Ok(())
    }
}
