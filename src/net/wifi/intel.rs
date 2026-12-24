// ============================================================
// net/wifi/intel.rs
// Intel's Wi-Fi cards, 8000 series (8260, 8265). Intel publishes no manual
// for them: what the registers do is known from Linux's iwlwifi, which was
// read as reference only.
//
// The card has registers of its own in BAR 0, among them the "flow
// handler", which moves data between the PC's memory and the card, and a
// window (`PERIPHERAL_...`) to a second set further inside. Most of it can
// doze: `awake` keeps it up for as long as something needs it.
//
// Starting it: take it over from the PC's management firmware, reset it,
// start its clocks, give it buffers for what it has to say, then copy its
// firmware in, section by section, saying which have arrived. The firmware
// checks its own signature and answers "alive".
//
// If its firmware for setting it up says nothing, the one for daily use is
// tried, which tells whether the program or the PC is at fault; and if the
// radio was switched off, both again once it's on.
//
// Then it takes commands, in a ring of its own, one at a time here, and
// answers each. The setup program hands over the card's settings, and
// calibrates the radio. The daily program is given the results and the
// rest of what it needs (daily.rs), and looks for networks. If it gives up
// over a command it can do without, it's started again without that one.
//
// It isn't given an interrupt yet: this looks at what it would interrupt
// for.
// ============================================================

use super::super::e1000::{pause, pause_micros};
use super::super::Mac;
use super::daily::{self, Rules, Step};
use super::firmware::{Firmware, Section};
use super::networks::{self, Heard, Network, Networks};
use super::settings::{self, Radio};
use super::Started;
use crate::memory;
use crate::pci;
use crate::scheduler;
use crate::time::uptime_nanos;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{fence, Ordering};

const REGISTERS_SIZE: u64 = 0x2000;

// The card's own registers.
const CONFIG: u32 = 0x000;
const COALESCING: u32 = 0x004;
const CAUSES: u32 = 0x008;
const CAUSES_WANTED: u32 = 0x00C;
const FLOW_CAUSES: u32 = 0x010;
const RESET: u32 = 0x020;
const CONTROL: u32 = 0x024;
const REVISION: u32 = 0x028;
const LINK: u32 = 0x03C;
const TO_FIRMWARE_CLEAR: u32 = 0x05C;
const FROM_FIRMWARE: u32 = 0x048;
const TO_FIRMWARE: u32 = 0x054;
const MAILBOX: u32 = 0x088;
const SHADOWS: u32 = 0x0A8;
const LINK_QUIRKS: u32 = 0x100;
const FLOW_WAIT: u32 = 0x240;
const LINK_POWER: u32 = 0x250;

const CONFIG_STEP: u32 = 0x0000_000F;
const CONFIG_RADIO: u32 = 0x0000_FC00;
/// Clock and debug settings that have to be off.
const CONFIG_OFF: u32 = 0x0000_0300;
const CONFIG_WAKE_LINK: u32 = 1 << 19;
const CONFIG_OURS: u32 = 1 << 22;
const CONFIG_ASK: u32 = 1 << 27;

const CAUSE_ALIVE: u32 = 1 << 0;
/// It woke up; it has something in software to say; the radio's switch.
const CAUSES_OTHER: u32 = 1 << 1 | 1 << 3 | 1 << 7 | 1 << 28;
const CAUSE_FIRMWARE_ERROR: u32 = 1 << 25;
const CAUSE_SENT: u32 = 1 << 27;
const CAUSE_HARDWARE_ERROR: u32 = 1 << 29;
const CAUSE_RECEIVED: u32 = 1 << 31;

const RESET_ALL: u32 = 1 << 7;
const RESET_DMA_STOPPED: u32 = 1 << 8;
const RESET_STOP_DMA: u32 = 1 << 9;

const CONTROL_CLOCK_READY: u32 = 1 << 0;
const CONTROL_START: u32 = 1 << 2;
const CONTROL_KEEP_AWAKE: u32 = 1 << 3;
const CONTROL_DOZING: u32 = 1 << 4;
/// Set when the switch or key that turns radios off hasn't.
const CONTROL_RADIO_ALLOWED: u32 = 1 << 27;

const LINK_NO_L0S: u32 = 1 << 1;
const LINK_QUIRK_NO_L0S: u32 = 1 << 23;
const LINK_POWER_OFF: u32 = 1 << 31;
const MAILBOX_SYSTEM_RUNS: u32 = 1 << 5;
const TO_FIRMWARE_RADIO_OFF: u32 = 1 << 1;
const TO_FIRMWARE_BLOCKED: u32 = 1 << 2;

/// How far a send queue is filled: the queue from bit 8 on.
const SEND_TAIL: u32 = 0x460;
/// The window to the card's memory, which moves on by itself.
const MEMORY_READ_AT: u32 = 0x40C;
const MEMORY_READ: u32 = 0x41C;
const MEMORY_WRITE_AT: u32 = 0x410;
const MEMORY_WRITE: u32 = 0x418;
/// The window to the registers further inside.
const PERIPHERAL_WRITE_AT: u32 = 0x444;
const PERIPHERAL_READ_AT: u32 = 0x448;
const PERIPHERAL_WRITE: u32 = 0x44C;
const PERIPHERAL_READ: u32 = 0x450;
const PERIPHERAL_MASK: u32 = 0x000F_FFFF;
const PERIPHERAL_WHOLE: u32 = 3 << 24;

const RELEASE_PROCESSOR: u32 = 0x300C;
const RELEASE_PROCESSOR_NOW: u32 = 1 << 24;
const PROCESSOR_1_STATUS: u32 = 0xA0_1E30;
const PROCESSOR_2_STATUS: u32 = 0xA0_1E34;
const HIGH_MEMORY: u32 = 0xA0_1FF8;
const ADDRESS_LOW: u32 = 0xA0_3080;
const ADDRESS_HIGH: u32 = 0xA0_3084;
const RESUME_NOTE: u32 = 0xA0_30B4;
const SEND_QUEUES_ON: u32 = 0xA0_2C10;
const SEND_CONTROL: u32 = 0xA0_2DA8;
/// Queues start and stop by themselves, and there are 31 of them, not 20.
const SEND_CONTROL_AS_NEEDED: u32 = 1 << 18 | 1 << 0;

