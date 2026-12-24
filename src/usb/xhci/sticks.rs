// ============================================================
// usb/xhci/sticks.rs
// Sticks, from the controller's side: switching one on, sending it commands
// and getting its data (see usb/storage.rs for what's in them).
//
// A stick that stops making sense is reset at its port and set up from the
// beginning, which needs nothing of what went before. If it then says that
// it's the same one, the read is tried once more, and nobody notices.
// ============================================================

use super::devices::{device_fault, ended, Device, Fault, REFUSED, RESET_ENDPOINT, TELL_IF_SHORT, TELL_WHEN_DONE};
use super::*;
use crate::disk::SECTOR_SIZE;
use crate::error::Error;
use crate::partitions;
use crate::usb::describe::{Endpoint, Storage};
use crate::usb::storage::{self, Request, Trouble, What};
use core::sync::atomic::fence;

pub const CONFIGURE_ENDPOINT: u32 = 12;
pub const NORMAL: u32 = 1;
// Requests to a device: the kind, and which.
pub const SET_CONFIGURATION: u32 = 9 << 8;
pub const CLEAR_FEATURE: u32 = 0x02 | 1 << 8;

/// A stick may think for long, when it moves things around inside.
const DATA_TIME: u64 = 20_000 * MILLISECOND;
/// How long one may take to get ready after it was plugged in.
const READY_TIME: u64 = 8000 * MILLISECOND;
/// Where the wrapper and the status go, in the page for what devices say.
const STATUS_AT: u64 = 64;
const ANSWER_AT: u64 = 128;
/// And a sector that's for the driver itself: somebody may still be copying
/// from the buffer for the others.
const SECTOR_AT: u64 = 1024;

/// One direction of its data.
struct Pipe {
    address: u8,
    /// The endpoint's number for the controller.
    number: u32,
    page: u64,
    ring: Ring,
}

pub struct Stick {
    gives: Pipe,
    takes: Pipe,
    /// The last command's number.
    tag: u32,
}

impl Stick {
    pub fn pages(&self) -> [u64; 2] {
        [self.gives.page, self.takes.page]
    }
}

/// What came of a command.
enum Outcome {
    /// So many bytes.
    Done(usize),
    /// It didn't work, and the stick knows why.
    Failed,
}

