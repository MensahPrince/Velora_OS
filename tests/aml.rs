// ============================================================
// aml.rs (test)
// The programs in the firmware's tables (src/aml.rs): instructions, names,
// fields, and tables that make no sense. The programs are written out as
// they're compiled. (The interpreter was compared with ACPICA's, Intel's
// own, on a real laptop's tables: see touchpad.md.)
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use velora_os::aml::resources::{self, Resource};
use velora_os::aml::{self, identity, integer, Machine, Outcome, Programs, Value};

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    use velora_os::allocator;
    use velora_os::memory::{self, BootInfoFrameAllocator};
    use x86_64::VirtAddr;

    velora_os::init();
    let phys_mem_offset = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { memory::init(phys_mem_offset) };
    let mut frame_allocator = unsafe { BootInfoFrameAllocator::init(&boot_info.memory_map) };
    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap initialization failed");

    test_main();
    velora_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    velora_os::test_panic_handler(info)
}

/// A PC with 64 bytes of memory, that notes what's asked of it.
#[derive(Default)]
struct Fake {
    memory: Vec<u8>,
    log: String,
}

impl Machine for Fake {
    fn read(&mut self, space: u8, address: u64, bits: u32) -> Outcome<u64> {
        self.log += &format!("r{space}:{address:x}/{bits} ");
        if space != aml::MEMORY {
            return Err(String::from("no"));
        }
        let at = address as usize;
        Ok(self.memory[at..at + bits as usize / 8].iter().rev().fold(0, |sum, byte| sum << 8 | *byte as u64))
    }

    fn write(&mut self, space: u8, address: u64, bits: u32, value: u64) -> Outcome<()> {
        self.log += &format!("w{space}:{address:x}/{bits}={value:x} ");
        for i in 0..bits as usize / 8 {
            self.memory[address as usize + i] = (value >> (8 * i)) as u8;
        }
        Ok(())
    }

    fn pause(&mut self, microseconds: u64) {
        self.log += &format!("p{microseconds} ");
    }

    fn clock(&mut self) -> u64 {
        0
    }
}

fn load(program: &[u8]) -> Programs<Fake> {
    let mut table = [0; 36].to_vec();
    table[8] = 2;
    table.extend_from_slice(program);
    Programs::new(Fake { memory: [0; 64].to_vec(), log: String::new() }, core::iter::once(&table[..]))
}

fn number(programs: &mut Programs<Fake>, path: &str, arguments: &[Value]) -> Result<u64, String> {
    let node = programs.node(0, path).expect("a name is missing");
    programs.evaluate(node, arguments).map(|value| integer(&value).expect("not a number"))
}

#[test_case]
fn a_method() {
    // Method (ADDS, 2) { If (Arg0 > 5) { Return (Arg0 + Arg1) } Else { Return (Arg1 << 1) } }
    let mut programs = load(b"\x14\x19ADDS\x02\xA0\x0A\x94h\x0A\x05\xA4rhi\x00\xA1\x07\xA4yi\x0A\x01\x00");
    let mut adds = |a, b| number(&mut programs, "\\ADDS", &[Value::Integer(a), Value::Integer(b)]);
    assert_eq!(adds(6, 7), Ok(13));
    assert_eq!(adds(5, 7), Ok(14));
}

#[test_case]
fn fields_of_registers() {
    // OperationRegion (REG, SystemMemory, 0x10, 0x10)
    // Field (REG, DWordAcc, NoLock, Preserve) { AAAA, 4, BBBB, 12, , 16, CCCC, 8 }
    let mut programs = load(b"\x5B\x80REG_\x00\x0A\x10\x0A\x10\x5B\x81\x17REG_\x03AAAA\x04BBBB\x0C\x00\x10CCCC\x08");
    assert_eq!(programs.complaints, Vec::<String>::new());
    programs.machine.memory[0x10..0x15].copy_from_slice(&[0x5A, 0x12, 0x34, 0x56, 0x78]);
    assert_eq!(number(&mut programs, "AAAA", &[]), Ok(0xA));
    assert_eq!(number(&mut programs, "BBBB", &[]), Ok(0x125));
    assert_eq!(number(&mut programs, "CCCC", &[]), Ok(0x78));
    assert_eq!(programs.machine.log, "r0:10/32 r0:10/32 r0:14/32 ");
}

