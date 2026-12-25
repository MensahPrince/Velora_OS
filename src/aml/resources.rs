// ============================================================
// aml/resources.rs
// What a device uses, as `_CRS` lists it (the ACPI specification, 6.4):
// memory, interrupts, pins, and its place on a bus such as I2C.
// ============================================================

use alloc::string::String;
use alloc::vec::Vec;

/// The items of a list, each with its head, up to its end or to where it
/// stops making sense.
pub fn items(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    const END: u8 = 0x0F;
    let mut rest = list;
    core::iter::from_fn(move || {
        let head = *rest.first()?;
        let length = if head & 0x80 != 0 {
            3 + u16::from_le_bytes([*rest.get(1)?, *rest.get(2)?]) as usize
        } else if head >> 3 & 0xF == END {
            return None;
        } else {
            1 + (head & 7) as usize
        };
        let item = rest.get(..length)?;
        rest = &rest[length..];
        Some(item)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resource {
    Memory { start: u64, length: u64 },
    /// The first of some ports.
    Port(u16),
    /// Its place on an I2C bus: the address, how many bits a second, and the
    /// controller's name.
    I2c { address: u16, speed: u32, controller: String },
    /// A pin by which it interrupts: the number, whether by its level, whether
    /// that's a low one, and the name of what has the pin.
    Pin { number: u16, level: bool, low: bool, controller: String },
    Interrupt(u32),
}

fn number(item: &[u8], at: usize, bytes: usize) -> Option<u64> {
    Some(item.get(at..at + bytes)?.iter().rev().fold(0, |sum, byte| sum << 8 | *byte as u64))
}

fn name(item: &[u8], at: usize) -> String {
    item.get(at..).unwrap_or(&[]).iter().take_while(|byte| **byte != 0).map(|&byte| byte as char).collect()
}

pub fn read(list: &[u8]) -> Vec<Resource> {
    items(list).filter_map(resource).collect()
}

fn resource(item: &[u8]) -> Option<Resource> {
    /// (These two have their length in the lowest bits.)
    const PORTS: u8 = 0x47;
    const FIXED_PORTS: u8 = 0x4B;
    const MEMORY_32: u8 = 0x85;
    const FIXED_MEMORY_32: u8 = 0x86;
    const INTERRUPT: u8 = 0x89;
    const PIN: u8 = 0x8C;
    const SERIAL_BUS: u8 = 0x8E;
    /// Addresses in general, of 32 and 64 bits.
    const ADDRESS_32: u8 = 0x87;
    const ADDRESS_64: u8 = 0x8A;
    Some(match item[0] {
        PORTS => Resource::Port(number(item, 2, 2)? as u16),
        FIXED_PORTS => Resource::Port(number(item, 1, 2)? as u16),
        MEMORY_32 => Resource::Memory { start: number(item, 4, 4)?, length: number(item, 16, 4)? },
        FIXED_MEMORY_32 => Resource::Memory { start: number(item, 4, 4)?, length: number(item, 8, 4)? },
        ADDRESS_32 if item.get(3) == Some(&0) => Resource::Memory { start: number(item, 10, 4)?, length: number(item, 22, 4)? },
        ADDRESS_64 if item.get(3) == Some(&0) => Resource::Memory { start: number(item, 14, 8)?, length: number(item, 38, 8)? },
        INTERRUPT if *item.get(4)? > 0 => Resource::Interrupt(number(item, 5, 4)? as u32),
        PIN => {
            const INTERRUPTS: u8 = 0;
            if *item.get(4)? != INTERRUPTS {
                return None;
            }
            let how = number(item, 7, 2)?;
            let (pins, source) = (number(item, 14, 2)? as usize, number(item, 17, 2)? as usize);
            Resource::Pin { number: number(item, pins, 2)? as u16, level: how & 1 == 0, low: how >> 1 & 3 == 1, controller: name(item, source) }
        }
        SERIAL_BUS => {
            const I2C: u8 = 1;
            if *item.get(5)? != I2C {
                return None;
            }
            let own = number(item, 10, 2)? as usize;
            Resource::I2c { speed: number(item, 12, 4)? as u32, address: number(item, 16, 2)? as u16, controller: name(item, 12 + own) }
        }
        _ => return None,
    })
}
