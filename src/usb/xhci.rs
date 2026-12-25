// ============================================================
// usb/xhci.rs
// The USB controller of every PC since about 2012. Written from Intel's
// "eXtensible Host Controller Interface for Universal Serial Bus"
// specification, 1.2; the register names are the ones there.
//
//   1. Take it from the firmware, stop it, and reset it.
//   2. Give it memory: a list of devices, pages of its own if
//      it wants some, a ring for commands and one for its events.
//   3. Start it, and see that it answers a command that does nothing.
//   4. Watch its ports. What's plugged in is for xhci/devices.rs, hubs
//      are for xhci/hubs.rs, and mice and keyboards for xhci/inputs.rs.
//
// One that hangs or reports an error is started anew, a few times.
// ============================================================

mod devices;
mod hubs;
mod inputs;
mod sticks;

use super::ports::{self, Group};
use super::ring::{Entry, Events, Ring};
use super::storage;
use devices::{Device, Fault};
use hubs::Hub;
use inputs::Input;
use crate::scheduler::{self, Channel, Wait};
use crate::time::uptime_nanos;
use crate::{memory, pci};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

/// How many controllers there can be.
pub const MOST: usize = 4;

// What it can do: from the start of its registers.
const CAPLENGTH: u64 = 0x00;
const HCSPARAMS1: u64 = 0x04;
const HCSPARAMS2: u64 = 0x08;
const HCCPARAMS1: u64 = 0x10;
const DBOFF: u64 = 0x14;
const RTSOFF: u64 = 0x18;

// To run it: from where CAPLENGTH says.
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const PAGESIZE: u64 = 0x08;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;
const PORTSC: u64 = 0x400;
const PORT_SIZE: u64 = 0x10;

const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTERRUPTS: u32 = 1 << 2;
const CRCR_ABORT: u64 = 1 << 2;
const CRCR_RUNNING: u32 = 1 << 3;
const STS_HALTED: u32 = 1 << 0;
const STS_SYSTEM_ERROR: u32 = 1 << 2;
const STS_EVENT: u32 = 1 << 3;
const STS_NOT_READY: u32 = 1 << 11;
const STS_ERROR: u32 = 1 << 12;

// Its first interrupter: from where RTSOFF says.
const IMAN: u64 = 0x20;
const IMOD: u64 = 0x24;
const ERSTSZ: u64 = 0x28;
const ERSTBA: u64 = 0x30;
const ERDP: u64 = 0x38;
const IMAN_PENDING: u32 = 1 << 0;
const IMAN_ENABLED: u32 = 1 << 1;
/// Events have been seen to: the next one may interrupt.
const ERDP_SEEN: u64 = 1 << 3;
/// At least 40 microseconds between interrupts, in steps of 250 ns.
const MODERATION: u32 = 160;

// Kinds of extended capability.
const LEGACY: u32 = 1;
const PROTOCOL: u32 = 2;
const LEGACY_FIRMWARE_OWNS: u32 = 1 << 16;
const LEGACY_OS_OWNS: u32 = 1 << 24;
/// In the word after it: what interrupts the firmware, and what has.
const LEGACY_INTERRUPTS: u32 = 1 << 0 | 1 << 4 | 0b111 << 13;
const LEGACY_EVENTS: u32 = 0b111 << 29;

// Kinds of entry.
const NO_OP: u32 = 23;
const COMMAND_DONE: u32 = 33;
const PORT_CHANGED: u32 = 34;
const CONTROLLER_EVENT: u32 = 37;
const SUCCESS: u32 = 1;
const ABORTED: u32 = 25;

const PAGE: u64 = 4096;
const ENTRIES: usize = PAGE as usize / size_of::<Entry>();
/// The most devices Velora asks room for.
const SLOTS: u32 = 64;
/// Registers further in than this aren't believed.
const REGISTERS_MOST: u64 = 1 << 20;

