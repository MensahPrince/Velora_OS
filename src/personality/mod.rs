// ============================================================
// personality/mod.rs
// Which system a program was made for, and what that means.
//
// Velora's core (files, memory, processes, waiting) belongs to no other
// system. Everything that's one system's rules rather than Velora's goes
// behind a `Personality`: a table with one entry for each thing systems do
// differently. Each process has one, chosen by the program it runs, and
// the kernel asks it instead of assuming Linux.
//
// To add a system: write its file here, and put its table in `ALL`.
// personality.md says what's behind the table already, and what isn't.
// ============================================================

pub mod linux;
pub mod velora;

use crate::entry::SyscallFrame;

pub struct Personality {
    /// For the log.
    pub name: &'static str,
    /// Whether a program is for this system, by its file's first 64 bytes
    /// (or all of them, if there are fewer).
    pub recognizes: fn(header: &[u8]) -> bool,
    /// What the `syscall` instruction asks for. Returns what RAX should
    /// hold, and may change the other registers. Interrupts are on.
    pub syscall: fn(&mut SyscallFrame) -> u64,
    /// What `int 0x80` asks for: the number in RAX, and RDI, RSI, RDX and
    /// RCX. Returns what RAX should hold. Interrupts are off.
    pub interrupt: fn(number: u64, arguments: [u64; 4]) -> u64,
}

/// Every system there is, asked in this order.
static ALL: [&Personality; 2] = [&velora::PERSONALITY, &linux::PERSONALITY];

/// The one a program is for. None if no system here knows it.
pub fn of(header: &[u8]) -> Option<&'static Personality> {
    ALL.into_iter().find(|personality| (personality.recognizes)(header))
}

/// Where an ELF file says which system it's for (EI_OSABI).
const ELF_SYSTEM: usize = 7;

fn is_elf(header: &[u8]) -> bool {
    header.starts_with(b"\x7fELF")
}

#[test_case]
fn tells_programs_apart() {
    let name = |header: &[u8]| of(header).map(|personality| personality.name);
    let elf = |system: u8| [0x7F, b'E', b'L', b'F', 2, 1, 1, system, 0, 0];
    assert_eq!(name(&elf(velora::ELF_MARK)), Some("velora"));
    // Linux's: "System V", as nearly all say, and its own number.
    assert_eq!(name(&elf(0)), Some("linux"));
    assert_eq!(name(&elf(3)), Some("linux"));
    // Cut short, a Windows program, a script, nothing.
    assert_eq!(name(b"\x7fELF"), Some("linux"));
    assert_eq!(name(b"MZ\x90\0"), None);
    assert_eq!(name(b"#!/bin/sh"), None);
    assert_eq!(name(b""), None);
}