// The flow handler's registers.
const COPY_TO: u32 = 0x19C8;
const COPY_FROM: u32 = 0x1948;
const COPY_SIZE: u32 = 0x194C;
const COPY_CONTROL: u32 = 0x1E20;
const COPY_STATE: u32 = 0x1E28;
const COPY_GO: u32 = 1 << 31 | 1 << 20;
/// One piece, the first, and it's ready.
const COPY_READY: u32 = 1 << 20 | 1 << 12 | 3;
const COPY_MOST: usize = 0x2_0000;
const KEEP_WARM: u32 = 0x197C;
const RECEIVE_STATUS_AT: u32 = 0x1BC0;
const RECEIVE_RING_AT: u32 = 0x1BC4;
const RECEIVE_TAIL: u32 = 0x1BC8;
const RECEIVE_HEAD: u32 = 0x1BCC;
const RECEIVE_CONFIG: u32 = 0x1C00;
const RECEIVE_TAIL_INSIDE: u32 = 0x1C08;
const RECEIVE_FLUSH: u32 = 0x1C10;
const RECEIVE_STATE: u32 = 0x1C44;
const RECEIVE_IDLE: u32 = 1 << 24;
/// On, whatever its queue says, telling the PC, in buffers of 4 KiB (0),
/// after 17 units of 32 microseconds, in a ring of 256 (2 to the 8th).
const RECEIVE_ON: u32 = 1 << 31 | 1 << 2 | 1 << 12 | 0x11 << 4 | 8 << 20;
// The scheduler of the send queues, by its place inside.
const SCHEDULER_MEMORY: u32 = 0xA0_2C00;
const SCHEDULER_LENGTHS: u32 = 0xA0_2C08;
const SCHEDULER_GROUPED: u32 = 0xA0_2E48;
const SCHEDULER_ACTIVE: u32 = 0xA0_2E54;
/// The command queue's, which is queue 0.
const COMMANDS_HEAD: u32 = 0xA0_2C68;
const COMMANDS_STATE: u32 = 0xA0_2D0C;
const COMMANDS_STOPPED: u32 = 1 << 19;
/// Active, to the commands' own way into the card (7), and what else is
/// to be set.
const COMMANDS_RUN: u32 = 0x017F_0000 | 1 << 4 | 1 << 3 | 7;
/// In the scheduler's memory: from the queues' state to the end of it all.
const SCHEDULER_STATE: core::ops::Range<u32> = 0x600..0x81C;
/// 64 at a time, at most.
const COMMANDS_WINDOW: u32 = 64 << 16 | 64;
/// Lengths of what's in each queue: 320 of 2 bytes, for 31 queues.
const LENGTHS_PAGES: u64 = 5;
/// The 8 ways from memory into the card.
const SEND_WAYS: core::ops::Range<u32> = 0..8;
const SEND_WAY_CONFIG: u32 = 0x1D00;
const SEND_WAY_ON: u32 = 1 << 31 | 1 << 3;
const SEND_QUIRKS: u32 = 0x1E98;
const SEND_QUIRK_RETRY: u32 = 1 << 1;
/// Room for the longest command.
const COMMAND_PAGES: u64 = 2;

/// Where each send queue's ring is.
const SEND_QUEUES: usize = 31;
const fn send_ring_at(queue: usize) -> u32 {
    let (first, start) = match queue {
        0..16 => (0, 0x19D0),
        16..20 => (16, 0x1BF0),
        _ => (20, 0x1B20),
    };
    start + 4 * (queue - first) as u32
}
/// 256 entries of 128 bytes.
const SEND_RING_PAGES: u64 = 8;
/// Which sections have arrived: a bit each, and the second processor's in
/// the upper half.
const ARRIVED: u32 = 0x1AF0;

/// Card memory that's only reached with `HIGH_MEMORY` on.
const HIGH: core::ops::RangeInclusive<u32> = 0x4_0000..=0x5_7FFF;

const PAGE: u64 = 4096;
const BUFFERS: usize = 256;
/// The card takes addresses of 36 bits.
const REACH: u64 = 1 << 36;

const MESSAGE_SIZE: u32 = 0x3FFF;
pub const NO_MESSAGE: u32 = 0x5555_0000;
/// Messages start at multiples of this in a buffer.
const MESSAGE_ALIGN: usize = 64;
const MESSAGE_ALIVE: u8 = 1;
const ALIVE_WELL: u16 = 0xCAFE;
const MESSAGE_REFUSED: u8 = 0x02;
const MESSAGE_SETUP_DONE: u8 = 0x04;
const MESSAGE_CALIBRATED: u8 = 0x6B;
/// In a message's number: it's not an answer.
const NOT_AN_ANSWER: u16 = 1 << 15;
// (The setup program's, which have no group.)
const COMMAND_CALIBRATE: (u8, u8) = (0, 0x6A);
const COMMAND_SETTINGS: (u8, u8) = (0, 0x88);
const COMMAND_ANTENNAS: (u8, u8) = (0, 0x98);
const SETUP: &str = "setup";
const DAILY: &str = "daily";
/// How long a search may take, in milliseconds.
const SEARCH: u64 = 20_000;
/// How often it's tried, if its radio is switched on in between.
const ROUNDS: usize = 3;
/// The size of what "alive" says, in the version this firmware speaks: a
/// status and flags, 48 bytes about the first processor, 16 the second.
const ALIVE_SIZE: usize = 68;
/// In "alive": where in the card each processor's report is if it gives up.
const REPORTS_AT: [usize; 2] = [20, 60];
/// In a report, by words: what happened, three words about it, and the last
/// command. The first word says whether there is one.
const REPORTS: [[usize; 5]; 2] = [[1, 7, 8, 9, 23], [1, 6, 7, 8, 13]];

/// `count` pages in a row, zeroed, that the card can reach. Never freed:
/// allocated once.
fn pages(count: u64) -> Result<u64, String> {
    let phys = memory::allocate_contiguous(count).ok_or("no memory for its buffers")?.start_address().as_u64();
    if phys + count * PAGE > REACH {
        return Err(String::from("its buffers are beyond its reach"));
    }
    unsafe { core::ptr::write_bytes(virt(phys), 0, (count * PAGE) as usize) };
    Ok(phys)
}

