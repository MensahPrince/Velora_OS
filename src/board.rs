// ============================================================
// board.rs
// This PC, as the firmware's programs (aml.rs) see it: its memory, ports, PCI
// devices and embedded controller (ec.rs). For the drivers that have to ask
// them: src/i2c, src/battery.rs.
// ============================================================

use crate::aml::{self, Machine, Node, Outcome, Programs};
use crate::ec::{Controller, Wires};
use crate::scheduler::Wait;
use crate::time::uptime_nanos;
use crate::{acpi, memory, pci};
use alloc::format;
use alloc::vec::Vec;
use spin::{Mutex, MutexGuard};
use x86_64::instructions::interrupts::without_interrupts;
use x86_64::instructions::port::Port;

/// The firmware's programs nest deeply, so whoever runs them needs more room
/// than others: about 100 KiB at the depth where aml.rs gives up.
pub const ROOM: usize = 512 * 1024;

/// They expect to be alone with the PC.
static TURN: Mutex<()> = Mutex::new(());

/// Wait until nobody else runs the firmware's programs. It's this thread's turn
/// for as long as it keeps what it gets.
pub fn take_turn() -> MutexGuard<'static, ()> {
    loop {
        if let Some(turn) = TURN.try_lock() {
            return turn;
        }
        pause(20_000);
    }
}

