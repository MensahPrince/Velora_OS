// ============================================================
// acpi.rs
// The little of ACPI that's needed: where the HPET is, a clock that
// src/time.rs may have to use, the processor's cores, and how to turn the machine off, which is
// which register does it, and what to write there. These differ between machines, and the
// firmware's tables say: UEFI gives the address of the first one (see
// src/handoff.rs), and a BIOS leaves it where it can be searched for.
//
// What to write is in the "DSDT", which is a program (aml.rs runs those, for
// src/i2c). But it's a constant named _S5_ there, in every firmware that
// small kernels are known to run on, so it's looked for by its name: that
// also works while the kernel is panicking.
// ============================================================

use alloc::vec::Vec;
use conquer_once::spin::OnceCell;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

struct PowerOff {
    /// The control registers, of which the second is rare.
    controls: [Option<u16>; 2],
    /// The sleep type for "off", for each.
    types: [u8; 2],
    /// The port, and what to write there, for the firmware to hand control
    /// of the registers over.
    enable: Option<(u16, u8)>,
}

/// The HPET's physical address, or 0.
static HPET: AtomicU64 = AtomicU64::new(0);

pub fn hpet() -> Option<u64> {
    Some(HPET.load(Ordering::Relaxed)).filter(|address| *address != 0)
}

/// Who made the machine, and which model it is to them.
type Model = ([u8; 6], [u8; 8]);
static MODEL: OnceCell<Model> = OnceCell::uninit();

pub fn model() -> Option<Model> {
    MODEL.try_get().ok().copied()
}

static PROCESSORS: OnceCell<Vec<u32>> = OnceCell::uninit();

/// The numbers of the cores' APICs, the one this runs on among them.
pub fn processors() -> &'static [u32] {
    PROCESSORS.try_get().map_or(&[], |list| list)
}

static POWER_OFF: OnceCell<PowerOff> = OnceCell::uninit();

/// In a control register: ACPI is on; and go to sleep now.
const ENABLED: u16 = 1;
const SLEEP: u16 = 1 << 13;

/// The first table's address, or 0.
static ROOT: AtomicU64 = AtomicU64::new(0);

/// Read the tables. `root` is the first one's address, if the loader said.
pub fn init(root: Option<u64>) {
    let root = root.or_else(search);
    ROOT.store(root.unwrap_or(0), Ordering::Relaxed);
    let tables = root.and_then(read_tables).unwrap_or_default();
    if let Some(address) = tables.iter().find(|table| table.starts_with(b"HPET")).and_then(|table| {
        // Its address, after what kind that is: 0 for memory.
        number::<8>(table, 44).filter(|_| table.get(40) == Some(&0))
    }) {
        HPET.store(address, Ordering::Relaxed);
    }
    if let Some(table) = tables.iter().find(|table| table.starts_with(b"APIC")) {
        let mut list: Vec<u32> = Vec::new();
        for id in processors_in(table) {
            // It may be there in both ways.
            if !list.contains(&id) {
                list.push(id);
            }
        }
        PROCESSORS.init_once(|| list);
    }
    if let Some(table) = tables.iter().find(|table| table.starts_with(b"FACP"))
        && let (Ok(maker), Ok(model)) = (table[10..16].try_into(), table[16..24].try_into())
    {
        MODEL.init_once(|| (maker, model));
    }
    match how_to_power_off(&tables) {
        Some(found) => {
            crate::serial_println!("[acpi]  power off: ports {:x?}, sleep types {:?}", found.controls, found.types);
            POWER_OFF.init_once(|| found);
        }
        None => {
            crate::serial_println!("[acpi]  no way to power off found");
        }
    }
}

/// Turn the machine off. Returns if it can't be; `false` if that's because
/// the tables didn't say how.
pub fn power_off() -> bool {
    let Ok(how) = POWER_OFF.try_get() else {
        return false;
    };
    let controls = || how.controls.into_iter().zip(how.types).filter_map(|(port, kind)| Some((Port::<u16>::new(port?), kind)));
    unsafe {
        if let (Some((port, value)), Some((mut control, _))) = (how.enable, controls().next())
            && control.read() & ENABLED == 0
        {
            Port::<u8>::new(port).write(value);
            // It may take the firmware a while: up to a second or so.
            for _ in 0..1_000_000 {
                if control.read() & ENABLED != 0 {
                    break;
                }
            }
        }
        for (mut control, kind) in controls() {
            const TYPE: u16 = 0b111 << 10;
            let kept = control.read() & !(TYPE | SLEEP);
            control.write(kept | (kind as u16) << 10 | SLEEP);
        }
        // It's not at once on a real machine.
        for _ in 0..1_000_000 {
            Port::<u8>::new(0x80).write(0);
        }
    }
    true
}