fn virt(phys: u64) -> *mut u8 {
    (memory::physical_memory_offset().as_u64() + phys) as *mut u8
}

/// Look until `done`, for so long at most, letting others run.
fn wait(milliseconds: u64, mut done: impl FnMut() -> bool) -> bool {
    let until = uptime_nanos() + milliseconds * 1_000_000;
    loop {
        // (In this order, so that being kept from running doesn't count.)
        let late = uptime_nanos() >= until;
        if done() {
            return true;
        }
        if late {
            return false;
        }
        scheduler::yield_now();
    }
}

#[derive(Clone, Copy)]
struct Registers(u64);

impl Registers {
    fn read(self, at: u32) -> u32 {
        unsafe { core::ptr::read_volatile((self.0 + at as u64) as *const u32) }
    }
    fn write(self, at: u32, value: u32) {
        unsafe { core::ptr::write_volatile((self.0 + at as u64) as *mut u32, value) }
    }
    fn change(self, at: u32, clear: u32, set: u32) {
        self.write(at, self.read(at) & !clear | set);
    }

    /// Keep the inside of the card up while `work` uses it.
    fn awake<T>(self, work: impl FnOnce(Inside) -> T) -> Result<T, String> {
        self.change(CONTROL, 0, CONTROL_KEEP_AWAKE);
        pause_micros(2);
        let up = wait(15, || self.read(CONTROL) & (CONTROL_CLOCK_READY | CONTROL_DOZING) == CONTROL_CLOCK_READY);
        let result = if up { Ok(work(Inside(self))) } else { Err(format!("it doesn't wake up (control {:08x})", self.read(CONTROL))) };
        self.change(CONTROL, CONTROL_KEEP_AWAKE, 0);
        result
    }
}

/// The registers further inside, which there are only while it's awake.
#[derive(Clone, Copy)]
struct Inside(Registers);

impl Inside {
    fn read(self, at: u32) -> u32 {
        self.0.write(PERIPHERAL_READ_AT, at & PERIPHERAL_MASK | PERIPHERAL_WHOLE);
        self.0.read(PERIPHERAL_READ)
    }
    fn write(self, at: u32, value: u32) {
        self.0.write(PERIPHERAL_WRITE_AT, at & PERIPHERAL_MASK | PERIPHERAL_WHOLE);
        self.0.write(PERIPHERAL_WRITE, value);
    }
    fn change(self, at: u32, clear: u32, set: u32) {
        self.write(at, self.read(at) & !clear | set);
    }
}

/// What the card has to say: a ring of buffers it fills in order, and a
/// count of those it's done with.
struct Receiver {
    ring: u64,
    status: u64,
    buffers: u64,
    next: usize,
}

pub struct Message {
    pub command: u8,
    pub group: u8,
    pub number: u16,
    pub data: Vec<u8>,
}

impl Receiver {
    fn new() -> Result<Receiver, String> {
        let page = pages(1)?;
        let receiver = Receiver { ring: page, status: page + 2048, buffers: pages(BUFFERS as u64)?, next: 0 };
        for index in 0..BUFFERS {
            let buffer = receiver.buffers + index as u64 * PAGE;
            unsafe { core::ptr::write_volatile((virt(receiver.ring) as *mut u32).add(index), (buffer >> 8) as u32) };
        }
        Ok(receiver)
    }

    /// Forget what a stopped card said.
    fn clear(&mut self) {
        unsafe {
            core::ptr::write_bytes(virt(self.status), 0, 16);
            core::ptr::write_bytes(virt(self.buffers), 0, BUFFERS * PAGE as usize);
        }
        self.next = 0;
    }

    /// Tell the card where it all is, and turn receiving on.
    fn start(&self, registers: Registers) {
        for at in [RECEIVE_CONFIG, RECEIVE_TAIL_INSIDE, RECEIVE_FLUSH, RECEIVE_HEAD, RECEIVE_TAIL] {
            registers.write(at, 0);
        }
        registers.write(RECEIVE_RING_AT, (self.ring >> 8) as u32);
        registers.write(RECEIVE_STATUS_AT, (self.status >> 4) as u32);
        fence(Ordering::SeqCst);
        registers.write(RECEIVE_CONFIG, RECEIVE_ON);
        registers.change(COALESCING, 0xFF, 0x40);
        // It counts them in eights; all of them would look like none.
        registers.write(RECEIVE_TAIL, BUFFERS as u32 - 8);
    }

    /// The messages in the buffers it has filled since the last time, which
    /// it's given back.
    fn take(&mut self, registers: Registers) -> Vec<Message> {
        let mut messages = Vec::new();
        let filled = unsafe { core::ptr::read_volatile(virt(self.status) as *const u16) } as usize % BUFFERS;
        fence(Ordering::SeqCst);
        let before = self.next;
        while self.next != filled {
            let start = virt(self.buffers + self.next as u64 * PAGE);
            let buffer = unsafe { core::slice::from_raw_parts(start, PAGE as usize) };
            read_messages(buffer, &mut messages);
            unsafe { core::ptr::write_bytes(start, 0, PAGE as usize) };
            self.next = (self.next + 1) % BUFFERS;
        }
        if self.next / 8 != before / 8 {
            fence(Ordering::SeqCst);
            // In eights, and never all of them.
            registers.write(RECEIVE_TAIL, (self.next / 8 * 8 + BUFFERS - 8) as u32 % BUFFERS as u32);
        }
        messages
    }
}

/// The messages in a buffer: for each, its length and flags, then a
/// command, its group, a number to match answers with, and the rest.
pub fn read_messages(buffer: &[u8], messages: &mut Vec<Message>) {
    let mut at = 0;
    while let Some(&[a, b, c, d, command, group, low, high]) = buffer.get(at..at + 8) {
        let word = u32::from_le_bytes([a, b, c, d]);
        // The length doesn't count its own word.
        let end = at + 4 + (word & MESSAGE_SIZE) as usize;
        if word == NO_MESSAGE || end < at + 8 || end > buffer.len() {
            break;
        }
        messages.push(Message { command, group, number: u16::from_le_bytes([low, high]), data: buffer[at + 8..end].to_vec() });
        at = end.next_multiple_of(MESSAGE_ALIGN);
    }
}

