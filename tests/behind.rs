// ============================================================
// tests/behind.rs
// The line that writes to a stick wait in. See src/behind/line.rs.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use velora_os::behind::line::Line;
use velora_os::memory::{self, GlobalFrameAllocator};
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

/// Random writes, reads and barriers against a plain copy, while a
/// "stick" gets the batches one by one. Pulled out after any of them, it
/// has to have what was there at some barrier, with none left out.
#[test_case]
fn the_line_keeps_the_order() {
    const PIECES: usize = 8;
    let mut line: Line<Vec<u8>> = Line::new();
    let (mut now, mut stick) = ([0u8; PIECES], [0u8; PIECES]);
    // What was there at each barrier, by the number of the batch.
    let mut at_barrier: BTreeMap<u64, [u8; PIECES]> = BTreeMap::new();
    let mut random = 12345u64;
    let mut next = |limit: u64| {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (random >> 33) % limit
    };
    let mut closed = false;
    for step in 0..20_000u32 {
        let piece = next(PIECES as u64);
        match next(10) {
            0..=4 => {
                let value = step as u8;
                let memory = (!line.has_place(piece)).then(|| vec![0u8; 1]);
                line.write(piece, &[value], memory);
                now[piece as usize] = value;
            }
            5..=6 => {
                let there = line.read(piece).map_or(stick[piece as usize], |data| data[0]);
                assert_eq!(there, now[piece as usize]);
            }
            // (Not without end: there's little memory here.)
            7 if line.batches.len() < 6 => {
                let number = line.barrier();
                at_barrier.insert(number, now);
            }
            8 if !closed => closed = line.close_first().is_some(),
            _ if closed => {
                closed = false;
                let batch = line.finish_first().unwrap();
                batch.pieces.iter().for_each(|(piece, data)| stick[*piece as usize] = data[0]);
                if batch.barrier {
                    assert_eq!(stick, at_barrier[&batch.number]);
                    at_barrier.retain(|number, _| *number > batch.number);
                    assert!(!line.unstored);
                }
            }
            _ => {}
        }
    }
    while line.finish_first().is_some_and(|batch| {
        batch.pieces.iter().for_each(|(piece, data)| stick[*piece as usize] = data[0]);
        true
    }) {}
    assert_eq!(stick, now);
    assert_eq!(line.len(), 0);
    assert_eq!(line.done, line.last);
}