const MILLISECOND: u64 = 1_000_000;
const COMMAND_TIME: u64 = 5000 * MILLISECOND;
/// How often a waiting thread looks for itself, should an interrupt not
/// come; and how often it sees to a controller that has nothing to say.
const LOOK: u64 = 10 * MILLISECOND;
const CHECK: u64 = 5000 * MILLISECOND;
/// The same, if its interrupts don't come.
const CHECK_ALONE: u64 = 100 * MILLISECOND;
/// What's plugged in counts once it has been steady for so long.
const STEADY: u64 = 100 * MILLISECOND;
/// How often it's started anew before it's given up.
const RESTARTS: u32 = 3;
/// It has worked for so long: what went wrong before doesn't count.
const WORKED: u64 = 60_000 * MILLISECOND;

/// For the interrupt handler, and for shutting down: where the running
/// controllers' registers are (the ones to run it, and the interrupter's),
/// and their interrupt lines.
static RUNNING: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];
static INTERRUPTERS: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];
static LINES: [AtomicU8; MOST] = [const { AtomicU8::new(0xFF) }; MOST];
/// How many interrupts have come from each.
static INTERRUPTS: [AtomicUsize; MOST] = [const { AtomicUsize::new(0) }; MOST];
/// Where what's read from sticks is.
static SECTORS_AT: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];
static STOPPING: AtomicBool = AtomicBool::new(false);

fn channel(index: usize) -> Channel {
    0x05B0 << 48 | index as Channel
}

/// Have controller `index`'s thread look for what it's asked to do.
pub fn wake(index: usize) {
    scheduler::wake(channel(index));
}

/// Where it puts what it reads from sticks, and takes what it writes. Not
/// while it's at it.
pub fn sectors_at(index: usize) -> *mut u8 {
    virt(SECTORS_AT[index].load(Ordering::SeqCst))
}

/// Registers, by where they start.
#[derive(Clone, Copy)]
struct Registers(u64);

impl Registers {
    fn read(self, at: u64) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + at) as *const u32) }
    }
    fn write(self, at: u64, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + at) as *mut u32, value) }
    }
    /// (In two halves, the low one first: not all take it in one.)
    fn write_address(self, at: u64, address: u64) {
        self.write(at, address as u32);
        self.write(at + 4, (address >> 32) as u32);
    }
    /// Wait until `bits` are `wanted`, at most `milliseconds`.
    fn becomes(self, at: u64, bits: u32, wanted: u32, milliseconds: u64) -> bool {
        let until = uptime_nanos() + milliseconds * MILLISECOND;
        loop {
            // (All ones: it isn't there any more.)
            let value = self.read(at);
            if value != !0 && value & bits == wanted {
                return true;
            }
            if uptime_nanos() >= until {
                return false;
            }
            scheduler::yield_now();
        }
    }
}

fn pause(milliseconds: u64) {
    let until = uptime_nanos() + milliseconds * MILLISECOND;
    while uptime_nanos() < until {
        Wait::new(&[], Some(until)).sleep();
    }
}

fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

/// The most a stick gives at a time.
const SECTORS: u64 = (storage::MOST * crate::disk::SECTOR_SIZE) as u64;

/// Memory that the controller can use, one piece.
fn pages(count: u64, reach: u64) -> Result<u64, String> {
    match memory::allocate_contiguous(count).map(|frame| frame.start_address().as_u64()) {
        Some(at) if at + count * PAGE <= reach => Ok(at),
        Some(_) => Err(String::from("its memory is out of its reach")),
        None => Err(String::from("there's no memory for it")),
    }
}

/// The memory it uses, allocated once however often it's started: a page
/// for each, and what it wants for itself.
struct Buffers {
    devices: u64,
    commands: u64,
    events: u64,
    /// Where the events are: a list with one item.
    segments: u64,
    /// The list of its own pages, and the pages.
    own_list: u64,
    own: Vec<u64>,
    /// What it's told about a device, and what a device says: for one at a
    /// time.
    input: u64,
    data: u64,
    /// What a hub says: it may be asked while a device is still at it.
    hub_data: u64,
    /// What's read from sticks: one entry's worth, which mayn't cross a
    /// boundary of its own size.
    sectors: u64,
    /// The devices' pages, and those of them that aren't used.
    pool: Vec<u64>,
    spare: Vec<u64>,
    /// It can't use memory from here on.
    reach: u64,
}