/// The ring of commands. There's one at a time, so there's one page for it.
struct Commands {
    ring: u64,
    lengths: u64,
    command: u64,
    next: usize,
}

/// The memory the card uses, allocated once however often it's started.
struct Buffers {
    receiver: Receiver,
    keep_warm: u64,
    /// An empty ring for the send queues that aren't used yet.
    send_ring: u64,
    commands: Commands,
    /// What sections are copied through.
    through: u64,
    /// What stays here of the daily program, once it's needed: its
    /// signature and the program, and how many pages that has.
    fetched: Option<(u64, u64, u64)>,
}

impl Buffers {
    fn new() -> Result<Buffers, String> {
        Ok(Buffers {
            receiver: Receiver::new()?,
            keep_warm: pages(1)?,
            send_ring: pages(SEND_RING_PAGES)?,
            commands: Commands { ring: pages(SEND_RING_PAGES)?, lengths: pages(LENGTHS_PAGES)?, command: pages(COMMAND_PAGES)?, next: 0 },
            through: pages((COPY_MOST as u64).div_ceil(PAGE))?,
            fetched: None,
        })
    }
}

struct Card<'a> {
    device: &'a pci::Device,
    registers: Registers,
    name: &'a str,
    revision: u32,
    /// Where the running program's reports are.
    reports: Cell<[u32; 2]>,
}

/// What the setup program found out.
struct Found {
    mac: Mac,
    version: u32,
    radio: Radio,
    /// The settings' section on channels.
    rules: Vec<u8>,
    /// Calibration results, or none if the radio is off.
    calibration: Option<Vec<Vec<u8>>>,
}

/// Start the card with its firmware for setting it up, find out its address
/// and calibrate it; then with the one for daily use, and look for
/// networks. It's stopped again either way.
pub fn start(device: &pci::Device, name: &str, firmware: &Firmware) -> Result<Started, String> {
    device.power_on();
    device.no_link_naps();
    device.no_messages();
    let phys = device.memory_bar(0).ok_or("it has no registers")?;
    let base = memory::map_registers(phys, REGISTERS_SIZE).ok_or_else(|| format!("its registers at {phys:#x} can't be reached"))?;
    device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER | pci::COMMAND_NO_LINE);
    let registers = Registers(base);
    let revision = registers.read(REVISION);
    let card = Card { device, registers, name, revision, reports: Cell::new([0; 2]) };
    if revision == !0 {
        return Err(String::from("it doesn't answer"));
    }
    crate::serial_println!("[wifi]  {}: chip {:x}", name, revision);
    crate::serial_println!("[wifi]  {}: as found: {}", name, card.state());
    let mut buffers = Buffers::new()?;
    for round in 1.. {
        let mut radio_was_off = false;
        let result = card.run(firmware, SETUP, &mut buffers, |own, buffers| card.set_up(firmware, own, buffers));
        radio_was_off |= !card.radio_allowed();
        card.stop();
        if let Some(found) = result? {
            let networks = card.search(firmware, &found, &mut buffers);
            return Ok(Started { mac: found.mac, networks });
        }
        let result = card.run(firmware, DAILY, &mut buffers, |own, _| Ok(own));
        radio_was_off |= !card.radio_allowed();
        card.stop();
        if let Some(mac) = result? {
            return Ok(Started { mac, networks: Err(String::from("only its daily firmware starts")) });
        }
        // Stopped, it still tells how its switch is, if it's ours.
        card.take_over()?;
        let control = card.registers.read(CONTROL);
        // (Not for ever: the switch may read otherwise while it's stopped.)
        if round == ROUNDS || !radio_was_off {
            return Err(format!("none of its firmware starts (control {control:08x})"));
        }
        crate::serial_println!("[wifi]  {}: none of its firmware starts. It's tried again if its radio is switched on (control {:08x})", name, control);
        while !card.radio_allowed() {
            scheduler::Wait::new(&[], Some(uptime_nanos() + 500_000_000)).sleep();
        }
        crate::serial_println!("[wifi]  {}: its radio is on now", name);
    }
    unreachable!()
}