/// `size` bytes of physical memory.
pub fn read(address: u64, size: usize) -> Option<Vec<u8>> {
    // The map of physical memory is one top-level entry, 512 GiB, at most.
    if address == 0 || address.checked_add(size as u64)? > 1 << 39 {
        return None;
    }
    let first = address & !0xFFF;
    let at = crate::memory::device_memory(first, address - first + size as u64)? + (address - first);
    Some((0..size).map(|i| unsafe { ((at + i as u64) as *const u8).read_volatile() }).collect())
}

pub fn number<const N: usize>(bytes: &[u8], at: usize) -> Option<u64> {
    let mut value = [0; 8];
    value[..N].copy_from_slice(bytes.get(at..at + N)?);
    Some(u64::from_le_bytes(value))
}

pub fn adds_up(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

const ROOT_SIGNATURE: &[u8] = b"RSD PTR ";

/// Where a BIOS left the first table: in its own memory, at a multiple of
/// 16.
fn search() -> Option<u64> {
    const BIOS: u64 = 0xE0000;
    let memory = read(BIOS, 0x20000)?;
    let at = memory.chunks_exact(16).enumerate().position(|(i, chunk)| {
        chunk.starts_with(ROOT_SIGNATURE) && memory.get(i * 16..i * 16 + 20).is_some_and(adds_up)
    })?;
    Some(BIOS + at as u64 * 16)
}

/// The table at `address`, whole, if it's a sound one.
fn table(address: u64) -> Option<Vec<u8>> {
    const HEADER: usize = 36;
    const LARGEST: usize = 4 << 20;
    let size = number::<4>(&read(address, HEADER)?, 4)? as usize;
    if !(HEADER..=LARGEST).contains(&size) {
        return None;
    }
    read(address, size).filter(|table| adds_up(table))
}

/// Every table that the one at `root` leads to.
fn read_tables(root: u64) -> Option<Vec<Vec<u8>>> {
    let pointer = read(root, 20).filter(|root| root.starts_with(ROOT_SIGNATURE) && adds_up(root))?;
    // The list of tables: from revision 2 on there's one with 64-bit
    // addresses.
    let newer = (pointer[15] >= 2).then(|| table(number::<8>(&read(root, 36)?, 24)?)).flatten();
    let tables: Vec<u64> = match &newer {
        Some(list) => list[36..].chunks_exact(8).filter_map(|entry| number::<8>(entry, 0)).collect(),
        None => table(number::<4>(&pointer, 16)?)?[36..].chunks_exact(4).filter_map(|entry| number::<4>(entry, 0)).collect(),
    };
    Some(tables.into_iter().filter_map(table).collect())
}

/// The cores that can be used, in the "MADT", whose name is in fact APIC: a
/// list of entries of many kinds, each with its kind and length first.
fn processors_in(table: &[u8]) -> impl Iterator<Item = u32> + '_ {
    const USABLE: u64 = 1;
    let mut rest = table.get(44..).unwrap_or(&[]);
    core::iter::from_fn(move || {
        let entry = rest.get(..*rest.get(1)? as usize).filter(|entry| entry.len() >= 2)?;
        rest = &rest[entry.len()..];
        Some(match entry[0] {
            // By the APIC's 8-bit number, or its 32-bit one.
            0 => number::<4>(entry, 4).filter(|flags| flags & USABLE != 0 && entry[3] != 0xFF).map(|_| entry[3] as u32),
            9 => number::<4>(entry, 8).filter(|flags| flags & USABLE != 0).and_then(|_| number::<4>(entry, 4)).map(|id| id as u32),
            _ => None,
        })
    })
    .flatten()
}

#[test_case]
fn finds_the_cores() {
    let list = |entries: &[u8]| {
        let mut table = [0; 100];
        table[44..44 + entries.len()].copy_from_slice(entries);
        let mut found = [u32::MAX; 4];
        processors_in(&table[..44 + entries.len()]).zip(&mut found).for_each(|(id, at)| *at = id);
        found
    };
    const NONE: u32 = u32::MAX;
    // One, an I/O APIC, one that's switched off, another, one that isn't there.
    let old = [0, 8, 0, 0, 1, 0, 0, 0, 1, 12, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 1, 1, 0, 0, 0, 0, 0, 8, 2, 4, 1, 0, 0, 0, 0, 8, 3, 0xFF, 1, 0, 0, 0];
    assert_eq!(list(&old), [0, 4, NONE, NONE]);
    assert_eq!(list(&[9, 16, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]), [256, NONE, NONE, NONE]);
    // Cut short, and lengths that can't be.
    assert_eq!(list(&[0, 8, 0, 3, 1]), [NONE; 4]);
    assert_eq!(list(&[0, 0, 0, 3, 1, 0, 0, 0]), [NONE; 4]);
    assert_eq!(list(&[0, 4, 0, 3]), [NONE; 4]);
    assert_eq!(list(&[]), [NONE; 4]);
}

