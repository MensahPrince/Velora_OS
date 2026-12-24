// ============================================================
// tests/usb.rs
// USB without a controller: the test plays its part. See src/usb/.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use velora_os::memory::{self, GlobalFrameAllocator};
use velora_os::usb::ports::{self, Group};
use velora_os::usb::ring::{Entry, Events, Ring, CHAIN, CYCLE, TOGGLE};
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

const ADDRESS: u64 = 0x1_2345_6000;
const NORMAL: u32 = 1;
const LINK: u32 = 6;

fn read(memory: &[Entry], index: usize) -> Entry {
    unsafe { (&memory[index] as *const Entry).read_volatile() }
}

/// The controller, taking entries from a ring.
struct Taker {
    next: usize,
    cycle: u32,
}

impl Taker {
    /// Everything it may take, with the address of each, and whether the
    /// links between were chained as what's around them.
    fn take(&mut self, memory: &[Entry]) -> Vec<(Entry, u64)> {
        let (mut taken, mut chained) = (Vec::new(), false);
        loop {
            let entry = read(memory, self.next);
            if entry.0[3] & CYCLE != self.cycle {
                assert!(!chained, "half of a transfer");
                return taken;
            }
            if entry.kind() == LINK {
                assert_eq!(entry.address(), ADDRESS);
                assert_eq!(entry.0[3] & CHAIN != 0, chained);
                assert!(entry.0[3] & TOGGLE != 0);
                self.next = 0;
                self.cycle ^= CYCLE;
                continue;
            }
            chained = entry.0[3] & CHAIN != 0;
            taken.push((entry, ADDRESS + self.next as u64 * 16));
            self.next += 1;
        }
    }
}

#[test_case]
fn an_entry_has_its_parts_where_they_belong() {
    let entry = Entry::new(23, 0x1122_3344_5566_7780, 9, CHAIN | CYCLE);
    // (Its cycle bit is the ring's business.)
    assert_eq!(entry.0, [0x5566_7780, 0x1122_3344, 9, 23 << 10 | CHAIN]);
    assert_eq!((entry.kind(), entry.address()), (23, 0x1122_3344_5566_7780));
    assert_eq!(Entry([0, 0, 13 << 24 | 0x1234, 0]).code(), 13);
}

#[test_case]
fn a_ring_goes_round_many_times() {
    for length in [4usize, 5, 8, 256] {
        let mut memory = vec![Entry::default(); length];
        let mut ring = unsafe { Ring::new(memory.as_mut_ptr(), ADDRESS, length) };
        let mut taker = Taker { next: 0, cycle: CYCLE };
        assert_eq!(ring.start(), ADDRESS | 1);
        assert!(taker.take(&memory).is_empty());
        let mut number = 0;
        for round in 0..3 * length {
            // From one entry up to as many as fit, so that some of them
            // go past the link.
            let count = 1 + round % (length - 2);
            let entries: Vec<Entry> = (0..count)
                .map(|i| Entry::new(NORMAL, number + i as u64, i as u32, if i + 1 < count { CHAIN } else { 0 }))
                .collect();
            let last = ring.add(&entries).unwrap();
            let taken = taker.take(&memory);
            assert_eq!(taken.len(), count);
            for (i, (entry, _)) in taken.iter().enumerate() {
                assert_eq!((entry.kind(), entry.address(), entry.0[2]), (NORMAL, number + i as u64, i as u32));
            }
            assert_eq!(taken[count - 1].1, last);
            assert_eq!(ring.start(), ADDRESS + taker.next as u64 * 16 | taker.cycle as u64);
            number += count as u64;
        }
    }
}

#[test_case]
fn a_ring_refuses_what_does_not_fit() {
    let mut memory = vec![Entry::default(); 8];
    let mut ring = unsafe { Ring::new(memory.as_mut_ptr(), ADDRESS, 8) };
    assert_eq!(ring.add(&[]), None);
    assert_eq!(ring.add(&[Entry::new(NORMAL, 0, 0, 0); 7]), None);
    assert!(memory.iter().all(|entry| *entry == Entry::default()));
    assert!(ring.add(&[Entry::new(NORMAL, 0, 0, 0); 6]).is_some());
}

#[test_case]
fn events_are_taken_once_and_in_order() {
    let length = 4;
    let mut memory = vec![Entry::default(); length];
    let at = memory.as_mut_ptr();
    let mut events = unsafe { Events::new(at, ADDRESS, length) };
    let (mut next, mut cycle, mut number) = (0, CYCLE, 0u32);
    assert_eq!(events.take(), None);
    for round in 0..20 {
        let count = 1 + round % length;
        for i in 0..count {
            let entry = Entry([number + i as u32, 0, 0, 33 << 10 | cycle]);
            unsafe { at.add(next).write_volatile(entry) };
            next += 1;
            if next == length {
                (next, cycle) = (0, cycle ^ CYCLE);
            }
        }
        for _ in 0..count {
            assert_eq!(events.take().unwrap().0[0], number);
            number += 1;
        }
        assert_eq!(events.take(), None);
        assert_eq!(events.taken(), ADDRESS + next as u64 * 16);
    }
}

#[test_case]
fn a_port_is_not_switched_off_by_writing_to_it() {
    // Connected, enabled, powered, at 480 Mb/s, and all that can change has.
    let state = 1 | 1 << 1 | 1 << 9 | 3 << 10 | 0x7F << 17 | 1 << 26;
    assert_eq!(ports::with(state, 0), 1 << 9 | 1 << 26);
    assert_eq!(ports::with(state, state & ports::CHANGES), 1 << 9 | 1 << 26 | 0x7F << 17);
    assert_eq!(ports::with(!0, 0) & (ports::ENABLED | 1 << 4 | 1 << 16 | 1 << 31 | ports::CHANGES), 0);
    assert_eq!(ports::speed(state), "480 Mb/s");
    for speed in 0..16 {
        ports::speed(speed << 10);
    }
}

#[test_case]
fn ports_are_told_apart() {
    let name = u32::from_le_bytes(*b"USB ");
    let two = Group::read([0x0200_0802, name, 12 << 8 | 1]);
    let three = Group::read([0x0310_0002, name, 6 << 8 | 13]);
    assert_eq!(two, Some(Group { usb: 2, first: 1, count: 12 }));
    assert_eq!(three, Some(Group { usb: 3, first: 13, count: 6 }));
    let kinds = ports::kinds(&[two.unwrap(), three.unwrap()], 18);
    assert_eq!(kinds, [vec![2; 12], vec![3; 6]].concat());
    // A kind there isn't, another name, no ports, or from port 0 on.
    assert_eq!(Group::read([0x0400_0002, name, 1 << 8 | 1]), None);
    assert_eq!(Group::read([0x0200_0002, name + 1, 1 << 8 | 1]), None);
    assert_eq!(Group::read([0x0200_0002, name, 1]), None);
    assert_eq!(Group::read([0x0200_0002, name, 1 << 8]), None);
}

#[test_case]
fn ports_nobody_describes_or_two_do_are_left_alone() {
    let two = Group { usb: 2, first: 2, count: 3 };
    let three = Group { usb: 3, first: 4, count: 255 };
    assert_eq!(ports::kinds(&[two, three], 6), [0, 2, 2, 0, 3, 3]);
    assert_eq!(ports::kinds(&[two, two], 4), [0, 2, 2, 2]);
    assert!(ports::kinds(&[], 0).is_empty());
}
