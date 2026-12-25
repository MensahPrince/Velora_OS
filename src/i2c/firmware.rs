// ============================================================
// i2c/firmware.rs
// What the firmware's tables say about the touchpads and the like on the
// board: which bus each is on, at which address, and by which pin it tells
// that it has something to say (Microsoft's "HID over I2C protocol
// specification", chapter 13, and the ACPI specification).
// ============================================================

use super::pins::Pin;
use crate::aml::resources::{self, Resource};
use crate::aml::{self, buffer, Machine, Node, Outcome, Programs, Value};
use crate::{board, pci};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

/// Counts of the controller's clock, for its registers.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub up: u32,
    pub down: u32,
    pub hold: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    pub name: String,
    /// Where its registers are.
    pub registers: u64,
    /// With Intel's own registers beside it.
    pub intel: bool,
    /// How many million times a second it counts.
    pub clock: u32,
}

/// A device that speaks HID over I2C.
pub struct Found {
    pub name: String,
    pub controller: Controller,
    pub timing: Option<Timing>,
    pub address: u16,
    pub speed: u32,
    /// Which of its registers has its description.
    pub register: u16,
    pub pin: Option<Pin>,
}

/// Everything on the board that speaks HID over I2C. What was odd goes to the
/// log.
pub fn look() -> Vec<Found> {
    let _turn = board::take_turn();
    let Some(mut programs) = board::programs("[touch]") else { return Vec::new() };
    let mut found = Vec::new();
    let mut started = Vec::new();
    let mut absent = 0;
    for device in programs.devices() {
        if !["PNP0C50", "ACPI0C50"].iter().any(|kind| programs.is_a(device, b"_CID", kind) || programs.is_a(device, b"_HID", kind)) {
            continue;
        }
        let path = programs.path(device);
        match read(&mut programs, &mut started, device) {
            Ok(Some(one)) => found.push(one),
            // Common: one table serves several models.
            Ok(None) => absent += 1,
            Err(why) => {
                crate::serial_println!("[touch] {}: {}", path, why);
            }
        }
    }
    if found.is_empty() {
        crate::serial_println!("[touch] nothing on the board's I2C buses ({} described, but not in this PC)", absent);
    }
    found
}

/// Give it power, if that's up to the system.
fn power<M: Machine>(programs: &mut Programs<M>, device: Node) {
    for supply in programs.named(device, b"_PR0") {
        if programs.number(supply, b"_STA") != Some(1)
            && let Some(Err(why)) = programs.ask(supply, b"_ON_", &[])
        {
            crate::serial_println!("[touch] {}", why);
        }
    }
    if let Some(Err(why)) = programs.ask(device, b"_PS0", &[]) {
        crate::serial_println!("[touch] {}", why);
    }
}

fn read<M: Machine>(programs: &mut Programs<M>, started: &mut Vec<Node>, device: Node) -> Outcome<Option<Found>> {
    if !board::start(programs, started, device) {
        return Ok(None);
    }
    let uses = programs.bytes(device, b"_CRS").ok_or("it doesn't say what it uses")?;
    let uses = resources::read(&uses);
    let (address, speed, on) = uses.iter().find_map(|resource| match resource {
        Resource::I2c { address, speed, controller } => Some((*address, *speed, controller.clone())),
        _ => None,
    }).ok_or("it isn't on an I2C bus")?;
    let bus = programs.node(device, &on).ok_or_else(|| format!("its bus, {on}, isn't there"))?;
    if !board::start(programs, started, bus) {
        return Err(format!("its bus, {on}, is switched off"));
    }
    power(programs, bus);
    let controller = controller(programs, bus)?;
    power(programs, device);
    let register = description_register(programs, device)?;
    let pin = uses.iter().find_map(|resource| match resource {
        Resource::Pin { number, low, controller, .. } => Some((*number, *low, controller.clone())),
        _ => None,
    });
    let pin = match pin {
        Some((number, low, on)) => programs.node(device, &on).and_then(|pins| {
            let mut kind = |name| programs.ask(pins, name, &[]).and_then(|value| aml::identity(&value.ok()?));
            let kind = kind(b"_HID").unwrap_or_default();
            let blocks: Vec<u64> = resources::read(&programs.bytes(pins, b"_CRS")?).into_iter().filter_map(|resource| match resource {
                Resource::Memory { start, .. } => Some(start),
                _ => None,
            }).collect();
            Pin::new(&kind, &blocks, number, low)
        }),
        None => None,
    };
    // The firmware's own timing, as Windows takes it.
    let fast = speed >= 400_000;
    let timing = programs.numbers(bus, if fast { b"FMCN" } else { b"SSCN" }).and_then(|numbers| match numbers[..] {
        [up, down, hold, ..] if up > 0 && down > 0 => Some(Timing { up: up as u32 & 0xFFFF, down: down as u32 & 0xFFFF, hold: hold as u32 & 0xFFFF }),
        _ => None,
    });
    let name = programs.ask(device, b"_HID", &[]).and_then(|value| aml::identity(&value.ok()?)).unwrap_or_else(|| programs.path(device));
    Ok(Some(Found { name, controller, timing, address, speed, register, pin }))
}