impl Buffers {
    fn new(own: usize, reach: u64) -> Result<Buffers, String> {
        let pages = |count| pages(count, reach);
        Ok(Buffers {
            devices: pages(1)?,
            commands: pages(1)?,
            events: pages(1)?,
            segments: pages(1)?,
            own_list: pages((own as u64 * 8).div_ceil(PAGE).max(1))?,
            own: (0..own).map(|_| pages(1)).collect::<Result<_, _>>()?,
            input: pages(1)?,
            data: pages(1)?,
            hub_data: pages(1)?,
            sectors: pages(2 * SECTORS / PAGE - 1)?.next_multiple_of(SECTORS),
            pool: Vec::new(),
            spare: Vec::new(),
            reach,
        })
    }

    /// A page of zeros for a device.
    fn page(&mut self) -> Result<u64, String> {
        let page = match self.spare.pop() {
            Some(page) => page,
            None => {
                let page = pages(1, self.reach)?;
                self.pool.push(page);
                page
            }
        };
        unsafe { core::ptr::write_bytes(virt(page), 0, PAGE as usize) };
        Ok(page)
    }

    /// As it has to be before a start. The controller has to be stopped.
    fn prepare(&mut self) {
        self.spare = self.pool.clone();
        let pages = [self.devices, self.commands, self.events, self.segments];
        for page in pages.iter().chain(&self.own) {
            unsafe { core::ptr::write_bytes(virt(*page), 0, PAGE as usize) };
        }
        unsafe {
            for (i, page) in self.own.iter().enumerate() {
                (virt(self.own_list) as *mut u64).add(i).write_volatile(*page);
            }
            if !self.own.is_empty() {
                (virt(self.devices) as *mut u64).write_volatile(self.own_list);
            }
            let segment = virt(self.segments) as *mut u64;
            segment.write_volatile(self.events);
            segment.add(1).write_volatile(ENTRIES as u64);
        }
    }
}

struct Port {
    /// 2, 3, or 0 if it isn't used.
    usb: u8,
    connected: bool,
    /// When it last changed, until that has been seen to.
    changed: Option<u64>,
    /// Something has been plugged in or pulled out since: what's there may
    /// be another one.
    replaced: bool,
    device: Option<Device>,
    /// If it's a hub's: the port that the hub is in, and which of the hub's
    /// it is.
    hub: Option<(usize, u8)>,
}

struct Controller<'a> {
    index: usize,
    device: &'a pci::Device,
    name: String,
    /// The registers: all, those to run it, those of its interrupter, and
    /// its doorbells.
    all: Registers,
    run: Registers,
    interrupter: Registers,
    doorbells: Registers,
    slots: u32,
    /// How long each part of what it knows about a device is, in bytes.
    context_size: usize,
    /// Its own ports, `roots` of them, and then those of the hubs.
    ports: Vec<Port>,
    roots: usize,
    hubs: Vec<Hub>,
    inputs: Vec<Input>,
    legacy: Option<u64>,
    /// Whether its interrupts come.
    interrupts: bool,
    buffers: Buffers,
    commands: Ring,
    events: Events,
}

/// Start controller number `index`, and stay with it. Comes back if it
/// can't be used.
pub fn run(index: usize, device: &pci::Device) {
    let name = format!("{:02x}:{:02x}.{}", device.bus, device.slot, device.function);
    let mut controller = match Controller::find(index, device, name.clone()) {
        Ok(controller) => controller,
        Err(why) => {
            crate::serial_println!("[usb]   {}: {:04x}:{:04x} can't be used: {}", name, device.vendor, device.device, why);
            return;
        }
    };
    let mut restarts = 0;
    loop {
        let begun = uptime_nanos();
        let Err(why) = controller.start().and_then(|()| controller.watch());
        let quiet = controller.stop();
        controller.release_inputs();
        super::take_off_list(index, None);
        storage::remove(index, None);
        storage::answer(index, Err(crate::error::Error::DeviceFailed));
        if STOPPING.load(Ordering::SeqCst) {
            return;
        }
        crate::serial_println!("[usb]   {}: {} (status {:08x})", name, why, controller.run.read(USBSTS));
        restarts = if uptime_nanos() - begun > WORKED { 1 } else { restarts + 1 };
        if !quiet || restarts > RESTARTS {
            crate::serial_println!("[usb]   {}: given up", name);
            return;
        }
        crate::serial_println!("[usb]   {}: starting it anew", name);
    }
}