#[test_case]
fn names_in_a_device() {
    // Device (TPD) { Name (_HID, "ABCD0001") Name (_CID, EisaId ("PNP0C50")) Name (UP, 7) Device (IN) { Name (_ADR, 0) Method (GETS) { Return (UP) } } }
    let mut programs = load(b"[\x82?TPD_\x08_HID\x0DABCD0001\x00\x08_CID\x0CA\xD0\x0CP\x08UP__\x0A\x07[\x82\x18IN__\x08_ADR\x0A\x00\x14\x0BGETS\x00\xA4UP__");
    assert_eq!(programs.complaints, Vec::<String>::new());
    let device = programs.node(0, "TPD").unwrap();
    assert!(programs.is_a(device, b"_CID", "PNP0C50") && !programs.is_a(device, b"_HID", "PNP0C50"));
    let name = programs.ask(device, b"_HID", &[]).unwrap().unwrap();
    assert_eq!(identity(&name).as_deref(), Some("ABCD0001"));
    assert_eq!(number(&mut programs, "\\TPD.IN.GETS", &[]), Ok(7));
    assert_eq!(programs.devices().len(), 2);
    // (Its own names only.)
    let inside = programs.node(device, "IN").unwrap();
    assert!(programs.own(inside, b"_HID").is_none() && programs.node(inside, "_HID").is_some());
}

#[test_case]
fn windows_and_not_linux() {
    let mut programs = load(b"");
    let mut like = |name: &str| number(&mut programs, "_OSI", &[aml::text(name.as_bytes())]).unwrap() != 0;
    assert!(like("Windows 2015") && like("Windows 2009") && !like("Linux") && !like("Processor Aggregator Device"));
}

#[test_case]
fn what_makes_no_sense() {
    // Forever: Method (EVER) { While (One) { } }, and Method (SELF) { SELF () }
    let mut programs = load(b"\x14\x09EVER\x00\xA2\x02\x01\x14\x0ASELF\x00SELF");
    assert!(number(&mut programs, "EVER", &[]).unwrap_err().contains("too long"));
    assert!(number(&mut programs, "SELF", &[]).unwrap_err().contains("too many methods"));
    // Cut short, lengths beyond the end, instructions there aren't, names
    // that aren't there; and what came before it's still there.
    for end in [&b"\x14"[..], b"\x14\x3FEVEN\x00", b"\x5B", b"\x02", b"\x08", b"\x70NOPE\x60", b"\xCF\xFF\xFF", b"\x5B\x82\x01", b"\x11\x07\x0E\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF", b"\xA4\x78\x01\x00\x00\x00"] {
        let mut program = b"\x08GOOD\x0A\x2A".to_vec();
        program.extend_from_slice(end);
        let mut programs = load(&program);
        assert_eq!(programs.complaints.len(), 1, "{:02x?}", end);
        assert_eq!(number(&mut programs, "GOOD", &[]), Ok(42));
    }
    // A table that's all alike, for every byte there is.
    for byte in 0..=255 {
        load(&[byte; 40]);
        load(&[b"\x5B"[0], byte, 0x0A, byte, byte, 0x41, 0x41, 0x41, 0x41, byte, byte]);
    }
}

#[test_case]
fn resources_of_a_touchpad() {
    // As a laptop gives them: its place on the bus, a pin, and the end.
    let bus = b"\x8E\x1E\x00\x02\x00\x01\x02\x00\x00\x01\x06\x00\x80\x1A\x06\x00\x2C\x00\\_SB.PCI0.I2C0\x00";
    let pin = b"\x8C\x20\x00\x01\x00\x01\x00\x12\x00\x00\x00\x00\x00\x00\x17\x00\x00\x19\x00\x23\x00\x00\x00\x02\x01\\_SB.GPI0\x00";
    let memory = b"\x86\x09\x00\x01\x00\x00\x6E\xFD\x00\x00\x01\x00";
    let all = [&bus[..], pin, memory, b"\x79\x00"].concat();
    let found = resources::read(&all);
    assert_eq!(found, [
        Resource::I2c { address: 0x2C, speed: 400_000, controller: String::from("\\_SB.PCI0.I2C0") },
        Resource::Pin { number: 0x102, level: true, low: true, controller: String::from("\\_SB.GPI0") },
        Resource::Memory { start: 0xFD6E_0000, length: 0x10000 },
    ]);
    // Cut short anywhere, it's only less.
    for end in 0..all.len() {
        assert!(resources::read(&all[..end]).len() <= 3);
    }
}
