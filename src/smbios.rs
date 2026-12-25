// ============================================================
// smbios.rs
// Who made the PC and what it's called, from the firmware's SMBIOS tables
// (DMTF's DSP0134). `velofetch` shows it, from /sys/class/dmi/id (sysfs.rs).
// ============================================================

use crate::acpi::{adds_up, number, read};
use alloc::string::String;
use alloc::vec::Vec;
use conquer_once::spin::OnceCell;

/// By the names that Linux has for them.
static FOUND: OnceCell<Vec<(&'static str, String)>> = OnceCell::uninit();

pub fn all() -> &'static [(&'static str, String)] {
    FOUND.try_get().map_or(&[], |found| found)
}

/// Read them. `root` is where they begin, if the loader said: a BIOS leaves
/// that in its own memory, at a multiple of 16.
pub fn init(root: Option<u64>) {
    const BIOS: u64 = 0xF0000;
    let found = match root {
        Some(root) => begins(root),
        None => read(BIOS, 0x10000).and_then(|memory| {
            let mut places = (0..memory.len()).step_by(16).filter(|&at| memory[at..].starts_with(b"_SM"));
            places.find_map(|at| begins(BIOS + at as u64))
        }),
    };
    let names = found.and_then(|(address, size)| read(address, size)).map(|table| names(&table)).unwrap_or_default();
    let find = |wanted: &str| names.iter().find(|(name, _)| *name == wanted).map_or("?", |(_, value)| value.as_str());
    crate::serial_println!("[boot]  this PC: {}, {} ({})", find("sys_vendor"), find("product_name"), find("product_version"));
    FOUND.init_once(|| names);
}

/// Where the table is and how long at most, by what's at `address`.
fn begins(address: u64) -> Option<(u64, usize)> {
    const MOST: u64 = 1 << 18;
    let start = read(address, 32)?;
    let (at, size) = if start.starts_with(b"_SM3_") && adds_up(start.get(..start[6] as usize)?) {
        (number::<8>(&start, 16)?, number::<4>(&start, 12)?)
    } else if start.starts_with(b"_SM_") && start[16..].starts_with(b"_DMI_") && adds_up(&start[16..31]) {
        (number::<4>(&start, 24)?, number::<2>(&start, 22)?)
    } else {
        return None;
    };
    Some((at, size.min(MOST) as usize))
}

/// The table is a list of things, each with a kind, its length and numbers,
/// and then its texts, which the numbers count from 1.
pub fn names(table: &[u8]) -> Vec<(&'static str, String)> {
    const END: u8 = 127;
    /// The kind, where in it the text's number is, and Linux's name.
    const WANTED: [(u8, usize, &str); 9] = [
        (0, 4, "bios_vendor"),
        (0, 5, "bios_version"),
        (0, 8, "bios_date"),
        (1, 4, "sys_vendor"),
        (1, 5, "product_name"),
        (1, 6, "product_version"),
        (1, 26, "product_family"),
        (2, 4, "board_vendor"),
        (2, 5, "board_name"),
    ];
    let mut found: Vec<(&'static str, String)> = Vec::new();
    let mut rest = table;
    while let [kind, length, ..] = *rest {
        let Some(numbers) = rest.get(..length as usize).filter(|numbers| numbers.len() >= 4 && kind != END) else { break };
        // The texts end with two zeros, also if there are none.
        let texts = &rest[length as usize..];
        let end = texts.windows(2).position(|two| two == [0, 0]).unwrap_or(texts.len());
        for (_, at, name) in WANTED.into_iter().filter(|(wanted, ..)| *wanted == kind) {
            let Some(&which) = numbers.get(at).filter(|which| **which != 0) else { continue };
            let text = texts[..end].split(|byte| *byte == 0).nth(which as usize - 1).unwrap_or(&[]);
            let text: String = text.iter().filter(|byte| (0x20..0x7F).contains(*byte)).map(|byte| *byte as char).collect();
            if !text.trim().is_empty() && !found.iter().any(|(known, _)| *known == name) {
                found.push((name, String::from(text.trim())));
            }
        }
        rest = texts.get(end + 2..).unwrap_or(&[]);
    }
    found
}