impl<'a> Controller<'a> {
    /// See what it is, and get memory for it. Changes nothing in it yet.
    fn find(index: usize, device: &'a pci::Device, name: String) -> Result<Controller<'a>, String> {
        device.power_on();
        let phys = device.memory_bar(0).ok_or("it has no registers")?;
        let reach = |end: u64| {
            if end > REGISTERS_MOST {
                return Err(format!("its registers are said to go on to {end:#x}"));
            }
            memory::map_registers(phys, end).ok_or_else(|| format!("its registers at {phys:#x} can't be reached"))
        };
        let all = Registers(reach(PAGE)?);
        device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER);

        let first = all.read(CAPLENGTH);
        if first == !0 || first & 0xFF < 0x20 {
            return Err(format!("it doesn't answer ({first:08x})"));
        }
        let (run, version) = ((first & 0xFF) as u64, first >> 16);
        let [params1, params2, params] = [HCSPARAMS1, HCSPARAMS2, HCCPARAMS1].map(|at| all.read(at));
        let (slots, count) = (params1 & 0xFF, params1 >> 24);
        if slots == 0 || count == 0 {
            return Err(String::from("it has no ports, or no room for devices"));
        }
        let interrupter = (all.read(RTSOFF) & !0x1F) as u64;
        let doorbells = (all.read(DBOFF) & !0b11) as u64;
        reach(run + PORTSC + count as u64 * PORT_SIZE)?;
        reach(interrupter + ERDP + 8)?;
        reach(doorbells + (slots as u64 + 1) * 4)?;

        // The list of what else it has: each item says how far the next is.
        let (mut groups, mut legacy) = (Vec::new(), None);
        let mut at = (params >> 16) as u64 * 4;
        // (No more than there could be, in case the list goes round.)
        for _ in 0..256 {
            if at == 0 {
                break;
            }
            reach(at + 16)?;
            let word = all.read(at);
            match word & 0xFF {
                LEGACY => legacy = Some(at),
                PROTOCOL => groups.extend(Group::read([word, all.read(at + 4), all.read(at + 8)])),
                _ => {}
            }
            let step = (word >> 8 & 0xFF) as u64 * 4;
            at = if step == 0 { 0 } else { at + step };
        }
        let kinds = ports::kinds(&groups, count as usize);
        let ports_of = |usb| kinds.iter().filter(|kind| **kind == usb).count();

        let run = Registers(all.0 + run);
        if run.read(PAGESIZE) & 1 == 0 {
            return Err(format!("it doesn't take pages of 4 KiB ({:x})", run.read(PAGESIZE)));
        }
        let own = (params2 >> 21 & 0x1F) << 5 | params2 >> 27;
        let buffers = Buffers::new(own as usize, if params & 1 != 0 { u64::MAX } else { 1 << 32 })?;
        crate::serial_println!(
            "[usb]   {}: {:04x}:{:04x}, xHCI {:x}.{:x}, {} USB 2 and {} USB 3 ports, room for {} devices, {} pages for itself",
            name, device.vendor, device.device, version >> 8, version >> 4 & 0xF, ports_of(2), ports_of(3), slots, own
        );
        SECTORS_AT[index].store(buffers.sectors, Ordering::SeqCst);
        let (commands, events) = unsafe { rings(&buffers) };
        Ok(Controller {
            index,
            device,
            name,
            all,
            run,
            interrupter: Registers(all.0 + interrupter),
            doorbells: Registers(all.0 + doorbells),
            slots: slots.min(SLOTS),
            context_size: if params & 1 << 2 != 0 { 64 } else { 32 },
            ports: kinds.into_iter().map(|usb| Port { usb, connected: false, changed: None, replaced: false, device: None, hub: None }).collect(),
            roots: count as usize,
            hubs: Vec::new(),
            inputs: Vec::new(),
            legacy,
            interrupts: false,
            buffers,
            commands,
            events,
        })
    }

