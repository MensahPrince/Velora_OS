// ============================================================
// tests/windows.rs
// The kernel's part of loading Windows programs, which needs a heap: the
// program files' headers, damaged ones above all, and command lines. And what
// its threads wait for.
// disk/windows/wintest.c checks the rest, from inside a program.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use bootloader::{BootInfo, entry_point};
use core::panic::PanicInfo;
use velora_os::elf::{ElfFile, Source};
use velora_os::error::Error;
use velora_os::memory::{self, GlobalFrameAllocator};
use velora_os::personality::windows::{command_line, pe, velora_path};
use velora_os::regions::{Region, Regions};
use velora_os::waitable::{Waitable, Waited, Waiter};
use x86_64::VirtAddr;

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    velora_os::init();
    let offset = VirtAddr::new(boot_info.physical_memory_offset);
    memory::set_physical_memory_offset(offset);
    let mut mapper = unsafe { memory::init(offset) };
    unsafe { memory::init_frame_allocator(&boot_info.memory_map) };
    velora_os::allocator::init_heap(&mut mapper, &mut GlobalFrameAllocator).expect("heap initialization failed");
    memory::init_shares();
    test_main();
    loop {}
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    velora_os::test_panic_handler(info)
}

/// Where the headers' parts are in `smallest`.
const PE: usize = 0x40;
const OPTIONAL: usize = PE + 24;
const SECTION: usize = OPTIONAL + 112;

/// The smallest 64-bit image: headers, and a section of code.
fn smallest() -> Vec<u8> {
    let mut file = alloc::vec![0u8; 0x400];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"MZ");
    put(0x3C, &(PE as u32).to_le_bytes());
    put(PE, b"PE\0\0");
    put(PE + 4, &0x8664u16.to_le_bytes()); // x86-64
    put(PE + 6, &1u16.to_le_bytes()); // sections
    put(PE + 20, &112u16.to_le_bytes()); // the optional header's size
    put(PE + 22, &2u16.to_le_bytes()); // it can be run
    put(OPTIONAL, &0x20Bu16.to_le_bytes()); // 64-bit
    put(OPTIONAL + 16, &0x1000u32.to_le_bytes()); // where it starts
    put(OPTIONAL + 24, &0x1_4000_0000u64.to_le_bytes()); // where it wants to be
    put(OPTIONAL + 32, &0x1000u32.to_le_bytes()); // sections' alignment
    put(OPTIONAL + 56, &0x3000u32.to_le_bytes()); // size in memory
    put(OPTIONAL + 60, &0x200u32.to_le_bytes()); // size of the headers
    put(SECTION + 8, &0x1800u32.to_le_bytes()); // size in memory
    put(SECTION + 12, &0x1000u32.to_le_bytes()); // where in memory
    put(SECTION + 16, &0x200u32.to_le_bytes()); // size in the file
    put(SECTION + 20, &0x200u32.to_le_bytes()); // where in the file
    put(SECTION + 36, &0x2000_0000u32.to_le_bytes()); // code
    file
}

fn read(bytes: &[u8]) -> Result<(), Error> {
    pe::read(&ElfFile::new(Source::Bytes(bytes))).map(drop)
}

/// Read and map `bytes` into an address space of its own, and free that.
/// Where it went, if it did.
fn map(bytes: &[u8]) -> Result<u64, Error> {
    let file = ElfFile::new(Source::Bytes(bytes));
    let image = pe::read(&file)?;
    let offset = memory::physical_memory_offset();
    let (table, _) = unsafe { memory::new_address_space(offset, &mut GlobalFrameAllocator) };
    let mapped = pe::map(&file, &image, table, &mut Regions::new());
    unsafe { memory::free_address_space(table, offset, 0..0, &mut GlobalFrameAllocator) };
    mapped.map(|mapped| mapped.base)
}

