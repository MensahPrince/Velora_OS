// ============================================================
// usb/xhci/hubs.rs
// Hubs, from the controller's side (see usb/hub.rs for what they say).
//
// A hub's ports are added to the controller's own, and are looked at in the
// same way, only that a request to the hub takes the place of a register.
// The hub has an endpoint that answers once something has changed: there's
// always one transfer waiting there.
// ============================================================

use super::devices::{device_fault, Device, Fault, RESET_ENDPOINT, SHORT, TELL_IF_SHORT, TELL_WHEN_DONE};
use super::sticks::{CLEAR_FEATURE, CONFIGURE_ENDPOINT, NORMAL, SET_CONFIGURATION};
use super::*;
use crate::usb::describe::{Watch, HIGH};
use crate::usb::hub::{self, STATUS_LENGTH};
use core::sync::atomic::fence;

/// Its page has the ring in the first half, and what it reports in the other.
const RING: usize = ENTRIES / 2;
const REPORT_AT: u64 = PAGE / 2;
/// So often in a row its reports may fail.
const FAILURES: u32 = 5;
const IS_HUB: u32 = 1 << 26;

pub struct Hub {
    /// The port it's in, and its place in the controller.
    port: usize,
    slot: u32,
    /// The endpoint for its reports: its address, and its number for the
    /// controller.
    address: u8,
    endpoint: u32,
    /// How much it may report.
    length: u32,
    page: u64,
    ring: Ring,
    /// It has reported: how that transfer ended.
    news: Option<u32>,
    failures: u32,
}

/// Where a device is, as the controller has to be told.
pub struct Way {
    pub root: usize,
    pub route: u32,
    /// The fast hub that talks to it, if it's a slow one: its slot, and
    /// which of its ports.
    pub translator: Option<(u32, u8)>,
}