impl Card<'_> {
    /// Start it with one of its programs, and do `work` once that's alive,
    /// with the address it was made with. None if it says nothing.
    fn run<T>(&self, firmware: &Firmware, program: &str, buffers: &mut Buffers, work: impl FnOnce(Mac, &mut Buffers) -> Result<T, String>) -> Result<Option<T>, String> {
        let r = self.registers;
        let revision = self.revision;
        let sections = if program == SETUP { firmware.setup() } else { firmware.daily() };
        self.take_over()?;
        r.change(RESET, 0, RESET_ALL);
        pause(6);
        self.take_over()?;
        self.quiet();
        self.power_up()?;
        if !self.radio_allowed() {
            crate::serial_println!("[wifi]  {}: its radio is switched off, by a key or a switch", self.name);
        }
        r.write(TO_FIRMWARE_CLEAR, TO_FIRMWARE_RADIO_OFF | TO_FIRMWARE_BLOCKED);

        // Which chip and radio it is, for the firmware to go by.
        let radio = firmware.radio;
        let (kind, step, dash) = (radio & 3, radio >> 2 & 3, radio >> 4 & 3);
        r.change(CONFIG, CONFIG_STEP | CONFIG_RADIO | CONFIG_OFF, revision & CONFIG_STEP | kind << 10 | dash << 12 | step << 14);

        buffers.receiver.clear();
        r.awake(|_| buffers.receiver.start(r))?;
        r.awake(|inside| {
            inside.write(SEND_QUEUES_ON, 0);
            r.write(KEEP_WARM, (buffers.keep_warm >> 4) as u32);
            for queue in 0..SEND_QUEUES {
                r.write(send_ring_at(queue), (if queue == 0 { buffers.commands.ring } else { buffers.send_ring } >> 8) as u32);
            }
            inside.change(SEND_CONTROL, 0, SEND_CONTROL_AS_NEEDED);
        })?;
        r.change(SHADOWS, 0, 0x800F_FFFF);

        // It notes what it would interrupt for, though it can't.
        r.write(CAUSES_WANTED, CAUSE_SENT);
        let causes = r.read(CAUSES);
        if causes & CAUSE_HARDWARE_ERROR != 0 {
            return Err(format!("it had an error before its firmware was sent (causes {causes:08x}, {})", self.on_the_bus()));
        }
        let begun = uptime_nanos();
        self.load(firmware, sections, buffers.through)?;
        crate::serial_println!("[wifi]  {}: its {} firmware is in, after {} ms", self.name, program, (uptime_nanos() - begun) / 1_000_000);
        if !self.wait_alive(&mut buffers.receiver)? {
            return Ok(None);
        }
        crate::serial_println!("[wifi]  {}: its {} firmware is alive", self.name, program);
        let own = self.address()?;
        self.open_commands(&mut buffers.commands)?;
        work(own, buffers).map(Some)
    }

    /// With the setup program running: read the settings, and calibrate the
    /// radio if it's on.
    fn set_up(&self, firmware: &Firmware, own: Mac, buffers: &mut Buffers) -> Result<Found, String> {
        let version = self.settings(settings::SECTION_VERSION, buffers)?.ok_or("it has no settings")?;
        let radio = self.settings(settings::SECTION_RADIO, buffers)?.ok_or("it has no settings for its radio")?;
        let radio = Radio::read(&radio, firmware.radio).ok_or("its settings for its radio are cut short")?;
        let given = self.settings(settings::SECTION_ADDRESS, buffers)?.and_then(|section| settings::address(&section));
        let rules = self.settings(settings::SECTION_RULES, buffers)?.unwrap_or_default();
        let version = version.iter().take(4).rev().fold(0u32, |all, byte| all << 8 | *byte as u32);
        crate::serial_println!("[wifi]  {}: settings {:x}: {}", self.name, version, radio.describe());
        let mac = given.unwrap_or(own);

        if !self.radio_allowed() {
            crate::serial_println!("[wifi]  {}: not calibrated: its radio is off", self.name);
            return Ok(Found { mac, version, radio, rules, calibration: None });
        }
        let begun = uptime_nanos();
        let mut heard = Vec::new();
        self.command(COMMAND_ANTENNAS, &(radio.send as u32).to_le_bytes(), buffers, &mut heard)?;
        let [now, on_events] = firmware.calibrate;
        let what = [radio.config(firmware.radio), now, on_events].map(u32::to_le_bytes).concat();
        self.command(COMMAND_CALIBRATE, &what, buffers, &mut heard)?;
        let done = |heard: &[Message]| heard.iter().any(|m| (m.group, m.command) == (0, MESSAGE_SETUP_DONE));
        wait(2000, || {
            heard.extend(buffers.receiver.take(self.registers));
            done(&heard) || self.has_failed()
        });
        let results: Vec<&[u8]> = heard.iter().filter(|m| (m.group, m.command) == (0, MESSAGE_CALIBRATED)).map(|m| &m.data[..]).collect();
        let size: usize = results.iter().map(|result| result.len()).sum();
        if !done(&heard) {
            return Err(format!("its radio isn't calibrated: {} results, {size} bytes (causes {:08x}, {})", results.len(), self.registers.read(CAUSES), self.state()));
        }
        crate::serial_println!(
            "[wifi]  {}: its radio is calibrated, after {} ms: {} results, {} bytes",
            self.name, (uptime_nanos() - begun) / 1_000_000, results.len(), size
        );
        let calibration = daily::calibration(results.into_iter()).map_err(|why| format!("its calibration can't be used: {why}"))?;
        Ok(Found { mac, version, radio, rules, calibration: Some(calibration) })
    }

    /// Start its daily program and look for networks, without the commands
    /// it can't take and doesn't need.
    fn search(&self, firmware: &Firmware, found: &Found, buffers: &mut Buffers) -> Result<Vec<Network>, String> {
        let calibration = found.calibration.as_ref().ok_or("its radio is off")?;
        if !firmware.is_understood() {
            return Err(String::from("its firmware wants commands in another format"));
        }
        let mut without = Vec::new();
        loop {
            let mut failed = None;
            let result = self.run(firmware, DAILY, buffers, |_, buffers| self.search_now(firmware, found, calibration, buffers, &without, &mut failed));
            self.stop();
            match (result, failed) {
                // (Each can be left out once, so this ends.)
                (Err(why), Some(id)) => {
                    crate::serial_println!("[wifi]  {}: {}. It's tried again without that", self.name, why);
                    without.push(id);
                }
                (result, _) => return result?.ok_or_else(|| String::from("its daily firmware doesn't start")),
            }
        }
    }

    /// With the daily program running: tell it all it needs, and search. If
    /// a command fails that isn't needed, it's put in `failed`.
    fn search_now(
        &self, firmware: &Firmware, found: &Found, calibration: &[Vec<u8>], buffers: &mut Buffers,
        without: &[(u8, u8)], failed: &mut Option<(u8, u8)>,
    ) -> Result<Vec<Network>, String> {
        let mut heard = Vec::new();
        let mut tell = |step: Step, buffers: &mut Buffers| {
            if without.contains(&step.id) {
                return Ok(Vec::new());
            }
            let answer = self.command(step.id, &step.data, buffers, &mut heard);
            if answer.is_err() && !step.needed {
                *failed = Some(step.id);
            }
            answer.map_err(|why| format!("{}: {why}", step.what))
        };

        if let Some(sections) = firmware.fetched() {
            let step = self.keep_fetched(sections.map(|section| firmware.data(section)), buffers)?;
            tell(step, buffers)?;
        }
        for step in daily::before_calibration(&found.radio) {
            tell(step, buffers)?;
        }
        for result in calibration {
            tell(Step { what: "its calibration", id: daily::CALIBRATION, data: result.clone(), needed: true }, buffers)?;
        }
        self.registers.write(SEND_TAIL, daily::SEARCH_QUEUE_EMPTY);
        for step in daily::after_calibration(&found.radio, firmware.radio, firmware.calibrate_daily) {
            let id = step.id;
            let answer = tell(step, buffers)?;
            if id == daily::ADD_STATION && !daily::station_added(&answer) {
                return Err(format!("it doesn't take the station for searching: {:02x?}", answer));
            }
        }
        let rules = match Rules::from_settings(&found.rules, found.version) {
            Some(rules) => rules,
            None => {
                let answer = tell(Rules::ask(), buffers)?;
                Rules::from_answer(&answer).ok_or_else(|| format!("it says nothing of channels: {:02x?}", &answer[..answer.len().min(20)]))?
            }
        };
        let steps = daily::search(found.mac, &found.radio, &rules, firmware.channels).ok_or("it may not use any channel here")?;
        let country = rules.country.as_ref().and_then(|letters| core::str::from_utf8(letters).ok()).unwrap_or("not known");
        crate::serial_println!("[wifi]  {}: ready to search. Country: {}", self.name, country);
        let begun = uptime_nanos();
        for step in steps {
            tell(step, buffers)?;
        }

        let (mut networks, mut how, mut frames, mut over) = (Networks::default(), None, 0, None);
        let mut listen = |messages: Vec<Message>| {
            for message in messages {
                match (message.group, message.command) {
                    (0, networks::HOW_HEARD) => how = Heard::read(&message.data),
                    (0, networks::FRAME) => {
                        frames += 1;
                        let network = how.and_then(|how| Network::read(networks::frame(&message.data)?, how));
                        network.into_iter().for_each(|network| networks.add(network));
                    }
                    (group, command) if daily::is_search_over(group, command) => over = Some(daily::search_went_well(&message.data)),
                    _ => {}
                }
            }
            over
        };
        // (Some may have come with the answers.)
        listen(heard);
        let ended = wait(SEARCH, || listen(buffers.receiver.take(self.registers)).is_some() || self.has_failed());
        let took = (uptime_nanos() - begun) / 1_000_000;
        let networks = networks.sorted();
        crate::serial_println!("[wifi]  {}: searched for {} ms: {} frames, {} networks", self.name, took, frames, networks.len());
        match over {
            Some(true) => {}
            // What was found is still worth having.
            _ if !networks.is_empty() => { crate::serial_println!("[wifi]  {}: the search didn't end well{}", self.name, self.report()); }
            Some(false) => return Err(String::from("the search was broken off")),
            None if ended => return Err(format!("it gave up while searching{}", self.report())),
            None => return Err(format!("the search doesn't end ({})", self.state())),
        }
        Ok(networks)
    }

    /// Put the part of the daily program that stays in memory where the
    /// card can fetch it, and where it is in a command. It may be written
    /// to, so it's put there anew each time.
    fn keep_fetched(&self, [signature, program]: [&[u8]; 2], buffers: &mut Buffers) -> Result<Step, String> {
        let count = (program.len() as u64).div_ceil(PAGE).max(1);
        let (first, second, room) = match buffers.fetched {
            Some(places) => places,
            None => *buffers.fetched.insert((pages(1)?, pages(count)?, count)),
        };
        if signature.len() > PAGE as usize || count > room {
            return Err(String::from("the part of its firmware that stays in memory is too big"));
        }
        for (from, to) in [(signature, first), (program, second)] {
            unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), virt(to), from.len()) };
        }
        daily::fetched(first, second, program.len()).map_err(String::from)
    }

    /// What its processors say about giving up, if they have.
    fn report(&self) -> String {
        let r = self.registers;
        let mut all = String::new();
        if !self.has_failed() {
            return all;
        }
        for (at, (processor, places)) in self.reports.get().into_iter().zip(["first", "second"].into_iter().zip(REPORTS)) {
            if at == 0 {
                continue;
            }
            let read = r.awake(|_| {
                r.write(MEMORY_READ_AT, at);
                let mut words = [0; 24];
                words.iter_mut().for_each(|word| *word = r.read(MEMORY_READ));
                words
            });
            if let Ok(words) = read && words[0] != 0 {
                let [what, a, b, c, command] = places.map(|place| words[place]);
                all += &format!("; its {processor} processor: error {what:08x} ({a:08x} {b:08x} {c:08x}), last command {command:08x}");
            }
        }
        all
    }

    /// Its firmware or the card itself has given up.
    fn has_failed(&self) -> bool {
        self.registers.read(CAUSES) & (CAUSE_FIRMWARE_ERROR | CAUSE_HARDWARE_ERROR) != 0
    }

    /// Have the running firmware take commands.
    fn open_commands(&self, commands: &mut Commands) -> Result<(), String> {
        let r = self.registers;
        commands.next = 0;
        r.awake(|inside| {
            let memory = inside.read(SCHEDULER_MEMORY);
            let clear = |from: u32, values: &mut dyn Iterator<Item = u32>| {
                r.write(MEMORY_WRITE_AT, memory + from);
                for value in values {
                    r.write(MEMORY_WRITE, value);
                }
            };
            clear(SCHEDULER_STATE.start, &mut SCHEDULER_STATE.step_by(4).map(|_| 0));
            inside.write(SCHEDULER_LENGTHS, (commands.lengths >> 10) as u32);

            // The command queue, stopped while it's set up.
            inside.write(SCHEDULER_ACTIVE, 0);
            inside.write(COMMANDS_STATE, COMMANDS_STOPPED);
            inside.change(SCHEDULER_GROUPED, 1, 0);
            r.write(SEND_TAIL, 0);
            inside.write(COMMANDS_HEAD, 0);
            clear(SCHEDULER_STATE.start, &mut [0, COMMANDS_WINDOW].into_iter());
            inside.write(COMMANDS_STATE, COMMANDS_RUN);
            inside.write(SCHEDULER_ACTIVE, 1);

            inside.write(SEND_QUEUES_ON, 0xFF);
            for way in SEND_WAYS {
                r.write(SEND_WAY_CONFIG + way * 0x20, SEND_WAY_ON);
            }
            r.change(SEND_QUIRKS, 0, SEND_QUIRK_RETRY);
        })
    }

    /// Give a command and wait for its answer. What else is heard meanwhile
    /// goes to `heard`.
    fn command(&self, (group, command): (u8, u8), data: &[u8], buffers: &mut Buffers, heard: &mut Vec<Message>) -> Result<Vec<u8>, String> {
        let r = self.registers;
        let commands = &mut buffers.commands;
        let number = commands.next as u16;
        let bytes = settings::command((group, command), number, data);
        if bytes.len() > (COMMAND_PAGES * PAGE) as usize {
            return Err(format!("command {group:02x}.{command:02x} is too long: {} bytes", bytes.len()));
        }
        let entry = settings::ring_entry(&settings::pieces(commands.command, bytes.len()));
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), virt(commands.command), bytes.len());
            core::ptr::copy_nonoverlapping(entry.as_ptr(), virt(commands.ring + commands.next as u64 * entry.len() as u64), entry.len());
        }
        fence(Ordering::SeqCst);
        commands.next = (commands.next + 1) % BUFFERS;
        let tail = commands.next as u32;
        let receiver = &mut buffers.receiver;
        let mut answer = None;
        // It's kept awake until it has answered.
        r.awake(|_| {
            r.write(SEND_TAIL, tail);
            wait(2000, || {
                for message in receiver.take(r) {
                    if message.number & NOT_AN_ANSWER == 0 && message.number == number {
                        answer = Some(message);
                    } else {
                        heard.push(message);
                    }
                }
                answer.is_some() || self.has_failed()
            })
        })?;
        match answer {
            Some(answer) if answer.command == command => Ok(answer.data),
            Some(answer) => Err(format!("command {group:02x}.{command:02x} got answer {:02x}: {:02x?}", answer.command, &answer.data[..answer.data.len().min(20)])),
            None => {
                let refused = heard.iter().find(|m| (m.group, m.command) == (0, MESSAGE_REFUSED));
                let why = refused.map(|m| format!(", refused {:02x?}", &m.data[..m.data.len().min(20)])).unwrap_or_default();
                // (Its own report tells more, and there's only so much screen.)
                let report = self.report();
                let state = if report.is_empty() { format!(" ({})", self.state()) } else { report };
                Err(format!("command {group:02x}.{command:02x} got no answer{why}, causes {:08x}{state}", r.read(CAUSES)))
            }
        }
    }

    /// A section of the settings the card was made with, if it has it.
    fn settings(&self, section: u16, buffers: &mut Buffers) -> Result<Option<Vec<u8>>, String> {
        let mut whole = Vec::new();
        while whole.len() < settings::MOST {
            let from = whole.len() as u16;
            let answer = self.command(COMMAND_SETTINGS, &settings::ask_for(section, from), buffers, &mut Vec::new())?;
            let piece = settings::piece(&answer, from).map_err(|why| format!("its settings, section {section}: {why}"))?;
            let Some(piece) = piece else { break };
            whole.extend_from_slice(piece);
            if piece.len() < settings::PIECE as usize {
                break;
            }
        }
        Ok(Some(whole).filter(|whole| !whole.is_empty()))
    }

    fn radio_allowed(&self) -> bool {
        self.registers.read(CONTROL) & CONTROL_RADIO_ALLOWED != 0
    }

    /// The registers that tell most about how it is.
    fn state(&self) -> String {
        let r = self.registers;
        format!(
            "config {:08x}, control {:08x}, reset {:08x}, firmware {:08x} and {:08x}, {}",
            r.read(CONFIG), r.read(CONTROL), r.read(RESET), r.read(FROM_FIRMWARE), r.read(TO_FIRMWARE), self.on_the_bus()
        )
    }

    /// How it fares on the PCI bus.
    fn on_the_bus(&self) -> String {
        let (command, status) = self.device.command_and_status();
        format!("PCI command {command:04x}, status {status:04x}, errors {:04x}", self.device.express_status())
    }

    /// Have it be ours, not the PC's management firmware's.
    fn take_over(&self) -> Result<(), String> {
        let r = self.registers;
        let ours = || {
            r.change(CONFIG, 0, CONFIG_OURS);
            let until = uptime_nanos() + 50_000;
            while r.read(CONFIG) & CONFIG_OURS == 0 {
                if uptime_nanos() >= until {
                    return false;
                }
            }
            r.change(MAILBOX, 0, MAILBOX_SYSTEM_RUNS);
            true
        };
        if ours() {
            return Ok(());
        }
        r.change(LINK_POWER, 0, LINK_POWER_OFF);
        pause(2);
        for _ in 0..10 {
            r.change(CONFIG, 0, CONFIG_ASK);
            if wait(150, ours) {
                return Ok(());
            }
            wait(25, || false);
        }
        Err(format!("the PC's management firmware won't let go of it (config {:08x})", r.read(CONFIG)))
    }

    /// No interrupts, and none waiting.
    fn quiet(&self) {
        self.registers.write(CAUSES_WANTED, 0);
        self.registers.write(CAUSES, !0);
        self.registers.write(FLOW_CAUSES, !0);
    }

    fn power_up(&self) -> Result<(), String> {
        let r = self.registers;
        // Known troubles with the link's lightest sleep, and under load.
        r.change(LINK_QUIRKS, 0, LINK_QUIRK_NO_L0S);
        r.change(FLOW_WAIT, 0, 0xFFFF_0000);
        r.change(CONFIG, 0, CONFIG_WAKE_LINK);
        r.change(LINK, 0, LINK_NO_L0S);
        r.change(CONTROL, 0, CONTROL_START);
        pause_micros(2);
        if !wait(25, || r.read(CONTROL) & CONTROL_CLOCK_READY != 0) {
            return Err(format!("its clocks don't start (control {:08x})", r.read(CONTROL)));
        }
        Ok(())
    }

    fn load(&self, firmware: &Firmware, sections: [&[Section]; 2], through: u64) -> Result<(), String> {
        let r = self.registers;
        r.awake(|inside| {
            inside.write(RESUME_NOTE, 0x0101_0101);
            inside.write(RELEASE_PROCESSOR, RELEASE_PROCESSOR_NOW);
        })?;
        for (processor, sections) in sections.into_iter().enumerate() {
            let shift = processor * 16;
            for (index, section) in sections.iter().enumerate() {
                self.copy(section, firmware.data(section), through)
                    .map_err(|why| format!("section {} for processor {} didn't arrive: {why}", index + 1, processor + 1))?;
                // Bits for this section and those before.
                let arrived = (1u32 << (index + 1)) - 1;
                r.awake(|_| r.change(ARRIVED, 0, arrived << shift))?;
            }
            r.write(CAUSES_WANTED, CAUSE_SENT | CAUSE_RECEIVED | CAUSE_ALIVE | CAUSE_FIRMWARE_ERROR | CAUSE_HARDWARE_ERROR | CAUSES_OTHER);
            r.awake(|_| r.write(ARRIVED, if processor == 0 { 0xFFFF } else { !0 }))?;
        }
        Ok(())
    }

    /// Copy a section into the card, by way of the pages at `through`.
    fn copy(&self, section: &Section, data: &[u8], through: u64) -> Result<(), String> {
        let r = self.registers;
        for (index, piece) in data.chunks(COPY_MOST).enumerate() {
            let to = section.address + (index * COPY_MOST) as u32;
            let high = HIGH.contains(&to);
            unsafe { core::ptr::copy_nonoverlapping(piece.as_ptr(), virt(through), piece.len()) };
            fence(Ordering::SeqCst);
            r.write(FLOW_CAUSES, !0);
            r.write(CAUSES, CAUSE_SENT);
            r.awake(|inside| {
                if high {
                    inside.change(HIGH_MEMORY, 0, 1);
                }
                r.write(COPY_CONTROL, 0);
                r.write(COPY_TO, to);
                r.write(COPY_FROM, through as u32);
                r.write(COPY_SIZE, ((through >> 32) as u32) << 28 | piece.len() as u32);
                r.write(COPY_STATE, COPY_READY);
                r.write(COPY_CONTROL, COPY_GO);
            })?;
            let done = wait(5000, || r.read(CAUSES) & (CAUSE_SENT | CAUSE_HARDWARE_ERROR) != 0);
            if high {
                r.awake(|inside| inside.change(HIGH_MEMORY, 1, 0))?;
            }
            let causes = r.read(CAUSES);
            if !done || causes & CAUSE_HARDWARE_ERROR != 0 {
                return Err(format!("stopped at {to:#x} (causes {causes:08x}, {:08x}, {})", r.read(FLOW_CAUSES), self.on_the_bus()));
            }
        }
        Ok(())
    }

    /// Whether the firmware says it's alive. If not, what there is to know
    /// is logged.
    fn wait_alive(&self, receiver: &mut Receiver) -> Result<bool, String> {
        let r = self.registers;
        let mut answer = None;
        wait(2000, || {
            for message in receiver.take(r) {
                if (message.group, message.command) == (0, MESSAGE_ALIVE) {
                    answer = Some(message.data);
                } else {
                    crate::serial_println!("[wifi]  {}: message {:02x}.{:02x}, {} bytes", self.name, message.group, message.command, message.data.len());
                }
            }
            answer.is_some() || self.has_failed()
        });
        let status = answer.as_ref().and_then(|data| Some(u16::from_le_bytes(data.get(..2)?.try_into().ok()?)));
        match (answer, status) {
            (Some(data), Some(ALIVE_WELL)) => {
                if data.len() != ALIVE_SIZE {
                    crate::serial_println!("[wifi]  {}: it says so in {} bytes, not {}", self.name, data.len(), ALIVE_SIZE);
                }
                let word = |at: usize| data.get(at..at + 4).map_or(0, |bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                self.reports.set(if data.len() == ALIVE_SIZE { REPORTS_AT.map(word) } else { [0; 2] });
                Ok(true)
            }
            (Some(_), status) => Err(format!("its firmware started but isn't well (status {:04x})", status.unwrap_or(0))),
            (None, _) => {
                let causes = r.read(CAUSES);
                let state = self.state();
                let inside = r.awake(|inside| {
                    [inside.read(PROCESSOR_1_STATUS), inside.read(PROCESSOR_2_STATUS), r.read(ARRIVED), r.read(RECEIVE_CONFIG), r.read(RECEIVE_STATE), r.read(RECEIVE_HEAD)]
                });
                let [first, second, arrived, config, receiving, head] = inside.unwrap_or([!0; 6]);
                crate::serial_println!("[wifi]  {}: it doesn't start (causes {:08x}, processors {:08x} and {:08x})", self.name, causes, first, second);
                crate::serial_println!("[wifi]  {}: {}", self.name, state);
                crate::serial_println!("[wifi]  {}: sections {:08x}, receiving {:08x} {:08x} {:08x}", self.name, arrived, config, receiving, head);
                Ok(false)
            }
        }
    }

    /// The address it was made with, which it keeps backwards.
    fn address(&self) -> Result<Mac, String> {
        let (low, high) = self.registers.awake(|inside| (inside.read(ADDRESS_LOW), inside.read(ADDRESS_HIGH)))?;
        let ([a, b, c, d], [_, _, e, f]) = (low.to_be_bytes(), high.to_be_bytes());
        let mac = [a, b, c, d, e, f];
        if mac == [0; 6] || mac[0] & 1 != 0 {
            return Err(format!("it has no address of its own ({low:08x} {high:08x})"));
        }
        Ok(mac)
    }

    /// Stop it: it writes nothing more to memory.
    fn stop(&self) {
        let r = self.registers;
        self.quiet();
        let _ = r.awake(|inside| {
            inside.write(SEND_QUEUES_ON, 0);
            r.write(COPY_CONTROL, 0);
            r.write(RECEIVE_CONFIG, 0);
        });
        wait(10, || r.read(RECEIVE_STATE) & RECEIVE_IDLE != 0);
        r.change(RESET, 0, RESET_STOP_DMA);
        wait(10, || r.read(RESET) & RESET_DMA_STOPPED != 0);
        r.change(RESET, 0, RESET_ALL);
        pause(6);
        r.change(CONTROL, CONTROL_START, 0);
        self.quiet();
    }
}