#[test_case]
fn refuses_damaged_headers() {
    let good = smallest();
    assert_eq!(read(&good), Ok(()));
    for length in 0..good.len() {
        assert_eq!(read(&good[..length]), Err(Error::NotAProgram));
    }
    let wrong: [(usize, u32); 11] = [
        (0x3C, 0xFFFF_FFF0),          // headers past the end
        (PE + 4, 0x0001_014C),        // for a 32-bit CPU
        (PE + 6, 0),                  // no sections
        (OPTIONAL, 0x10B),            // 32-bit
        (OPTIONAL + 16, 0x3000),      // starts past its end
        (OPTIONAL + 32, 512),         // sections sharing pages
        (OPTIONAL + 56, 0xFFFF_FFFF), // far too big
        (OPTIONAL + 60, 0x1000),      // headers longer than the file
        (SECTION + 8, 0x2001),        // section past the image's end
        (SECTION + 12, 0),            // section over the headers
        (SECTION + 20, 0x400),        // section past the file's end
    ];
    for (at, value) in wrong {
        let mut bad = good.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(read(&bad), Err(Error::NotAProgram), "field at {:#x}", at);
    }
}

#[test_case]
fn moves_an_image_that_cannot_have_its_place() {
    let mut file = smallest();
    assert_eq!(map(&file), Ok(0x1_4000_0000));
    // Where the kernel was until it outgrew that, and is in nobody's way now.
    file[OPTIONAL + 24..OPTIONAL + 32].copy_from_slice(&0x20_0000u64.to_le_bytes());
    assert_eq!(map(&file), Ok(0x20_0000));
    // Beside VGA's memory, address 0, past where programs go, and the
    // kernel's own place.
    for taken in [0x10_0000u64, 0, 0xFFFF_8000_0000_0000, 0xFFFF_FFFF_8000_0000] {
        file[OPTIONAL + 24..OPTIONAL + 32].copy_from_slice(&taken.to_le_bytes());
        let base = map(&file).expect("it can go elsewhere");
        assert!(base != taken && base % 0x1_0000 == 0);
        // Without the list of what to correct, it can't.
        file[PE + 22] |= 1;
        assert_eq!(map(&file), Err(Error::NotAProgram));
        file[PE + 22] &= !1;
    }
}

/// Every header byte changed in several ways: whatever that makes of it,
/// the kernel goes on, and gets all its memory back.
#[test_case]
fn survives_every_changed_byte() {
    let good = smallest();
    map(&good).unwrap();
    let before = memory::memory_stats();
    let mut mapped = 0;
    for at in 0..SECTION + 40 {
        for change in [0x01, 0x10, 0x80, 0xFF] {
            let mut bad = good.clone();
            bad[at] ^= change;
            mapped += map(&bad).is_ok() as u32;
        }
    }
    assert!(mapped > 0);
    assert_eq!(memory::memory_stats(), before);
}

#[test_case]
fn puts_a_command_line_together() {
    let line = |arguments: &[&str]| {
        let arguments: Vec<&[u8]> = arguments.iter().map(|a| a.as_bytes()).collect();
        String::from_utf8(command_line(&arguments)).unwrap()
    };
    assert_eq!(line(&["a.exe", "b", "c\\d"]), "a.exe b c\\d");
    assert_eq!(line(&["a", "", "b c"]), "a \"\" \"b c\"");
    assert_eq!(line(&["a", "say \"hi\""]), "a \"say \\\"hi\\\"\"");
    assert_eq!(line(&["a", "b c\\"]), "a \"b c\\\\\"");
    assert_eq!(line(&["a", "x\\\"y"]), "a \"x\\\\\\\"y\"");
}

#[test_case]
fn turns_windows_paths_into_velora_ones() {
    let path = |text: &str| velora_path(text.encode_utf16());
    assert_eq!(path("\\??\\C:\\a\\b c").as_deref(), Ok("/a/b c"));
    assert_eq!(path("\\??\\c:\\").as_deref(), Ok("/"));
    assert_eq!(path("\\??\\nul").as_deref(), Ok("/dev/null"));
    // No such drive, no whole path, names that can't be, and not a path.
    assert_eq!(path("\\??\\D:\\a"), Err(0xC000_003A));
    assert_eq!(path("\\??\\C:a"), Err(0xC000_003A));
    assert_eq!(path("\\??\\C:\\a*"), Err(0xC000_0033));
    assert_eq!(path("\\??\\C:\\a/b"), Err(0xC000_0033));
    assert_eq!(path("C:\\a"), Err(0xC000_003B));
}