impl Controller<'_> {
    /// The numbers of the ports on the way to port `number`, from the
    /// controller's own on.
    fn path(&self, number: usize) -> (usize, Vec<u8>) {
        let (mut at, mut path) = (number, Vec::new());
        while let Some((parent, port)) = self.ports[at - 1].hub {
            path.push(port);
            at = parent;
        }
        path.reverse();
        (at, path)
    }

    /// As it's called in messages: 2.1 is port 1 of the hub in port 2.
    pub fn port_name(&self, number: usize) -> String {
        let (root, path) = self.path(number);
        path.iter().fold(format!("{root}"), |name, port| format!("{name}.{port}"))
    }

    /// Whether the controller's own port, by which it's reached, still has
    /// something in it. That needs no asking.
    pub fn root_connected(&self, number: usize) -> bool {
        self.run.read(port_register(self.path(number).0)) & ports::CONNECTED != 0
    }

    /// Whether one of the hubs by which it's reached has something to report
    /// that hasn't been seen to yet, or has said that something changed there.
    pub fn hub_has_news(&self, number: usize) -> bool {
        let mut at = number;
        while let Some((parent, _)) = self.ports[at - 1].hub {
            if self.ports[at - 1].changed.is_some() || self.hubs.iter().any(|hub| hub.port == parent && hub.news.is_some()) {
                return true;
            }
            at = parent;
        }
        false
    }

    pub fn way(&self, number: usize, speed: u32) -> Way {
        let (root, path) = self.path(number);
        let (mut at, mut translator) = (number, None);
        while speed < HIGH && let Some((parent, port)) = self.ports[at - 1].hub {
            if let Some(hub) = self.ports[parent - 1].device.as_ref().filter(|hub| hub.speed == HIGH) {
                translator = Some((hub.slot, port));
                break;
            }
            at = parent;
        }
        Way { root, route: hub::route(&path), translator }
    }

    /// A request to the hub in port `parent`, and its answer.
    fn ask_hub(&mut self, parent: usize, request: u32, about: u32, length: usize) -> Result<Vec<u8>, Fault> {
        let mut device = self.ports[parent - 1].device.take().ok_or_else(|| device_fault("its hub is gone"))?;
        let to = self.buffers.hub_data;
        let result = self.control_to(&mut device, request, about, to, length);
        self.ports[parent - 1].device = Some(device);
        Ok(unsafe { core::slice::from_raw_parts(virt(to), result?) }.to_vec())
    }

    fn ask_status(&mut self, parent: usize, request: u32, about: u32) -> Result<[u8; STATUS_LENGTH], Fault> {
        self.ask_hub(parent, request, about, STATUS_LENGTH)?.try_into().map_err(|_| device_fault("its hub doesn't say how it is"))
    }

    /// The state of a port, as a register of the controller has it.
    pub fn port_state(&mut self, number: usize) -> Result<u32, Fault> {
        let Some((parent, port)) = self.ports[number - 1].hub else { return Ok(self.run.read(port_register(number))) };
        let status = self.ask_status(parent, hub::PORT_STATUS, port as u32)?;
        Ok(hub::as_register(status, self.ports[number - 1].usb))
    }

    /// Whether there's something in a port.
    pub fn connected(&mut self, number: usize) -> Result<bool, String> {
        match self.port_state(number) {
            Ok(state) => Ok(state & ports::CONNECTED != 0),
            Err(Fault::Controller(why)) => Err(why),
            Err(_) => Ok(false),
        }
    }

    pub fn begin_reset(&mut self, number: usize) -> Result<(), Fault> {
        let usb = self.ports[number - 1].usb;
        if let Some((parent, port)) = self.ports[number - 1].hub {
            let how = if usb == 3 { hub::RESET_ALL } else { hub::RESET };
            self.ask_hub(parent, hub::set_port(how), port as u32, 0)?;
        } else {
            let state = self.run.read(port_register(number));
            self.run.write(port_register(number), ports::with(state, if usb == 3 { ports::RESET_ALL } else { ports::RESET }));
        }
        Ok(())
    }

    /// See what has changed at a hub's port, and clear it, so that the hub
    /// reports the next change. The port's state.
    pub fn hub_port_changed(&mut self, number: usize) -> Result<u32, Fault> {
        let Some((parent, port)) = self.ports[number - 1].hub else { return Err(device_fault("it isn't in a hub")) };
        let usb = self.ports[number - 1].usb;
        let status = self.ask_status(parent, hub::PORT_STATUS, port as u32)?;
        for change in hub::changes(status, usb) {
            self.ask_hub(parent, hub::clear_port(change), port as u32, 0)?;
        }
        let state = hub::as_register(status, usb);
        if status[2] != 0 {
            let port = &mut self.ports[number - 1];
            port.changed = Some(uptime_nanos());
            port.replaced |= state & ports::PLUGGED != 0;
        }
        Ok(state)
    }

    /// What's in a port can't be used. In a hub it might still listen at the
    /// address that the next new device has at first, so it's cut off.
    pub fn switch_off(&mut self, number: usize) -> Result<(), String> {
        let Some((parent, port)) = self.ports[number - 1].hub.filter(|_| self.ports[number - 1].usb == 2) else { return Ok(()) };
        match self.ask_hub(parent, hub::clear_port(hub::ENABLE), port as u32, 0) {
            Err(Fault::Controller(why)) => Err(why),
            _ => Ok(()),
        }
    }

    /// Switch on a hub, and add its ports. What to say about it.
    pub fn start_hub(&mut self, device: &mut Device, watch: &Watch) -> Result<String, Fault> {
        let depth = self.path(device.port).1.len();
        if depth >= hub::DEEPEST {
            return Ok(String::from("behind too many others to be used"));
        }
        let usb = self.ports[device.port - 1].usb;
        self.control(device, SET_CONFIGURATION | (watch.configuration as u32) << 16, 0, 0)?;
        let (request, length) = hub::description(usb);
        let length = self.control(device, request, 0, length)?;
        let about = hub::hub(unsafe { core::slice::from_raw_parts(virt(self.buffers.data), length) }, usb)
            .ok_or_else(|| device_fault("what it says of its ports makes no sense"))?;
        if usb == 3 {
            self.control(device, hub::set_depth(depth), 0, 0)?;
        }

        let page = self.buffers.page()?;
        let ring = unsafe { Ring::new(virt(page) as *mut Entry, page, RING) };
        let endpoint = (watch.address as u32 & 0xF) * 2 + 1;
        // From here on the page is the hub's, and goes when it goes.
        let start = ring.start();
        self.hubs.push(Hub { port: device.port, slot: device.slot, address: watch.address, endpoint, length: watch.packet, page, ring, news: None, failures: 0 });
        self.write_hub(device, &about, watch, endpoint, start);
        self.ask_controller(Entry::new(CONFIGURE_ENDPOINT, self.buffers.input, 0, device.slot << 24))?;

        for port in 1..=about.ports {
            self.control(device, hub::set_port(hub::POWER), port as u32, 0)?;
        }
        pause(about.power_time.max(100));
        for port in 1..=about.ports {
            let new = Port { usb, connected: false, changed: Some(uptime_nanos()), replaced: false, device: None, hub: Some((device.port, port)) };
            match self.ports[self.roots..].iter().position(|port| port.hub.is_none()) {
                Some(free) => self.ports[self.roots + free] = new,
                None => self.ports.push(new),
            }
        }
        let index = self.hubs.len() - 1;
        self.await_news(index)?;
        Ok(format!("{} ports", about.ports))
    }

    /// Tell the controller that it's a hub, and about its reports.
    fn write_hub(&self, device: &Device, about: &hub::Hub, watch: &Watch, endpoint: u32, ring: u64) {
        const THREE_TRIES: u32 = 3 << 1;
        const REPORTS: u32 = 7 << 3;
        self.clear_input();
        self.write_input(0, 1, 1 | 1 << endpoint);
        self.write_input(1, 0, device.place[0] | IS_HUB | endpoint << 27);
        self.write_input(1, 1, device.place[1] | (about.ports as u32) << 24);
        self.write_input(1, 2, device.place[2] | if device.speed == HIGH { about.thinks << 16 } else { 0 });
        let part = endpoint as usize + 1;
        self.write_input(part, 0, hub::interval(device.speed, watch.interval) << 16);
        self.write_input(part, 1, THREE_TRIES | REPORTS | watch.packet << 16);
        self.write_input(part, 2, ring as u32);
        self.write_input(part, 3, (ring >> 32) as u32);
        self.write_input(part, 4, watch.packet << 16 | watch.packet);
        fence(Ordering::SeqCst);
    }

    /// Have a hub report the next change.
    fn await_news(&mut self, index: usize) -> Result<(), Fault> {
        let hub = &mut self.hubs[index];
        unsafe { core::ptr::write_bytes(virt(hub.page + REPORT_AT), 0, hub.length as usize) };
        let entry = Entry::new(NORMAL, hub.page + REPORT_AT, hub.length, TELL_WHEN_DONE | TELL_IF_SHORT);
        hub.ring.add(&[entry]).ok_or_else(|| device_fault("the transfer doesn't fit"))?;
        let (slot, endpoint) = (hub.slot, hub.endpoint);
        self.doorbells.write(slot as u64 * 4, endpoint);
        Ok(())
    }

    /// An event of a transfer: whether it was a hub's report.
    pub fn hub_reported(&mut self, event: &Entry) -> bool {
        let (slot, endpoint) = (event.0[3] >> 24, event.0[3] >> 16 & 0x1F);
        let hub = self.hubs.iter_mut().find(|hub| (hub.slot, hub.endpoint) == (slot, endpoint));
        hub.map(|hub| hub.news = Some(event.code())).is_some()
    }

    /// See to the hubs that have reported something. Whether there were any.
    pub fn see_to_hubs(&mut self) -> Result<bool, String> {
        let mut seen = false;
        while let Some(index) = self.hubs.iter().position(|hub| hub.news.is_some()) {
            seen = true;
            match self.see_to_hub(index) {
                Err(Fault::Controller(why)) => return Err(why),
                Err(Fault::Device(why)) => {
                    // (Pulled out: its own port will tell.)
                    let port = self.hubs[index].port;
                    if self.connected(port)? {
                        let name = self.port_name(port);
                        crate::serial_println!("[usb]   {}: port {}: the hub reports nothing any more: {}", self.name, name, why);
                    }
                }
                _ => {}
            }
        }
        Ok(seen)
    }

    fn see_to_hub(&mut self, index: usize) -> Result<(), Fault> {
        let hub = &mut self.hubs[index];
        let code = hub.news.take().unwrap_or(SUCCESS);
        let (parent, slot, endpoint, address) = (hub.port, hub.slot, hub.endpoint, hub.address);
        if code != SUCCESS && code != SHORT {
            hub.failures += 1;
            let (failures, start) = (hub.failures, hub.ring.start());
            if failures > FAILURES || !self.connected(parent)? {
                return Err(Fault::Device(super::devices::ended(code)));
            }
            self.recover(slot, endpoint, start, RESET_ENDPOINT)?;
            self.ask_hub(parent, CLEAR_FEATURE, address as u32, 0)?;
            return self.await_news(index);
        }
        hub.failures = 0;
        fence(Ordering::SeqCst);
        let report = unsafe { core::slice::from_raw_parts(virt(hub.page + REPORT_AT), hub.length as usize) }.to_vec();
        let changed = |port: usize| report.get(port / 8).is_some_and(|byte| byte >> (port % 8) & 1 != 0);
        // One port that doesn't answer mustn't keep the hub from reporting.
        let mut result = Ok(());
        if changed(0) {
            result = self.hub_itself_changed(parent);
        }
        for number in self.roots + 1..=self.ports.len() {
            if self.ports[number - 1].hub.is_some_and(|(hub, port)| hub == parent && changed(port as usize)) {
                result = result.and(self.hub_port_changed(number).map(|_| ()));
            }
        }
        if let Err(Fault::Controller(why)) = result {
            return Err(Fault::Controller(why));
        }
        if result.is_err() {
            let hub = &mut self.hubs[index];
            hub.failures += 1;
            if !self.connected(parent)? {
                return result;
            }
            // (What wasn't cleared is reported again at once.)
            pause(100);
        }
        self.await_news(index)
    }

    /// Its power, or too much current.
    fn hub_itself_changed(&mut self, parent: usize) -> Result<(), Fault> {
        let status = self.ask_status(parent, hub::HUB_STATUS, 0)?;
        for feature in (0..2).filter(|bit| status[2] >> bit & 1 != 0) {
            self.ask_hub(parent, hub::clear_hub(feature), 0, 0)?;
        }
        Ok(())
    }

    /// If the device in `slot` is a hub: forget what's in it, and its ports.
    /// Its page, for when the controller doesn't use it any more.
    pub fn forget_hub(&mut self, slot: u32) -> Result<Option<u64>, String> {
        let Some(index) = self.hubs.iter().position(|hub| hub.slot == slot) else { return Ok(None) };
        let hub = self.hubs.remove(index);
        for number in self.roots + 1..=self.ports.len() {
            if self.ports[number - 1].hub.is_some_and(|(parent, _)| parent == hub.port) {
                let device = self.ports[number - 1].device.take();
                if let Some(device) = device {
                    crate::serial_println!("[usb]   {}: port {}: gone with its hub", self.name, self.port_name(number));
                    self.forget(device)?;
                }
                self.ports[number - 1] = Port { usb: 0, connected: false, changed: None, replaced: false, device: None, hub: None };
            }
        }
        Ok(Some(hub.page))
    }
}