    /// Have the firmware let go of it.
    fn take_over(&self) {
        let Some(at) = self.legacy else { return };
        let owner = self.all.read(at);
        if owner & LEGACY_FIRMWARE_OWNS != 0 {
            self.all.write(at, owner | LEGACY_OS_OWNS);
            let given = self.all.becomes(at, LEGACY_FIRMWARE_OWNS, 0, 1000);
            if !given {
                self.all.write(at, self.all.read(at) & !LEGACY_FIRMWARE_OWNS | LEGACY_OS_OWNS);
            }
            crate::serial_println!(
                "[usb]   {}: {}",
                self.name, if given { "the firmware has let go of it" } else { "taken from the firmware, which didn't let go" }
            );
        }
        let interrupts = self.all.read(at + 4);
        self.all.write(at + 4, interrupts & !(LEGACY_INTERRUPTS | LEGACY_EVENTS) | LEGACY_EVENTS);
    }

    /// Stop it: it doesn't touch memory any more. False if it doesn't stop.
    fn stop(&self) -> bool {
        self.run.write(USBCMD, self.run.read(USBCMD) & !(CMD_RUN | CMD_INTERRUPTS));
        // (It has 16 ms.)
        self.run.becomes(USBSTS, STS_HALTED, STS_HALTED, 100)
    }

    fn start(&mut self) -> Result<(), String> {
        let run = self.run;
        self.take_over();
        self.device.no_messages();
        // Nothing may be written before it's ready.
        if !run.becomes(USBSTS, STS_NOT_READY, 0, 5000) {
            return Err(String::from("it doesn't get ready"));
        }
        if !self.stop() {
            return Err(String::from("it doesn't stop"));
        }
        run.write(USBCMD, CMD_RESET);
        // Intel's hang if they're looked at too soon.
        pause(2);
        if !run.becomes(USBCMD, CMD_RESET, 0, 5000) || !run.becomes(USBSTS, STS_NOT_READY, 0, 5000) {
            return Err(String::from("it doesn't come back from its reset"));
        }

        self.buffers.prepare();
        (self.commands, self.events) = unsafe { rings(&self.buffers) };
        run.write(CONFIG, run.read(CONFIG) & !0xFF | self.slots);
        run.write_address(DCBAAP, self.buffers.devices);
        run.write_address(CRCR, self.commands.start());
        self.interrupter.write(ERSTSZ, 1);
        self.interrupter.write_address(ERDP, self.events.taken());
        self.interrupter.write_address(ERSTBA, self.buffers.segments);
        self.interrupter.write(IMOD, MODERATION);

        let by_message = crate::apic::message_interrupts(self.device, crate::interrupts::USB_VECTOR);
        let line = if by_message { crate::interrupts::USB_LINE } else { self.device.irq_line };
        LINES[self.index].store(line, Ordering::SeqCst);
        INTERRUPTERS[self.index].store(self.interrupter.0, Ordering::SeqCst);
        RUNNING[self.index].store(run.0, Ordering::SeqCst);
        if !by_message {
            crate::interrupts::unmask_irq(line);
        }
        self.interrupter.write(IMAN, IMAN_ENABLED | IMAN_PENDING);
        // (Shutting down from here on finds it in RUNNING, and stops it.)
        if STOPPING.load(Ordering::SeqCst) {
            return Err(String::from("Velora is stopping"));
        }
        run.write(USBCMD, CMD_RUN | CMD_INTERRUPTS);
        if !run.becomes(USBSTS, STS_HALTED, 0, 100) {
            return Err(String::from("it doesn't start"));
        }

        let (asked, before) = (uptime_nanos(), INTERRUPTS[self.index].load(Ordering::SeqCst));
        let answer = self.command(Entry::new(NO_OP, 0, 0, 0))?;
        if answer.code() != SUCCESS {
            return Err(format!("it can't do the simplest command (code {})", answer.code()));
        }
        let took = (uptime_nanos() - asked) / 1000;
        // (The answer may have been seen before the interrupt came.)
        pause(2);
        self.interrupts = INTERRUPTS[self.index].load(Ordering::SeqCst) != before;
        crate::serial_println!(
            "[usb]   {}: ready: it answers after {} us, {}",
            self.name, took, match (self.interrupts, by_message) {
                (true, true) => String::from("interrupts by message"),
                (true, false) => format!("interrupts on line {line}"),
                (false, _) => String::from("no interrupts, so it's watched instead"),
            }
        );

        self.ports.truncate(self.roots);
        self.hubs.clear();
        for number in 1..=self.roots {
            let port = &mut self.ports[number - 1];
            (port.connected, port.replaced, port.device) = (false, false, None);
            if port.usb == 0 {
                continue;
            }
            port.changed = Some(uptime_nanos());
            let state = run.read(port_register(number));
            if state & ports::POWER == 0 {
                run.write(port_register(number), ports::with(state, ports::POWER));
            }
        }
        Ok(())
    }