/// Which register has the description: the one thing that only a method
/// tells.
fn description_register<M: Machine>(programs: &mut Programs<M>, device: Node) -> Outcome<u16> {
    /// 3cdff6f7-4267-4555-ad05-b30a3d8938de, as it's stored.
    const HID_OVER_I2C: [u8; 16] = [0xF7, 0xF6, 0xDF, 0x3C, 0x67, 0x42, 0x55, 0x45, 0xAD, 0x05, 0xB3, 0x0A, 0x3D, 0x89, 0x38, 0xDE];
    const REVISION: u64 = 1;
    const REGISTER: u64 = 1;
    let nothing = Value::Package(Rc::new(RefCell::new(Vec::new())));
    let answer = programs.ask(device, b"_DSM", &[buffer(&HID_OVER_I2C), Value::Integer(REVISION), Value::Integer(REGISTER), nothing]);
    let answer = answer.ok_or("it doesn't say where its description is")??;
    match answer {
        Value::Integer(register) => Ok(register as u16),
        _ => Err(String::from("it says something else than where its description is")),
    }
}

fn controller<M: Machine>(programs: &mut Programs<M>, node: Node) -> Outcome<Controller> {
    let name = programs.path(node);
    let kind = programs.ask(node, b"_HID", &[]).and_then(|value| aml::identity(&value.ok()?)).unwrap_or_default();
    // Its place on the PCI bus; or, if that's hidden, its memory.
    if programs.own(node, b"_ADR").is_some() {
        let place = programs.pci_address(node)?;
        let (bus, slot, function, _) = board::pci_register(place)?;
        let device = pci::scan().into_iter().find(|device| (device.bus, device.slot, device.function) == (bus, slot, function));
        if let Some(device) = device {
            device.power_on();
            device.enable(pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER | pci::COMMAND_NO_LINE);
            let registers = device.memory_bar(0).ok_or_else(|| format!("its bus, {name}, has no registers"))?;
            crate::serial_println!("[touch] {} is {:02x}:{:02x}.{}, {:04x}:{:04x}", name, bus, slot, function, device.vendor, device.device);
            return Ok(Controller { name, registers, intel: device.vendor == 0x8086, clock: clock(device.device) });
        }
    }
    let memory = programs.bytes(node, b"_CRS").and_then(|uses| resources::read(&uses).into_iter().find_map(|resource| match resource {
        Resource::Memory { start, .. } if start != 0 => Some(start),
        _ => None,
    }));
    let registers = memory.ok_or_else(|| format!("its bus, {name} ({kind}), has no registers"))?;
    crate::serial_println!("[touch] {} is {}, at {:#x}", name, kind, registers);
    // (Intel's have names of their own there, INT34xx.)
    Ok(Controller { name, registers, intel: kind.starts_with("INT"), clock: 133 })
}

/// How many million times a second Intel's controllers count, by their PCI
/// numbers: it differs with the generation.
fn clock(device: u16) -> u32 {
    match device {
        0x02C5..=0x02EB | 0x06E8..=0x06EB | 0x9DC5..=0x9DEB | 0xA368..=0xA36B => 216,
        0x9D60..=0x9D65 | 0xA0C5..=0xA0EB | 0xA160..=0xA162 | 0xA2E0..=0xA2E3 | 0xA3E0..=0xA3E3 => 120,
        0x4B44..=0x4D7B | 0x6E4C..=0x6E7B | 0xA850..=0xA87B | 0xD350..=0xD37B | 0xE350..=0xE47B => 100,
        _ => 133,
    }
}