pub fn pause(microseconds: u64) {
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

/// The programs in the firmware's tables, if there are any. What's odd in them
/// goes to the log.
pub fn programs(log: &str) -> Option<Programs<Board>> {
    let tables = acpi::programs();
    if tables.is_empty() {
        return None;
    }
    let programs = Programs::new(Board::default(), tables.iter().map(|table| &table[..]));
    for complaint in &programs.complaints {
        crate::serial_println!("{} the firmware's {}", log, complaint);
    }
    Some(programs)
}

/// This PC, for the programs.
#[derive(Default)]
pub struct Board {
    controller: Option<Controller<Ports>>,
}

impl Board {
    /// From here on, the embedded controller can be asked.
    pub fn connect(&mut self, data: u16, command: u16) {
        self.controller = Some(Controller::new(Ports { data: Port::new(data), command: Port::new(command), since: 0 }));
    }

    /// Bytes that the embedded controller has.
    fn controller(&mut self, address: u64, bits: u32) -> Outcome<(&mut Controller<Ports>, u8)> {
        let last = address + bits as u64 / 8 - 1;
        let first = u8::try_from(last).map(|_| address as u8).map_err(|_| "beyond the embedded controller's end")?;
        Ok((self.controller.as_mut().ok_or("the embedded controller isn't to be asked now")?, first))
    }
}

/// The embedded controller's two.
struct Ports {
    data: Port<u8>,
    command: Port<u8>,
    since: u64,
}

impl Wires for Ports {
    fn status(&mut self) -> u8 {
        unsafe { self.command.read() }
    }
    fn command(&mut self, value: u8) {
        unsafe { self.command.write(value) }
    }
    fn read(&mut self) -> u8 {
        unsafe { self.data.read() }
    }
    fn write(&mut self, value: u8) {
        unsafe { self.data.write(value) }
    }
    fn begin(&mut self) {
        self.since = uptime_nanos();
    }
    fn wait(&mut self) -> bool {
        // It mostly takes some microseconds. If it's longer, others may run.
        let waited = uptime_nanos() - self.since;
        pause(if waited < 1_000_000 { 5 } else { 1000 });
        waited < 100_000_000
    }
}

impl Machine for Board {
    fn read(&mut self, space: u8, address: u64, bits: u32) -> Outcome<u64> {
        match space {
            aml::MEMORY => {
                let at = memory::map_registers(address, bits as u64 / 8).ok_or("memory out of reach")?;
                Ok(unsafe {
                    match bits {
                        8 => (at as *const u8).read_volatile() as u64,
                        16 => (at as *const u16).read_unaligned() as u64,
                        32 => (at as *const u32).read_unaligned() as u64,
                        _ => (at as *const u64).read_unaligned(),
                    }
                })
            }
            aml::PORTS => {
                let port = u16::try_from(address).map_err(|_| "a port that can't be")?;
                Ok(unsafe {
                    match bits {
                        8 => Port::<u8>::new(port).read() as u64,
                        16 => Port::<u16>::new(port).read() as u64,
                        _ => Port::<u32>::new(port).read() as u64,
                    }
                })
            }
            aml::PCI => {
                let (bus, slot, function, register) = pci_register(address)?;
                let word = pci::read32(bus, slot, function, register) as u64 >> (register as u32 % 4 * 8);
                Ok(if bits >= 32 { word } else { word & ((1 << bits) - 1) })
            }
            aml::EMBEDDED => {
                let (controller, first) = self.controller(address, bits)?;
                (0..bits / 8).try_fold(0, |value, at| Ok(value | (controller.read(first + at as u8)? as u64) << (at * 8)))
            }
            other => Err(format!("an address space there's no driver for ({other})")),
        }
    }

    fn write(&mut self, space: u8, address: u64, bits: u32, value: u64) -> Outcome<()> {
        match space {
            aml::MEMORY => {
                let at = memory::map_registers(address, bits as u64 / 8).ok_or("memory out of reach")?;
                unsafe {
                    match bits {
                        8 => (at as *mut u8).write_volatile(value as u8),
                        16 => (at as *mut u16).write_unaligned(value as u16),
                        32 => (at as *mut u32).write_unaligned(value as u32),
                        _ => (at as *mut u64).write_unaligned(value),
                    }
                }
            }
            aml::PORTS => {
                let port = u16::try_from(address).map_err(|_| "a port that can't be")?;
                unsafe {
                    match bits {
                        8 => Port::<u8>::new(port).write(value as u8),
                        16 => Port::<u16>::new(port).write(value as u16),
                        _ => Port::<u32>::new(port).write(value as u32),
                    }
                }
            }
            aml::PCI => {
                let (bus, slot, function, register) = pci_register(address)?;
                without_interrupts(|| {
                    let shift = register as u32 % 4 * 8;
                    let mask = if bits >= 32 { !0 } else { ((1u32 << bits) - 1) << shift };
                    let kept = if mask == !0 { 0 } else { pci::read32(bus, slot, function, register) & !mask };
                    pci::write32(bus, slot, function, register, kept | (value as u32) << shift & mask);
                });
            }
            aml::EMBEDDED => {
                let (controller, first) = self.controller(address, bits)?;
                for at in 0..bits / 8 {
                    controller.write(first + at as u8, (value >> (at * 8)) as u8)?;
                }
            }
            other => return Err(format!("an address space there's no driver for ({other})")),
        }
        Ok(())
    }

    fn pause(&mut self, microseconds: u64) {
        pause(microseconds.max(1));
    }

    fn clock(&mut self) -> u64 {
        uptime_nanos() / 100
    }
}

pub fn pci_register(address: u64) -> Outcome<(u8, u8, u8, u8)> {
    let register = u8::try_from(address & 0xFFFF).map_err(|_| "a PCI register out of reach")?;
    Ok(((address >> 24) as u8, (address >> 19 & 0x1F) as u8, (address >> 16 & 7) as u8, register))
}

/// Have the devices on the way to `device` start, as an operating system
/// does for all. Whether it's there.
pub fn start<M: Machine>(programs: &mut Programs<M>, started: &mut Vec<Node>, device: Node) -> bool {
    let mut way = programs.way_to(device);
    way.insert(0, 0);
    for at in way {
        const PRESENT: u64 = 1;
        const WORKS: u64 = 1 << 3;
        // (One that isn't there may still have others in it that are.)
        let there = match programs.ask(at, b"_STA", &[]) {
            Some(Ok(value)) => aml::integer(&value).unwrap_or(0),
            Some(Err(why)) => {
                crate::serial_println!("[acpi]  {}", why);
                0
            }
            None => !0,
        };
        if there & (PRESENT | WORKS) == 0 || at == device && there & PRESENT == 0 {
            return false;
        }
        if there & PRESENT != 0 && !started.contains(&at) {
            started.push(at);
            if let Some(Err(why)) = programs.ask(at, b"_INI", &[]) {
                crate::serial_println!("[acpi]  {}", why);
            }
        }
    }
    true
}
