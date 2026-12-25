// ============================================================
// usb/xhci/inputs.rs
// Mice, keyboards and the like, from the controller's side (see hid.rs for
// what they say; the USB part is in the HID specification, 1.11, chapter 7).
//
// Each has an endpoint that answers once there's something to report. A few
// transfers always wait there, so that nothing is lost while a report is
// being read. Reports are read as soon as their events are taken, also in
// the middle of something else, so the pointer moves on while a stick
// thinks.
// ============================================================

use super::devices::{device_fault, ended, Device, Fault, GET_DESCRIPTION, RESET_ENDPOINT, SHORT, TELL_IF_SHORT, TELL_WHEN_DONE};
use super::sticks::{CLEAR_FEATURE, CONFIGURE_ENDPOINT, NORMAL, SET_CONFIGURATION};
use super::*;
use crate::hid::{Decoder, Kinds, Layout};
use crate::usb::{describe, hub};
use core::sync::atomic::fence;

/// Its page has the ring in the first half, and the reports in the other.
const RING: usize = ENTRIES / 2;
const REPORTS_AT: u64 = PAGE / 2;
/// The most transfers that wait at a time.
const WAITING: usize = 8;
/// So often in a row they may fail.
const FAILURES: u32 = 5;

// Requests to a part of a device: the kind, and which.
const PART_DESCRIPTION: u32 = GET_DESCRIPTION | 0x01 | 0x22 << 24;
/// Say something only when it changes, not every now and then.
const SET_IDLE: u32 = 0x21 | 0x0A << 8;
/// Speak the simple format (0), or the one that's described (1).
const SET_PROTOCOL: u32 = 0x21 | 0x0B << 8;

pub struct Input {
    port: usize,
    slot: u32,
    address: u8,
    /// The endpoint's number for the controller.
    endpoint: u32,
    page: u64,
    ring: Ring,
    /// How long each buffer is, and which transfers wait: the address of
    /// each one's entry, and its buffer.
    length: usize,
    waiting: Vec<(u64, usize)>,
    decoder: Decoder,
    /// How a transfer failed, until that has been seen to.
    trouble: Option<u32>,
    failures: u32,
}

impl Input {
    /// Have it report into buffer `buffer`. Its bell has to be rung.
    fn wait_for_report(&mut self, buffer: usize) {
        let to = self.page + REPORTS_AT + (buffer * self.length) as u64;
        // (There's always room: no more wait than there are buffers.)
        if let Some(entry) = self.ring.add(&[Entry::new(NORMAL, to, self.length as u32, TELL_WHEN_DONE | TELL_IF_SHORT)]) {
            self.waiting.push((entry, buffer));
        }
    }

    fn buffers(&self) -> usize {
        ((PAGE - REPORTS_AT) as usize / self.length).min(WAITING)
    }
}

