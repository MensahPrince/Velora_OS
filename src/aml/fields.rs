// ============================================================
// aml/fields.rs
// Parts of registers and of buffers that have names in the ACPI tables, of
// any number of bits at any place (the ACPI specification, 19.6.48). A
// register is read and written whole, in the width that its description
// asks for.
// ============================================================

use super::*;

#[derive(Clone)]
pub struct Region {
    pub space: u8,
    pub start: u64,
    pub length: u64,
    /// For PCI: which device's.
    pub device: Option<u64>,
}

#[derive(Clone)]
pub enum Source {
    Region(Node),
    /// One register says which other one is meant: both are fields.
    Index { index: Node, data: Node },
    /// Only there while another field has this value.
    Bank { region: Node, bank: Node, value: u64 },
}

#[derive(Clone)]
pub struct Field {
    pub source: Source,
    pub bit: u64,
    pub bits: u64,
    /// How much is read or written at a time: 8, 16, 32 or 64 bits.
    pub width: u64,
    /// What to put around it: 0 for what was there, 1 for ones, 2 for zeros.
    pub around: u8,
}

/// Some bits of a buffer.
#[derive(Clone)]
pub struct Part {
    pub bytes: Bytes,
    pub bit: usize,
    pub bits: usize,
    /// It was made by `CreateField`, and gives bytes, not a number.
    pub always_bytes: bool,
}

fn ones(bits: u64) -> u64 {
    if bits >= 64 { !0 } else { (1 << bits) - 1 }
}

/// Copy `count` bits.
fn copy_bits(from: &[u8], from_bit: usize, to: &mut [u8], to_bit: usize, count: usize) {
    for i in 0..count {
        let bit = from.get((from_bit + i) / 8).is_some_and(|byte| byte >> ((from_bit + i) % 8) & 1 != 0);
        if let Some(byte) = to.get_mut((to_bit + i) / 8) {
            let mask = 1 << ((to_bit + i) % 8);
            *byte = if bit { *byte | mask } else { *byte & !mask };
        }
    }
}

impl<M: Machine> Programs<M> {
    fn number_width(&self) -> u64 {
        if self.wide { 64 } else { 32 }
    }

    /// Bytes from a field: a number, if it's small enough for one.
    fn as_read(&self, bytes: Vec<u8>, bits: u64, always_bytes: bool) -> Value {
        if bits > self.number_width() || always_bytes {
            return buffer(&bytes);
        }
        Value::Integer(bytes.iter().rev().fold(0, |sum, byte| sum << 8 | *byte as u64))
    }

    /// The bytes of what's to be written to a field.
    fn to_write(&mut self, value: &Value) -> Outcome<Vec<u8>> {
        Ok(match value {
            Value::Buffer(bytes) | Value::Text(bytes) => bytes.borrow().clone(),
            value => self.integer(value)?.to_le_bytes().to_vec(),
        })
    }

    pub(super) fn read_part(&mut self, part: &Part) -> Value {
        let mut bytes = alloc::vec![0; part.bits.div_ceil(8)];
        copy_bits(&part.bytes.borrow(), part.bit, &mut bytes, 0, part.bits);
        self.as_read(bytes, part.bits as u64, part.always_bytes)
    }

    pub(super) fn write_part(&mut self, part: &Part, value: &Value) -> Outcome<()> {
        let bytes = self.to_write(value)?;
        copy_bits(&bytes, 0, &mut part.bytes.borrow_mut(), part.bit, part.bits);
        Ok(())
    }