impl Controller<'_> {
    /// Switch on a stick, and see how large it is. What to say about it, in
    /// a few words.
    pub fn start_stick(&mut self, device: &mut Device, parts: &Storage, text: &str) -> Result<String, Fault> {
        let pipe = |endpoint: &Endpoint, page: u64| Pipe {
            address: endpoint.address,
            number: (endpoint.address as u32 & 0xF) * 2 + (endpoint.address >> 7) as u32,
            page,
            ring: unsafe { Ring::new(virt(page) as *mut Entry, page, ENTRIES) },
        };
        let (gives, takes) = (pipe(&parts.gives, self.buffers.page()?), pipe(&parts.takes, self.buffers.page()?));
        self.write_pipes(device, &[(&gives, &parts.gives), (&takes, &parts.takes)]);
        // From here on its pages are the device's, and go when it goes.
        let slot = device.slot;
        device.stick = Some(Stick { gives, takes, tag: 0 });
        self.ask_controller(Entry::new(CONFIGURE_ENDPOINT, self.buffers.input, 0, slot << 24))?;
        self.control(device, SET_CONFIGURATION | (parts.configuration as u32) << 16, 0, 0)?;

        let mut about = [0; storage::INQUIRY];
        if !self.get(device, &storage::WHAT_ARE_YOU, &mut about)? {
            return Err(device_fault("it doesn't say what kind of disk it is"));
        }
        if about[0] & 0x1F != 0 {
            return Ok(String::from("not a disk that Velora can read"));
        }
        let give_up = uptime_nanos() + READY_TIME;
        loop {
            let why = match self.scsi(device, &storage::ARE_YOU_READY, true, 0, 0)? {
                Outcome::Done(_) => break,
                Outcome::Failed => self.what_went_wrong(device)?,
            };
            match why {
                Trouble::Empty => return Ok(String::from("nothing in it")),
                Trouble::NotYet | Trouble::Changed if uptime_nanos() < give_up => pause(50),
                why => return Err(Fault::Device(format!("it doesn't get ready ({why:?})"))),
            }
        }
        let mut answer = [0; storage::CAPACITY];
        let mut size = if self.get(device, &storage::HOW_LARGE, &mut answer)? { storage::capacity(&answer) } else { Some((0, 0)) };
        if size.is_none() {
            let mut answer = [0; storage::LONG_CAPACITY];
            size = self.get(device, &storage::HOW_VERY_LARGE, &mut answer)?.then(|| storage::long_capacity(&answer));
        }
        let (sectors, length) = size.unwrap_or((0, 0));
        if sectors == 0 {
            return Err(device_fault("it doesn't say how large it is"));
        }
        if length as usize != SECTOR_SIZE {
            return Ok(format!("a disk with sectors of {length} bytes, which Velora can't read"));
        }

        let Some(disk) = storage::add(self.index, device.port, String::from(text), sectors) else {
            return Ok(String::from("one disk too many"));
        };
        let found = partitions::find(sectors, |at, sector| {
            let to = self.buffers.data + SECTOR_AT;
            self.sectors(device, What::Read, at, 1, to)?;
            unsafe { core::ptr::copy_nonoverlapping(virt(to), sector.as_mut_ptr(), sector.len()) };
            Ok::<(), Fault>(())
        })?;
        let size = if sectors >> 21 >= 10 { format!("{} GiB", sectors >> 21) } else { format!("{} MiB", sectors >> 11) };
        let names: Vec<String> = found.iter().map(|partition| format!("{}{}", disk.name(), partition.number)).collect();
        storage::update(disk.id, |disk| disk.partitions = found);
        Ok(format!("{size} at /dev/usb/{}{}{}", disk.name(), if names.is_empty() { "" } else { ", with " }, names.join(", ")))
    }

    /// Tell the controller about a stick's two endpoints.
    fn write_pipes(&self, device: &Device, pipes: &[(&Pipe, &Endpoint)]) {
        self.clear_input();
        let last = pipes.iter().map(|(pipe, _)| pipe.number).max().unwrap_or(1);
        self.write_input(0, 1, pipes.iter().fold(1, |which, (pipe, _)| which | 1 << pipe.number));
        self.write_input(1, 0, last << 27 | device.place[0]);
        self.write_input(1, 1, device.place[1]);
        self.write_input(1, 2, device.place[2]);
        for (pipe, endpoint) in pipes {
            const THREE_TRIES: u32 = 3 << 1;
            let kind = if pipe.address & 0x80 != 0 { 6 } else { 2 };
            let part = pipe.number as usize + 1;
            let ring = pipe.ring.start();
            self.write_input(part, 1, THREE_TRIES | kind << 3 | endpoint.burst << 8 | endpoint.packet << 16);
            self.write_input(part, 2, ring as u32);
            self.write_input(part, 3, (ring >> 32) as u32);
            self.write_input(part, 4, 4096); // about how long its transfers are
        }
        fence(Ordering::SeqCst);
    }

    /// One transfer to or from a stick: how many bytes, or how it failed.
    fn bulk(&mut self, device: &mut Device, gives: bool, address: u64, length: usize, time: u64) -> Result<Result<usize, u32>, Fault> {
        let (slot, port) = (device.slot, device.port);
        let stick = device.stick.as_mut().ok_or_else(|| device_fault("it isn't switched on"))?;
        let pipe = if gives { &mut stick.gives } else { &mut stick.takes };
        let entry = Entry::new(NORMAL, address, length as u32, TELL_WHEN_DONE | if gives { TELL_IF_SHORT } else { 0 });
        let last = pipe.ring.add(&[entry]).ok_or_else(|| device_fault("the transfer doesn't fit"))?;
        let number = pipe.number;
        self.doorbells.write(slot as u64 * 4, number);
        Ok(self.finish(slot, port, number, last, time)?.map(|missing| length.saturating_sub(missing)))
    }

    /// Have a stick do `command`, whose answer of at most `length` bytes goes
    /// to `address`, or with `gives` false, which takes them from there.
    fn scsi(&mut self, device: &mut Device, command: &[u8], gives: bool, address: u64, length: usize) -> Result<Outcome, Fault> {
        let stick = device.stick.as_mut().ok_or_else(|| device_fault("it isn't switched on"))?;
        stick.tag = stick.tag.wrapping_add(1);
        let tag = stick.tag;
        let wrapper = storage::wrap(tag, length as u32, gives, command);
        let at = self.buffers.data;
        unsafe { core::ptr::copy_nonoverlapping(wrapper.as_ptr(), virt(at), wrapper.len()) };
        match self.bulk(device, false, at, wrapper.len(), DATA_TIME)? {
            Ok(_) => {}
            Err(code) => return Err(Fault::Device(ended(code))),
        }
        let mut got = 0;
        if length > 0 {
            match self.bulk(device, gives, address, length, DATA_TIME)? {
                Ok(count) => got = count,
                // That's how it says that there's no more, or that it takes
                // no more.
                Err(REFUSED) => self.unblock(device, gives)?,
                Err(code) => return Err(Fault::Device(ended(code))),
            }
        }
        let mut end = self.bulk(device, true, at + STATUS_AT, storage::STATUS, DATA_TIME)?;
        // An empty packet before it is one too many after the data.
        if matches!(end, Err(REFUSED) | Ok(0)) {
            if end.is_err() {
                self.unblock(device, true)?;
            }
            end = self.bulk(device, true, at + STATUS_AT, storage::STATUS, DATA_TIME)?;
        }
        let count = end.map_err(|code| Fault::Device(ended(code)))?;
        fence(Ordering::SeqCst);
        let status = unsafe { core::slice::from_raw_parts(virt(at + STATUS_AT), count) };
        match storage::worked(tag, status) {
            Some(true) => Ok(Outcome::Done(got)),
            Some(false) => Ok(Outcome::Failed),
            None => Err(device_fault("it has lost its place")),
        }
    }

    /// It has stopped giving or taking data, to say something: have it go
    /// on.
    fn unblock(&mut self, device: &mut Device, gives: bool) -> Result<(), Fault> {
        let slot = device.slot;
        let stick = device.stick.as_ref().ok_or_else(|| device_fault("it isn't switched on"))?;
        let pipe = if gives { &stick.gives } else { &stick.takes };
        let (number, address, start) = (pipe.number, pipe.address, pipe.ring.start());
        self.recover(slot, number, start, RESET_ENDPOINT)?;
        self.control(device, CLEAR_FEATURE, address as u32, 0)?;
        Ok(())
    }

    /// A command with a short answer, which has to be all there. False if it
    /// didn't work.
    fn get(&mut self, device: &mut Device, command: &[u8], answer: &mut [u8]) -> Result<bool, Fault> {
        let at = self.buffers.data + ANSWER_AT;
        match self.scsi(device, command, true, at, answer.len())? {
            Outcome::Done(count) if count == answer.len() => {
                unsafe { core::ptr::copy_nonoverlapping(virt(at), answer.as_mut_ptr(), count) };
                Ok(true)
            }
            Outcome::Done(_) => Ok(false),
            // (It wants that to be asked for, before it goes on.)
            Outcome::Failed => self.what_went_wrong(device).map(|_| false),
        }
    }

    fn what_went_wrong(&mut self, device: &mut Device) -> Result<Trouble, Fault> {
        let mut sense = [0; storage::SENSE];
        let at = self.buffers.data + ANSWER_AT;
        // (Some have less to say. The rest is 0 then.)
        unsafe { core::ptr::write_bytes(virt(at), 0, sense.len()) };
        match self.scsi(device, &storage::WHAT_WENT_WRONG, true, at, sense.len())? {
            Outcome::Done(count) if count >= 3 => {
                unsafe { core::ptr::copy_nonoverlapping(virt(at), sense.as_mut_ptr(), sense.len()) };
                Ok(storage::trouble(&sense))
            }
            _ => Err(device_fault("it doesn't say what went wrong")),
        }
    }

    /// Read sectors to `address`, or write them from there.
    fn sectors(&mut self, device: &mut Device, what: What, first: u64, count: u16, address: u64) -> Result<(), Fault> {
        const TRIES: u32 = 5;
        let (command, length) = storage::sectors_command(first, count, what == What::Write);
        let bytes = count as usize * SECTOR_SIZE;
        let mut last = None;
        for _ in 0..TRIES {
            match self.scsi(device, &command[..length], what == What::Read, address, bytes)? {
                Outcome::Done(got) if got == bytes => return Ok(()),
                Outcome::Done(got) => return Err(Fault::Device(format!("it did {got} bytes of {bytes}"))),
                Outcome::Failed => {}
            }
            match self.what_went_wrong(device)? {
                Trouble::NotYet => pause(20),
                // What it had isn't there any more, so neither is the disk.
                why @ (Trouble::Empty | Trouble::Changed) => return Err(Fault::Medium(why)),
                Trouble::Protected => return Err(Fault::Sector(Trouble::Protected)),
                why => last = Some(why),
            }
        }
        Err(Fault::Sector(last.unwrap_or(Trouble::NotYet)))
    }

    /// Have it store for good what it has in its memory. Sticks that don't
    /// know the command have nothing there; they aren't asked again.
    fn store(&mut self, device: &mut Device, disk: &storage::Disk) -> Result<(), Fault> {
        if !disk.keeps {
            return Ok(());
        }
        storage::update(disk.id, |disk| disk.keeps = false);
        if let Outcome::Failed = self.scsi(device, &storage::KEEP_IT, true, 0, 0)? {
            match self.what_went_wrong(device)? {
                Trouble::Other(5, ..) => return Ok(()),
                why @ (Trouble::Empty | Trouble::Changed) => return Err(Fault::Medium(why)),
                Trouble::NotYet => {}
                why => return Err(Fault::Sector(why)),
            }
        }
        storage::update(disk.id, |disk| disk.keeps = true);
        Ok(())
    }

    /// Whether what's in a port may be another device than before.
    fn swapped(&mut self, number: usize) -> Result<bool, String> {
        if self.ports[number - 1].hub.is_some()
            && let Err(Fault::Controller(why)) = self.hub_port_changed(number)
        {
            return Err(why);
        }
        self.listen(|_| {})?;
        Ok(self.ports[number - 1].replaced)
    }

    /// Do what somebody asks for.
    pub fn serve(&mut self, request: Request) -> Result<(), String> {
        let disk = storage::disks().into_iter().find(|disk| disk.id == request.id);
        let mut result = Err(Error::DeviceFailed);
        // Once more, if it could be set up anew after the first time.
        for again in [false, true] {
            let Some(disk) = &disk else { break };
            let Some(mut device) = self.ports[disk.port - 1].device.take() else { break };
            let done = match request.what {
                What::Flush => self.store(&mut device, disk),
                what => self.sectors(&mut device, what, request.first, request.count, self.buffers.sectors),
            };
            self.ports[disk.port - 1].device = Some(device);
            let place = format!("{}: port {} ({})", self.name, self.port_name(disk.port), disk.name());
            let say = |what: String| {
                crate::serial_println!("[usb]   {}: {}", place, what);
            };
            match done {
                Ok(()) => {
                    result = Ok(());
                    break;
                }
                Err(Fault::Controller(why)) => return Err(why),
                Err(Fault::Sector(Trouble::Protected)) => {
                    say(String::from("it's protected from being written to"));
                    result = Err(Error::ReadOnly);
                    break;
                }
                Err(Fault::Sector(why)) => {
                    let what = if request.what == What::Read { "read" } else { "written" };
                    say(format!("sector {} and on can't be {} ({:?})", request.first, what, why));
                    break;
                }
                Err(Fault::Medium(_)) => {
                    say(String::from("what was in it has been taken out"));
                    storage::remove(self.index, Some(disk.port));
                    break;
                }
                Err(Fault::Device(why)) => {
                    // (Pulled out: the port will tell.)
                    if again || !self.connected(disk.port)? {
                        break;
                    }
                    // Nothing meant for one stick is written to another.
                    if request.what != What::Read && self.swapped(disk.port)? {
                        say(format!("{why}, and it may be another one now"));
                        break;
                    }
                    say(format!("{why}, so it's reset"));
                    if !self.set_up_anew(disk)? {
                        break;
                    }
                }
            }
        }
        storage::answer(self.index, result);
        Ok(())
    }

    /// Reset a stick and begin again with it. Whether it's still the same.
    fn set_up_anew(&mut self, disk: &storage::Disk) -> Result<bool, String> {
        if let Some(device) = self.ports[disk.port - 1].device.take() {
            self.forget(device)?;
        }
        self.greet(disk.port, true)?;
        let Some(new) = storage::disks().into_iter().find(|new| new.controller == self.index && new.port == disk.port) else { return Ok(false) };
        if (&new.text, new.sectors, &new.partitions) != (&disk.text, disk.sectors, &disk.partitions) {
            return Ok(false);
        }
        // Whoever has it open goes on with it.
        storage::update(new.id, |new| (new.id, new.letter) = (disk.id, disk.letter));
        Ok(true)
    }
}