impl Controller<'_> {
    /// Switch on the mice and keyboards in a device. What to say about it.
    pub fn start_inputs(&mut self, device: &mut Device, parts: &[describe::Input]) -> Result<String, Fault> {
        // (Of an earlier try.)
        let old = self.forget_inputs(device.slot);
        self.buffers.spare.extend(old);
        let first = parts.first().ok_or_else(|| device_fault("it has no parts"))?;
        self.control(device, SET_CONFIGURATION | (first.configuration as u32) << 16, 0, 0)?;
        let mut inputs = Vec::new();
        let mut kinds = Kinds::default();
        for part in parts {
            let Some(layout) = self.layout(device, part)? else { continue };
            let packet = part.packet as usize;
            // A transfer ends with a report's last packet, and has to have
            // room for it.
            let length = layout.longest.next_multiple_of(packet).max(8);
            if length > (PAGE - REPORTS_AT) as usize {
                continue;
            }
            kinds = kinds.and(layout.kinds());
            let page = self.buffers.page()?;
            inputs.push((part, Input {
                port: device.port,
                slot: device.slot,
                address: part.address,
                endpoint: (part.address as u32 & 0xF) * 2 + 1,
                page,
                ring: unsafe { Ring::new(virt(page) as *mut Entry, page, RING) },
                length,
                waiting: Vec::new(),
                decoder: Decoder::new(layout),
                trouble: None,
                failures: 0,
            }));
        }
        if inputs.is_empty() {
            return Ok(String::from("nothing Velora can use"));
        }
        self.write_inputs(device, &inputs);
        // From here on the pages are the device's, and go when it goes.
        self.inputs.extend(inputs.into_iter().map(|(_, input)| input));
        self.ask_controller(Entry::new(CONFIGURE_ENDPOINT, self.buffers.input, 0, device.slot << 24))?;
        let mut bells = Vec::new();
        for input in self.inputs.iter_mut().filter(|input| input.slot == device.slot) {
            (0..input.buffers()).for_each(|buffer| input.wait_for_report(buffer));
            bells.push(input.endpoint);
        }
        for endpoint in bells {
            self.doorbells.write(device.slot as u64 * 4, endpoint);
        }
        Ok(String::from(kinds.words()))
    }

    /// What a part's reports look like: as it describes them, or the simple
    /// format if that makes no sense. None if it isn't for Velora.
    fn layout(&mut self, device: &mut Device, part: &describe::Input) -> Result<Option<Layout>, Fault> {
        let interface = part.interface as u32;
        // Many don't know this, and do it anyway.
        self.request_if_known(device, SET_IDLE, interface, 0)?;
        let length = part.description.min(PAGE as usize);
        let mut layout = None;
        for _ in 0..2 {
            if layout.is_none() && length > 0 && let Some(count) = self.request_if_known(device, PART_DESCRIPTION, interface, length)? {
                layout = Layout::read(unsafe { core::slice::from_raw_parts(virt(self.buffers.data), count) });
            }
        }
        match (layout, part.simple) {
            (Some(layout), simple) => {
                if simple.is_some() {
                    self.request_if_known(device, SET_PROTOCOL | 1 << 16, interface, 0)?;
                }
                Ok(Some(layout))
            }
            (None, Some(keyboard)) => {
                self.request_if_known(device, SET_PROTOCOL, interface, 0)?;
                Ok(Some(Layout::simple(keyboard)))
            }
            (None, None) => Ok(None),
        }
    }

    /// A request that it may refuse. How many bytes came back.
    fn request_if_known(&mut self, device: &mut Device, request: u32, about: u32, length: usize) -> Result<Option<usize>, Fault> {
        match self.control(device, request, about, length) {
            Ok(count) => Ok(Some(count)),
            Err(Fault::Device(why)) => if self.connected(device.port)? { Ok(None) } else { Err(Fault::Device(why)) },
            Err(fault) => Err(fault),
        }
    }

    /// Tell the controller about the endpoints for their reports.
    fn write_inputs(&self, device: &Device, inputs: &[(&describe::Input, Input)]) {
        const THREE_TRIES: u32 = 3 << 1;
        const REPORTS: u32 = 7 << 3;
        self.clear_input();
        let last = inputs.iter().map(|(_, input)| input.endpoint).max().unwrap_or(1);
        self.write_input(0, 1, inputs.iter().fold(1, |which, (_, input)| which | 1 << input.endpoint));
        self.write_input(1, 0, device.place[0] | last << 27);
        self.write_input(1, 1, device.place[1]);
        self.write_input(1, 2, device.place[2]);
        for (about, input) in inputs {
            let part = input.endpoint as usize + 1;
            let ring = input.ring.start();
            self.write_input(part, 0, hub::interval(device.speed, about.interval) << 16);
            self.write_input(part, 1, THREE_TRIES | REPORTS | about.packet << 16);
            self.write_input(part, 2, ring as u32);
            self.write_input(part, 3, (ring >> 32) as u32);
            self.write_input(part, 4, about.packet << 16 | about.packet);
        }
        fence(Ordering::SeqCst);
    }

    /// An event of a transfer: whether it was one of theirs. If it's a
    /// report, it's read and passed on.
    pub fn input_reported(&mut self, event: &Entry) -> bool {
        let (slot, endpoint) = (event.0[3] >> 24, event.0[3] >> 16 & 0x1F);
        let Some(input) = self.inputs.iter_mut().find(|input| (input.slot, input.endpoint) == (slot, endpoint)) else { return false };
        let code = event.code();
        if code != SUCCESS && code != SHORT {
            input.trouble = Some(code);
            return true;
        }
        let Some(at) = input.waiting.iter().position(|(entry, _)| *entry == event.address()) else { return true };
        let (_, buffer) = input.waiting.remove(at);
        input.failures = 0;
        fence(Ordering::SeqCst);
        let missing = (event.0[2] & 0xFF_FFFF) as usize;
        let from = virt(input.page + REPORTS_AT + (buffer * input.length) as u64);
        let report = unsafe { core::slice::from_raw_parts(from, input.length.saturating_sub(missing)) };
        let news = input.decoder.read(report);
        input.wait_for_report(buffer);
        self.doorbells.write(slot as u64 * 4, endpoint);
        news.report();
        true
    }

    /// See to those whose transfers failed. Whether there were any.
    pub fn see_to_inputs(&mut self) -> Result<bool, String> {
        let mut seen = false;
        while let Some(index) = self.inputs.iter().position(|input| input.trouble.is_some()) {
            seen = true;
            let input = &mut self.inputs[index];
            let code = input.trouble.take().unwrap_or(SUCCESS);
            input.failures += 1;
            // Whatever is held now may be let go unnoticed.
            input.decoder.release().report();
            let (port, slot, endpoint, address, failures) = (input.port, input.slot, input.endpoint, input.address, input.failures);
            // (Pulled out: its port will tell.)
            if !self.connected(port)? {
                continue;
            }
            if failures > FAILURES {
                crate::serial_println!("[usb]   {}: port {}: it reports nothing any more: {}", self.name, self.port_name(port), ended(code));
                continue;
            }
            // Begin again with an empty ring, after all that was waiting.
            let start = self.inputs[index].ring.start();
            self.recover(slot, endpoint, start, RESET_ENDPOINT)?;
            if let Some(mut device) = self.ports[port - 1].device.take() {
                let cleared = self.control(&mut device, CLEAR_FEATURE, address as u32, 0);
                self.ports[port - 1].device = Some(device);
                if let Err(Fault::Controller(why)) = cleared {
                    return Err(why);
                }
            }
            let input = &mut self.inputs[index];
            input.waiting.clear();
            (0..input.buffers()).for_each(|buffer| input.wait_for_report(buffer));
            self.doorbells.write(slot as u64 * 4, endpoint);
        }
        Ok(seen)
    }

    /// Forget those of the device in `slot`. Their pages, for when the
    /// controller doesn't use them any more.
    pub fn forget_inputs(&mut self, slot: u32) -> Vec<u64> {
        let gone: Vec<Input> = self.inputs.extract_if(.., |input| input.slot == slot).collect();
        gone.into_iter().map(|mut input| {
            input.decoder.release().report();
            input.page
        }).collect()
    }

    /// The controller has stopped, and knows none of them any more.
    pub fn release_inputs(&mut self) {
        core::mem::take(&mut self.inputs).iter_mut().for_each(|input| input.decoder.release().report());
    }
}