    /// Read or write the unit of a field that begins at bit `at`.
    fn unit(&mut self, field: &Field, at: u64, write: Option<u64>) -> Outcome<u64> {
        self.step()?;
        let region = match field.source {
            Source::Index { index, data } => {
                self.store_in(index, &Value::Integer(at / 8))?;
                return match write {
                    Some(value) => self.store_in(data, &Value::Integer(value)).map(|()| 0),
                    None => {
                        let value = self.value_of(data, &[])?;
                        self.integer(&value)
                    }
                };
            }
            Source::Bank { region, bank, value } => {
                self.store_in(bank, &Value::Integer(value))?;
                region
            }
            Source::Region(region) => region,
        };
        let Object::Region(Region { space, start, length, device }) = self.entries[region].object.clone() else {
            return Err(String::from("a field of something that has none"));
        };
        if at / 8 >= length {
            return Err(format!("{}: beyond its end", self.path(region)));
        }
        let mut address = start.wrapping_add(at / 8);
        if space == PCI {
            let device = match device {
                Some(device) => device,
                None => {
                    let device = self.pci_address(region)?;
                    self.entries[region].object = Object::Region(Region { space, start, length, device: Some(device) });
                    device
                }
            };
            address = device | address & 0xFFFF;
        }
        match write {
            Some(value) => self.machine.write(space, address, field.width as u32, value).map(|()| 0),
            None => self.machine.read(space, address, field.width as u32),
        }
        .map_err(|why| format!("{}: {why}", self.path(region)))
    }

    pub(super) fn read_field(&mut self, field: &Field) -> Outcome<Value> {
        if field.bits.div_ceil(8) > LARGEST {
            return Err(String::from("a field that's too large"));
        }
        let mut bytes = alloc::vec![0; field.bits.div_ceil(8) as usize];
        let end = field.bit + field.bits;
        let mut at = field.bit / field.width * field.width;
        while at < end {
            let unit = self.unit(field, at, None)?.to_le_bytes();
            let (first, last) = (at.max(field.bit), (at + field.width).min(end));
            copy_bits(&unit, (first - at) as usize, &mut bytes, (first - field.bit) as usize, (last - first) as usize);
            at += field.width;
        }
        Ok(self.as_read(bytes, field.bits, false))
    }

    pub(super) fn write_field(&mut self, field: &Field, value: &Value) -> Outcome<()> {
        let bytes = self.to_write(value)?;
        let end = field.bit + field.bits;
        let mut at = field.bit / field.width * field.width;
        while at < end {
            let (first, last) = (at.max(field.bit), (at + field.width).min(end));
            let whole = last - first == field.width;
            let mut unit = match field.around {
                _ if whole => 0,
                0 => self.unit(field, at, None)?,
                1 => ones(field.width),
                _ => 0,
            }
            .to_le_bytes();
            copy_bits(&bytes, (first - field.bit) as usize, &mut unit, (first - at) as usize, (last - first) as usize);
            self.unit(field, at, Some(u64::from_le_bytes(unit)))?;
            at += field.width;
        }
        Ok(())
    }

    /// The address of the PCI device that `node` belongs to, for `Machine`.
    pub fn pci_address(&mut self, node: Node) -> Outcome<u64> {
        let mut way = Vec::new();
        let mut bus = 0;
        for &at in self.way_to(node).iter().rev() {
            if !matches!(self.entries[at].object, Object::Device) {
                continue;
            }
            let bridge = [b"_HID", b"_CID"].iter().any(|name| self.keep(|p| p.is_a(at, name, "PNP0A08") || p.is_a(at, name, "PNP0A03")));
            if bridge {
                bus = self.keep(|p| p.number(at, b"_BBN")).unwrap_or(0) & 0xFF;
                break;
            }
            way.push(self.keep(|p| p.number(at, b"_ADR")).ok_or_else(|| format!("{}: it has no address", self.path(at)))?);
        }
        let mut address = 0;
        while let Some(place) = way.pop() {
            address = bus << 24 | (place >> 16 & 0x1F) << 19 | (place & 7) << 16;
            if !way.is_empty() {
                // The bus behind that bridge.
                bus = self.machine.read(PCI, address | 0x19, 8)?;
            }
        }
        Ok(address)
    }

    /// Ask something in the middle of something else.
    fn keep<T>(&mut self, ask: impl FnOnce(&mut Self) -> T) -> T {
        let kept = (self.steps, self.depth, self.calls);
        let result = ask(self);
        (self.steps, self.depth, self.calls) = (self.steps.saturating_add(kept.0), kept.1, kept.2);
        result
    }
}