    /// Give it a command, and wait for the answer, which may be that it
    /// failed (its code). One that isn't answered is taken back.
    fn command(&mut self, command: Entry) -> Result<Entry, String> {
        let address = self.commands.add(&[command]).ok_or("its commands don't fit")?;
        self.doorbells.write(0, 0);
        let give_up = uptime_nanos() + COMMAND_TIME;
        loop {
            let look = Wait::new(&[channel(self.index)], Some(uptime_nanos() + LOOK));
            let mut answer = None;
            self.listen(|event| {
                if event.kind() == COMMAND_DONE && event.address() == address {
                    answer = Some(event);
                }
            })?;
            match answer {
                Some(answer) => return Ok(answer),
                None if uptime_nanos() >= give_up => break,
                None => look.sleep(),
            }
        }
        crate::serial_println!("[usb]   {}: no answer to command {}", self.name, command.kind());
        self.run.write_address(CRCR, self.commands.start() | CRCR_ABORT);
        if !self.run.becomes(CRCR, CRCR_RUNNING, 0, 5000) {
            return Err(format!("it doesn't stop with command {}", command.kind()));
        }
        // It goes on after that one, whether it had begun it or not.
        self.run.write_address(CRCR, self.commands.start());
        Ok(Entry([0, 0, ABORTED << 24, 0]))
    }

    /// Take the events there are. An error if it has stopped working.
    fn listen(&mut self, mut answer: impl FnMut(Entry)) -> Result<(), String> {
        let status = self.run.read(USBSTS);
        if STOPPING.load(Ordering::SeqCst) {
            return Err(String::from("Velora is stopping"));
        }
        if status == !0 {
            return Err(String::from("it's gone"));
        }
        if status & (STS_SYSTEM_ERROR | STS_ERROR | STS_HALTED) != 0 {
            return Err(String::from("it has stopped working"));
        }
        // No more at a time than there's room for, so that it hears of it.
        for _ in 0..ENTRIES {
            let Some(event) = self.events.take() else { break };
            match event.kind() {
                PORT_CHANGED => {
                    let number = (event.0[0] >> 24) as usize;
                    if (1..=self.roots).contains(&number) {
                        self.port_changed(number);
                    }
                }
                CONTROLLER_EVENT => {
                    crate::serial_println!("[usb]   {}: it reports code {}", self.name, event.code());
                }
                devices::TRANSFER_DONE if self.hub_reported(&event) || self.input_reported(&event) => {}
                _ => answer(event),
            }
        }
        self.interrupter.write_address(ERDP, self.events.taken() | ERDP_SEEN);
        Ok(())
    }

    /// Only once its changes are cleared does a port report the next.
    fn port_changed(&mut self, number: usize) {
        let at = port_register(number);
        let state = self.run.read(at);
        self.run.write(at, ports::with(state, state & ports::CHANGES));
        let port = &mut self.ports[number - 1];
        port.changed = Some(uptime_nanos());
        port.replaced |= state & ports::PLUGGED != 0;
    }