#[test_case]
fn keeps_regions_apart() {
    let region = |start, end| Region { start, end, image: false, protection: 4, thread: 0 };
    let mut regions = Regions::new();
    assert!(regions.add(region(0x30, 0x40)));
    assert!(regions.add(region(0x10, 0x20)));
    assert!(regions.add(region(0x20, 0x30))); // touching both
    for (start, end) in [(0x10, 0x20), (0x0, 0x11), (0x3F, 0x50), (0x0, 0x50), (0x18, 0x19), (0x50, 0x50), (0x60, 0x50)] {
        assert!(!regions.add(region(start, end)), "{:#x} to {:#x}", start, end);
    }
    assert_eq!(regions.at(0xF), None);
    assert_eq!(regions.at(0x1F), Some(region(0x10, 0x20)));
    assert_eq!(regions.at(0x40), None);
    assert_eq!(regions.around(0x20, 0x30), Some(region(0x20, 0x30)));
    assert_eq!(regions.around(0x20, 0x31), None);
    regions.remove(0x20);
    assert_eq!(regions.first_in(0x20, 0x31), Some(region(0x30, 0x40)));
    assert_eq!(regions.first_in(0x20, 0x30), None);
}

// ------------------------------------------------------------
// What threads wait for (src/waitable.rs)
// ------------------------------------------------------------

/// Thread `number`, which nobody else has the pid of: waking it does nothing.
fn waiter(number: u64, objects: &[&Arc<Waitable>], all: bool) -> Arc<Waiter> {
    let pid = number << 40;
    Waiter::new(Waitable::thread(pid), pid, objects.iter().map(|&object| object.clone()).collect(), all)
}

const GOT: Option<Waited> = Some(Waited::Got { index: 0, abandoned: false });

#[test_case]
fn hands_over_as_often_as_it_is_set() {
    // Two threads wait for an event that lets one go on each time. Neither runs
    // in between.
    let event = Waitable::event(false, false);
    let (first, second) = (waiter(1, &[&event], false), waiter(2, &[&event], false));
    first.join();
    second.join();
    event.set(true);
    assert_eq!((first.result(), second.result()), (GOT, None));
    event.set(true);
    assert_eq!(second.result(), GOT);
    // Nobody is left to take the third.
    assert!(!event.set(true));
    assert!(event.set(false));
    // Who has left gets nothing.
    let third = waiter(3, &[&event], false);
    third.join();
    third.leave();
    event.set(true);
    assert_eq!(third.result(), None);
}

#[test_case]
fn takes_all_or_nothing() {
    let (semaphore, mutex, event) = (Waitable::semaphore(1, 2), Waitable::mutex(), Waitable::event(true, false));
    let thread = Waitable::thread(1 << 40);
    let all = Waiter::new(thread.clone(), 1 << 40, alloc::vec![semaphore.clone(), mutex.clone(), event.clone()], true);
    all.join();
    // It has none of them yet, so another can have the semaphore.
    let other = waiter(2, &[&semaphore], false);
    other.join();
    assert_eq!((all.result(), other.result()), (None, GOT));
    event.set(true);
    assert_eq!(all.result(), None);
    assert_eq!(semaphore.add(1), Some(0));
    assert_eq!(all.result(), GOT);
    let (next, late) = (waiter(3, &[&semaphore, &mutex], false), waiter(4, &[&mutex], false));
    next.join();
    late.join();
    assert_eq!(next.result(), None);
    // It ends without giving the mutex back, and the next one hears of that.
    thread.ended();
    assert_eq!(next.result(), Some(Waited::Got { index: 1, abandoned: true }));
    assert_eq!(late.result(), None);
    assert_eq!(semaphore.add(3), None);
    assert_eq!(semaphore.add(2), Some(0));
}