/// The tables that are programs, for `aml::Programs`: the DSDT first.
pub fn programs() -> Vec<Vec<u8>> {
    let mut tables = read_tables(ROOT.load(Ordering::Relaxed)).unwrap_or_default();
    let Some(first) = tables.iter().find(|table| table.starts_with(b"FACP")).and_then(|fixed| program_of(fixed)) else { return Vec::new() };
    tables.retain(|table| table.starts_with(b"SSDT"));
    tables.insert(0, first);
    tables
}

/// The DSDT, which the FADT says the address of.
fn program_of(fixed: &[u8]) -> Option<Vec<u8>> {
    number::<8>(fixed, 140).filter(|address| *address != 0).or_else(|| number::<4>(fixed, 40)).and_then(table)
}

fn how_to_power_off(tables: &[Vec<u8>]) -> Option<PowerOff> {
    let fixed = tables.iter().find(|table| table.starts_with(b"FACP"))?;

    // The registers: by port number, or in newer tables also by an address
    // that says what kind it is, of which only ports (1) are known here.
    let control = |old: usize, new: usize| {
        let port = match number::<4>(fixed, old)? {
            0 if fixed.get(new) == Some(&1) => number::<8>(fixed, new + 4)?,
            port => port,
        };
        u16::try_from(port).ok().filter(|port| *port != 0)
    };
    let controls = [control(64, 172), control(68, 184)];
    controls[0]?;
    let (command, enable) = (number::<4>(fixed, 48)? as u16, *fixed.get(52)?);

    let program = program_of(fixed);
    let types = program.iter().chain(tables.iter().filter(|table| table.starts_with(b"SSDT"))).find_map(|program| off_types(program))?;
    Some(PowerOff { controls, types, enable: (command != 0 && enable != 0).then_some((command, enable)) })
}

/// The sleep types in `Name (_S5_, Package () { first, second, ... })`, as
/// it's compiled.
fn off_types(program: &[u8]) -> Option<[u8; 2]> {
    const NAME: u8 = 0x08;
    const PACKAGE: u8 = 0x12;
    const BYTE: u8 = 0x0A;
    let found = program.windows(5).enumerate().filter(|(_, bytes)| bytes[1..] == *b"_S5_");
    // The name may be written from the root: `\_S5_`.
    let named = |at: usize| program[at] == NAME || program[at] == b'\\' && at > 0 && program[at - 1] == NAME;
    found.filter(|(at, _)| named(*at)).find_map(|(at, _)| {
        let mut rest = program[at + 5..].iter().copied();
        if rest.next()? != PACKAGE {
            return None;
        }
        // Its length, whose first byte says how many more there are; and
        // how many numbers.
        let more = rest.next()? >> 6;
        let mut rest = rest.skip(more as usize + 1);
        let mut value = || match rest.next()? {
            BYTE => rest.next(),
            small @ (0 | 1) => Some(small),
            _ => None,
        };
        let first = value()?;
        // Some give only one.
        let types = [first, value().unwrap_or(first)];
        types.iter().all(|kind| *kind < 8).then_some(types)
    })
}

#[test_case]
fn finds_the_sleep_types() {
    assert_eq!(off_types(b"..\x08_S5_\x12\x06\x04\x0A\x05\x0A\x05\0\0"), Some([5, 5]));
    assert_eq!(off_types(b"\x08\\_S5_\x12\x06\x04\0\x01\0\0"), Some([0, 1]));
    assert_eq!(off_types(b"\x08_S5_\x12\x47\x01\x04\x0A\x07\0\0\0"), Some([7, 0]));
    // Used rather than named; cut short; not a sleep type.
    assert_eq!(off_types(b"..._S5_\x12\x06\x04\x0A\x05\x0A\x05"), None);
    assert_eq!(off_types(b"\x08_S5_\x12\x06"), None);
    assert_eq!(off_types(b"\x08_S5_\x12\x06\x04\x0A\x09\0"), None);
}