    /// See what's plugged in and pulled out, for as long as it works.
    fn watch(&mut self) -> Result<core::convert::Infallible, String> {
        loop {
            let now = uptime_nanos();
            let next = self.next_look();
            let look = Wait::new(&[channel(self.index)], Some(next.unwrap_or(now + if self.interrupts { CHECK } else { CHECK_ALONE }).max(now + MILLISECOND)));
            self.listen(|_| {})?;
            // (Sleeping for as long as was right before would be too long.)
            let mut seen = self.see_to_hubs()?;
            seen |= self.see_to_inputs()?;
            seen |= self.next_look() != next;
            for number in 1..=self.ports.len() {
                if self.ports[number - 1].changed.is_some_and(|at| now >= at + STEADY) {
                    self.look_at_port(number)?;
                    seen = true;
                }
            }
            if let Some(request) = storage::take(self.index) {
                self.serve(request)?;
                seen = true;
            }
            if !seen {
                look.sleep();
            }
        }
    }

    /// When a port that has changed will have been steady for long enough.
    fn next_look(&self) -> Option<u64> {
        self.ports.iter().filter_map(|port| port.changed).map(|at| at + STEADY).min()
    }

    fn look_at_port(&mut self, number: usize) -> Result<(), String> {
        let state = if self.ports[number - 1].hub.is_some() { self.hub_port_changed(number) } else { self.port_state(number) };
        let connected = match state {
            Ok(state) => state & ports::CONNECTED != 0,
            Err(Fault::Controller(why)) => return Err(why),
            // Its hub doesn't answer. If that was pulled out, it's told.
            Err(_) => {
                self.ports[number - 1].changed = None;
                return Ok(());
            }
        };
        let port = &mut self.ports[number - 1];
        port.changed = None;
        let replaced = core::mem::take(&mut port.replaced);
        if port.connected && (!connected || replaced) {
            port.connected = false;
            let device = port.device.take();
            crate::serial_println!("[usb]   {}: port {}: pulled out", self.name, self.port_name(number));
            if let Some(device) = device {
                self.forget(device)?;
            }
        }
        if connected && !self.ports[number - 1].connected {
            self.ports[number - 1].connected = true;
            self.greet(number, false)?;
        }
        Ok(())
    }
}

fn port_register(number: usize) -> u64 {
    PORTSC + (number as u64 - 1) * PORT_SIZE
}

/// # Safety
/// The controller has to be stopped, and the memory prepared before the
/// rings are used.
unsafe fn rings(buffers: &Buffers) -> (Ring, Events) {
    unsafe {
        (
            Ring::new(virt(buffers.commands) as *mut Entry, buffers.commands, ENTRIES),
            Events::new(virt(buffers.events) as *const Entry, buffers.events, ENTRIES),
        )
    }
}

/// From the interrupt handler for line `irq`: wake the controller's thread,
/// if it was one's.
pub fn interrupt(irq: u8) {
    for index in 0..MOST {
        let run = RUNNING[index].load(Ordering::Relaxed);
        if run == 0 || LINES[index].load(Ordering::Relaxed) != irq {
            continue;
        }
        let run = Registers(run);
        let status = run.read(USBSTS);
        if status == !0 || status & STS_EVENT == 0 {
            continue;
        }
        // This one first: it may be set again as soon as the other is clear.
        run.write(USBSTS, STS_EVENT);
        let interrupter = Registers(INTERRUPTERS[index].load(Ordering::Relaxed));
        interrupter.write(IMAN, IMAN_ENABLED | IMAN_PENDING);
        INTERRUPTS[index].fetch_add(1, Ordering::SeqCst);
        scheduler::wake(channel(index));
    }
}

/// Velora stops: the controllers have to as well, or they'd go on writing
/// to memory that the next system uses.
pub fn shut_down() {
    STOPPING.store(true, Ordering::SeqCst);
    for run in &RUNNING {
        let run = run.load(Ordering::SeqCst);
        if run != 0 {
            let run = Registers(run);
            run.write(USBCMD, run.read(USBCMD) & !(CMD_RUN | CMD_INTERRUPTS));
            run.becomes(USBSTS, STS_HALTED, STS_HALTED, 100);
        }
    }
}
