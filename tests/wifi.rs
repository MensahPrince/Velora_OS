// ============================================================
// tests/wifi.rs
// The parts of the Wi-Fi drivers that need no card, but a heap: reading
// firmware files, damaged ones above all, and what a card has to say.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec::Vec;
use bootloader::{BootInfo, entry_point};
use core::panic::PanicInfo;
use velora_os::memory::{self, GlobalFrameAllocator};
use velora_os::net::wifi::firmware::{Firmware, FETCHED, HEADER, KIND_CALIBRATE, KIND_DAILY, KIND_RADIO, KIND_SETUP, MAGIC, NEXT_PROCESSOR};
use velora_os::net::wifi::intel::{read_messages, NO_MESSAGE};
use velora_os::net::wifi::settings::{self, Radio};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    velora_os::init();
    let offset = VirtAddr::new(boot_info.physical_memory_offset);
    memory::set_physical_memory_offset(offset);
    let mut mapper = unsafe { memory::init(offset) };
    unsafe { memory::init_frame_allocator(&boot_info.memory_map) };
    velora_os::allocator::init_heap(&mut mapper, &mut GlobalFrameAllocator).expect("heap initialization failed");
    test_main();
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    velora_os::test_panic_handler(info)
}

fn item(file: &mut Vec<u8>, kind: u32, data: &[u8]) {
    file.extend(kind.to_le_bytes());
    file.extend((data.len() as u32).to_le_bytes());
    file.extend(data);
    file.resize(file.len().next_multiple_of(4), 0);
}

fn section(file: &mut Vec<u8>, kind: u32, address: u32, data: &[u8]) {
    item(file, kind, &[&address.to_le_bytes(), data].concat());
}

fn header() -> Vec<u8> {
    let mut file = [0u32.to_le_bytes(), MAGIC.to_le_bytes()].concat();
    file.extend(b"test/1");
    file.resize(HEADER, 0);
    file
}

fn whole() -> Vec<u8> {
    let mut file = header();
    item(&mut file, 99, &[1, 2, 3]); // (a kind it doesn't know)
    item(&mut file, KIND_RADIO, &0x0033_0018u32.to_le_bytes());
    for (image, what) in [(0u32, 5u32), (1, 6), (2, 7)] {
        item(&mut file, KIND_CALIBRATE, &[image, what, 9].map(u32::to_le_bytes).concat());
    }
    for kind in [KIND_DAILY, KIND_SETUP] {
        section(&mut file, kind, 0x40_4000, b"one");
        section(&mut file, kind, 0, b"two two");
        section(&mut file, kind, NEXT_PROCESSOR, &[0; 4]);
        section(&mut file, kind, 0x40_5000, b"three");
        section(&mut file, kind, FETCHED, &[0; 4]);
        section(&mut file, kind, 0x44_0000, b"four");
    }
    file
}

#[test_case]
fn firmware_is_read() {
    let firmware = Firmware::parse(whole()).unwrap();
    assert_eq!(firmware.version, "test/1");
    assert_eq!(firmware.radio, 0x0033_0018);
    assert_eq!(firmware.calibrate, [6, 9]);
    assert_eq!(firmware.daily().map(|part| part.len()), [2, 1]);
    let [first, second] = firmware.setup();
    assert_eq!(first.iter().map(|s| (s.address, firmware.data(s))).collect::<Vec<_>>(), [(0x40_4000, &b"one"[..]), (0, b"two two")]);
    assert_eq!(second.iter().map(|s| (s.address, firmware.data(s))).collect::<Vec<_>>(), [(0x40_5000, &b"three"[..])]);
}

#[test_case]
fn bad_firmware_is_refused() {
    assert!(Firmware::parse(Vec::new()).is_err());
    assert!(Firmware::parse(alloc::vec![0; 200]).is_err());
    assert!(Firmware::parse(header()).is_err());
    let file = whole();
    // Cut anywhere, it's refused or still has all it needs.
    for length in 0..file.len() {
        if let Ok(firmware) = Firmware::parse(file[..length].to_vec()) {
            assert!(firmware.setup().iter().all(|part| !part.is_empty()));
        }
    }
    // A length that runs past the end, and past everything.
    for length in [file.len() as u32, u32::MAX] {
        let mut file = file.clone();
        file[HEADER + 4..HEADER + 8].copy_from_slice(&length.to_le_bytes());
        assert!(Firmware::parse(file).is_err());
    }
    // A section too short for its address.
    let mut short = whole();
    item(&mut short, KIND_SETUP, &[1, 2]);
    assert!(Firmware::parse(short).is_err());
}

#[test_case]
fn messages_are_read() {
    let mut buffer = alloc::vec![0x55u8; 256];
    buffer[..11].copy_from_slice(&[7, 0, 0, 0, 1, 0, 0, 0x80, 0xFE, 0xCA, 9]);
    buffer[64..74].copy_from_slice(&[6, 0, 0, 0x20, 2, 4, 0, 0x80, 5, 6]);
    buffer[128..132].copy_from_slice(&NO_MESSAGE.to_le_bytes());
    let mut messages = Vec::new();
    read_messages(&buffer, &mut messages);
    assert_eq!(messages.len(), 2);
    assert_eq!((messages[0].command, messages[0].group, &messages[0].data[..]), (1, 0, &[0xFE, 0xCA, 9][..]));
    assert_eq!((messages[1].command, messages[1].group, &messages[1].data[..]), (2, 4, &[5, 6][..]));
    // Too short for its own header, and past the end of the buffer.
    for length in [0, 3, 253] {
        let mut messages = Vec::new();
        buffer[0] = length;
        read_messages(&buffer, &mut messages);
        assert!(messages.is_empty());
    }
}

#[test_case]
fn commands_are_written() {
    assert_eq!(settings::command(0x98, 0x0102, &[3, 0, 0, 0]), [0x98, 0, 2, 1, 3, 0, 0, 0]);
    let entry = settings::ring_entry(&[(0xA_1234_5678, 20), (0x1000, 100)]);
    assert_eq!(entry[..16], [0, 0, 0, 2, 0x78, 0x56, 0x34, 0x12, 0x4A, 0x01, 0, 0x10, 0, 0, 0x40, 0x06]);
    assert!(entry[16..].iter().all(|byte| *byte == 0));
}

#[test_case]
fn settings_are_read() {
    assert_eq!(settings::ask_for(12, 0x800), [0, 0, 12, 0, 0, 8, 0, 8]);
    let answer = [0, 8, 3, 0, 12, 0, 0, 0, 7, 8, 9];
    assert_eq!(settings::piece(&answer, 0x800), Ok(Some(&[7u8, 8, 9][..])));
    assert!(settings::piece(&answer, 0).is_err());
    assert!(settings::piece(&answer[..10], 0x800).is_err());
    assert!(settings::piece(&answer[..7], 0x800).is_err());
    assert_eq!(settings::piece(&[0, 0, 0, 0, 12, 0, 1, 0], 0), Ok(None));

    // Antennas: the card's and the firmware's; if it doesn't say, the latter.
    let section = [0x3300_0000u32.to_le_bytes(), 0xFu32.to_le_bytes()].concat();
    let radio = Radio::read(&section, 0x0013_0018).unwrap();
    assert_eq!(radio, Radio { send: 3, receive: 1, low_band: true, high_band: true });
    assert_eq!(radio.config(0x8033_0018), 0x8013_0018);
    assert_eq!(Radio::read(&[0; 8], 0x0033_0000).unwrap(), Radio { send: 3, receive: 3, low_band: false, high_band: false });
    assert!(Radio::read(&section[..7], 0).is_none());

    assert_eq!(settings::address(&[0, 0, 2, 4, 6, 8, 10, 12]), Some([2, 4, 6, 8, 10, 12]));
    assert_eq!(settings::address(&[0, 0, 0x02, 0xCC, 0xAA, 0xFF, 0xEE, 0]), None);
    assert_eq!(settings::address(&[0, 0, 1, 4, 6, 8, 10, 12]), None);
    assert_eq!(settings::address(&[0; 8]), None);
    assert_eq!(settings::address(&[0, 0, 2]), None);
}
