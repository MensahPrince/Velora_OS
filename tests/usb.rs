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
use velora_os::partitions::{self, Partition};
use velora_os::usb::describe;
use velora_os::usb::hub;
use velora_os::usb::ports::{self, Group};
use velora_os::usb::ring::{Entry, Events, Ring, CHAIN, CYCLE, TOGGLE};
use velora_os::usb::storage::{self, Trouble};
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
    assert_eq!(ports::speed_name(ports::speed(state)), "480 Mb/s");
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

/// A tablet, as QEMU's says it is.
const ABOUT: [u8; 18] = [18, 1, 0, 2, 0, 0, 0, 64, 0x27, 0x06, 1, 0, 0, 0, 1, 2, 3, 1];
/// Its parts: a mouse, another setting of it, an endpoint, and storage.
const PARTS: [u8; 43] = [
    9, 2, 43, 0, 2, 1, 0, 0xA0, 50, //
    9, 4, 0, 0, 1, 3, 1, 2, 0, //
    9, 4, 0, 1, 1, 3, 1, 1, 0, //
    7, 5, 0x81, 3, 8, 0, 4, //
    9, 4, 1, 0, 2, 8, 6, 80, 0,
];

#[test_case]
fn a_device_says_what_it_is() {
    let device = describe::device(&ABOUT).unwrap();
    assert_eq!((device.vendor, device.product, device.maker, device.name), (0x0627, 1, 1, 2));
    assert_eq!(describe::parts(&PARTS), [[3, 1, 2], [8, 6, 80]]);
    assert_eq!(describe::kind(device.class, &describe::parts(&PARTS)), "mouse, storage");
    assert_eq!(describe::kind([0xFF, 0, 0], &[]), "of a kind of its own");
}

#[test_case]
fn descriptions_cut_off_or_wrong_are_not_believed() {
    for length in 0..ABOUT.len() {
        assert_eq!(describe::device(&ABOUT[..length]), None);
    }
    for length in 0..PARTS.len() {
        // The storage is there only if all of it is.
        assert!(!describe::parts(&PARTS[..length]).contains(&[8, 6, 80]));
    }
    // Any byte wrong: whatever comes of it, it comes to an end.
    for at in 0..PARTS.len() {
        for value in 0..=255 {
            let mut wrong = PARTS;
            wrong[at] = value;
            assert!(describe::parts(&wrong).len() <= PARTS.len() / 9);
        }
    }
    // Longer than it is.
    let mut long = PARTS;
    long[2..4].copy_from_slice(&[0xFF, 0xFF]);
    assert_eq!(describe::parts(&long).len(), 2);
}

#[test_case]
fn packets_are_as_long_as_the_speed_allows() {
    let with = |size: u8| [18, 1, 0, 2, 0, 0, 0, size];
    // 12 Mb/s, 1.5, 480, and USB 3's.
    for (speed, right) in [(1, &[8u8, 16, 32, 64][..]), (2, &[8]), (3, &[64]), (4, &[9]), (5, &[9])] {
        for size in 0..=255 {
            let wanted = right.contains(&size).then_some(if speed >= 4 { 512 } else { size as u32 });
            assert_eq!(describe::packet(&with(size), speed), wanted);
        }
    }
    assert_eq!(describe::packet(&with(64)[..7], 3), None);
    assert_eq!(describe::packet(&[0; 8], 3), None);
}

#[test_case]
fn texts_do_nothing_to_a_terminal() {
    let block = |text: &str| {
        let mut bytes = vec![0, 3];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes[0] = bytes.len() as u8;
        bytes
    };
    assert_eq!(describe::text(&block(" Stick é €\0")).as_deref(), Some("Stick é €"));
    assert_eq!(describe::text(&block("a\x1b[2J\nb\u{9b}c\u{202e}d")).as_deref(), Some("a[2Jbcd"));
    assert_eq!(describe::text(&block("\n \0")), None);
    // Half a pair, half a letter, a wrong length, a wrong kind, nothing.
    assert_eq!(describe::text(&[4, 3, 0x00, 0xD8]).as_deref(), Some("?"));
    assert_eq!(describe::text(&[5, 3, b'a', 0, b'b']).as_deref(), Some("a"));
    assert_eq!(describe::text(&[255, 3, b'a', 0]).as_deref(), Some("a"));
    assert_eq!(describe::text(&[0, 3, b'a', 0]), None);
    assert_eq!(describe::text(&[4, 2, b'a', 0]), None);
    assert_eq!(describe::text(&[]), None);
    assert_eq!(describe::language(&[4, 3, 9, 4]), Some(0x0409));
    assert_eq!(describe::language(&[2, 3, 9, 4]), None);
}

#[test_case]
fn a_stick_is_found_among_the_parts() {
    let with = |packet: u16, more: &[u8]| {
        let [low, high] = packet.to_le_bytes();
        let mut bytes = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 2, 8, 6, 0x50, 0];
        bytes.extend([7, 5, 0x81, 2, low, high, 0]);
        bytes.extend(more);
        bytes.extend([7, 5, 0x02, 2, low, high, 0]);
        bytes.extend(more);
        bytes[2] = bytes.len() as u8;
        bytes
    };
    let found = describe::storage(&with(512, &[]), 3).unwrap();
    assert_eq!((found.configuration, found.interface), (1, 0));
    assert_eq!((found.gives.address, found.takes.address, found.gives.packet, found.gives.burst), (0x81, 0x02, 512, 0));
    assert_eq!(describe::storage(&with(1024, &[6, 0x30, 15, 0, 0, 0]), 4).unwrap().takes.burst, 15);
    // Packets of a length that its speed doesn't have.
    assert_eq!(describe::storage(&with(512, &[]), 4), None);
    assert_eq!(describe::storage(&with(0, &[]), 3), None);
    // A mouse isn't one, and neither is half of one.
    assert_eq!(describe::storage(&PARTS, 3), None);
    let whole = with(512, &[]);
    for length in 0..whole.len() {
        assert_eq!(describe::storage(&whole[..length], 3), None);
    }
    for at in 0..whole.len() {
        for value in 0..=255 {
            let mut wrong = whole.clone();
            wrong[at] = value;
            if let Some(found) = describe::storage(&wrong, 3) {
                assert!(found.gives.address & 0xF != 0 && found.takes.address & 0xF != 0 && found.gives.packet == 512);
            }
        }
    }
}

#[test_case]
fn a_stick_has_its_commands_wrapped() {
    let (command, length) = storage::sectors_command(0x0102_0304, 0x80, false);
    assert_eq!(command[..length], [0x28, 0, 1, 2, 3, 4, 0, 0, 0x80, 0]);
    let wrapped = storage::wrap(7, 65536, true, &command[..length]);
    assert_eq!(wrapped[..15], [b'U', b'S', b'B', b'C', 7, 0, 0, 0, 0, 0, 1, 0, 0x80, 0, 10]);
    assert_eq!(wrapped[15..25], command[..10]);
    assert_eq!(storage::wrap(7, 0, true, &storage::ARE_YOU_READY)[8..15], [0, 0, 0, 0, 0, 0, 6]);
    // Writing: the same, but the data goes the other way.
    assert_eq!(storage::wrap(7, 512, false, &command[..length])[8..15], [0, 2, 0, 0, 0, 0, 10]);
    assert_eq!(storage::sectors_command(9, 1, true).0[..10], [0x2A, 0, 0, 0, 0, 9, 0, 0, 1, 0]);
    assert_eq!(storage::sectors_command(1 << 32, 1, true).0[..10], [0x8A, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
    // The last one that the short way reaches, and the first it doesn't.
    assert_eq!(storage::sectors_command(u32::MAX as u64, 1, false).1, 10);
    let (command, length) = storage::sectors_command(u32::MAX as u64, 2, false);
    assert_eq!(command[..length], [0x88, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 2, 0, 0]);

    let mut status = *b"USBS\x07\0\0\0\0\0\0\0\0";
    assert_eq!(storage::worked(7, &status), Some(true));
    assert_eq!(storage::worked(8, &status), None);
    assert_eq!(storage::worked(7, &status[..12]), None);
    status[12] = 1;
    assert_eq!(storage::worked(7, &status), Some(false));
    status[12] = 2;
    assert_eq!(storage::worked(7, &status), None);

    assert_eq!(storage::capacity(&[0, 0, 0xFF, 0xFF, 0, 0, 2, 0]), Some((65536, 512)));
    assert_eq!(storage::capacity(&[0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 2, 0]), None);
    let mut sense = [0; storage::SENSE];
    for (key, code, wanted) in [(6, 0x29, Trouble::NotYet), (6, 0x28, Trouble::Changed), (2, 0x3A, Trouble::Empty), (7, 0x27, Trouble::Protected), (3, 0x11, Trouble::Other(3, 0x11, 0))] {
        (sense[0], sense[2], sense[12]) = (0x70, key, code);
        assert_eq!(storage::trouble(&sense), wanted);
    }
}

/// A disk of `size` sectors with these at its beginning.
fn divided(size: u64, sectors: &[[u8; 512]]) -> Vec<Partition> {
    partitions::find(size, |at, to: &mut [u8]| {
        assert!(at < size && to.len() == 512);
        to.copy_from_slice(sectors.get(at as usize).unwrap_or(&[0; 512]));
        Ok::<(), ()>(())
    })
    .unwrap()
}

#[test_case]
fn a_disk_is_divided_as_its_table_says() {
    let mut mbr = [0u8; 512];
    let mut entry = |index: usize, kind: u8, start: u32, sectors: u32| {
        let at = 446 + index * 16;
        mbr[at + 4] = kind;
        mbr[at + 8..at + 12].copy_from_slice(&start.to_le_bytes());
        mbr[at + 12..at + 16].copy_from_slice(&sectors.to_le_bytes());
    };
    entry(0, 0x0C, 2048, 1000);
    entry(1, 0x83, u32::MAX, u32::MAX); // past its end
    entry(2, 0x05, 4000, 10); // others inside
    entry(3, 0x83, 9999, 1);
    (mbr[510], mbr[511]) = (0x55, 0xAA);
    let wanted = [Partition { number: 1, start: 2048, sectors: 1000 }, Partition { number: 4, start: 9999, sectors: 1 }];
    assert_eq!(divided(10000, &[mbr]), wanted);
    assert_eq!(divided(9999, &[mbr]), wanted[..1]);
    // One volume on all of it, no table, nothing at all.
    let mut volume = mbr;
    volume[82..87].copy_from_slice(b"FAT32");
    assert_eq!(divided(10000, &[volume]), []);
    assert_eq!(divided(10000, &[[0xFF; 512]]), []);
    assert_eq!(divided(0, &[]), []);

    let (mut first, mut header, mut table) = (mbr, [0u8; 512], [0u8; 512]);
    first[446 + 4] = 0xEE;
    header[..8].copy_from_slice(b"EFI PART");
    header[72] = 2;
    header[80..84].copy_from_slice(&u32::MAX.to_le_bytes());
    header[84] = 128;
    for (index, start, last) in [(0usize, 2048u64, 3000u64), (2, 100, 50), (3, 9000, 9999)] {
        table[index * 128] = 1;
        table[index * 128 + 32..index * 128 + 40].copy_from_slice(&start.to_le_bytes());
        table[index * 128 + 40..index * 128 + 48].copy_from_slice(&last.to_le_bytes());
    }
    let wanted = [Partition { number: 1, start: 2048, sectors: 953 }, Partition { number: 4, start: 9000, sectors: 1000 }];
    assert_eq!(divided(10000, &[first, header, table]), wanted);
    header[72..80].fill(0xFF);
    assert_eq!(divided(10000, &[first, header, table]), []);
    header[84] = 0;
    assert_eq!(divided(10000, &[first, header, table]), []);
}

/// A hub's configuration, with one endpoint for its reports.
const HUB: [u8; 25] = [9, 2, 25, 0, 1, 1, 0, 0xE0, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 1, 0, 12];

#[test_case]
fn a_hub_is_found_by_where_it_reports() {
    let found = describe::hub(&HUB).unwrap();
    assert_eq!((found.configuration, found.address, found.packet, found.interval), (1, 0x81, 1, 12));
    assert_eq!(describe::hub(&PARTS), None);
    assert_eq!(describe::storage(&HUB, 3), None);
    for length in 0..HUB.len() {
        assert_eq!(describe::hub(&HUB[..length]), None);
    }
    for at in 0..HUB.len() {
        for value in 0..=255 {
            let mut wrong = HUB;
            wrong[at] = value;
            if let Some(found) = describe::hub(&wrong) {
                assert!(found.address & 0x80 != 0 && found.address & 0xF != 0 && (1..=1024).contains(&found.packet));
            }
        }
    }
}

#[test_case]
fn a_hub_says_how_many_ports_it_has() {
    let two = [9, 0x29, 4, 0x60, 0, 50, 100, 0, 0xFF];
    assert_eq!(hub::hub(&two, 2), Some(hub::Hub { ports: 4, thinks: 3, power_time: 100 }));
    let three = [12, 0x2A, 4, 0x60, 0, 50, 100, 0, 0, 0, 0, 0];
    assert_eq!(hub::hub(&three, 3), Some(hub::Hub { ports: 4, thinks: 0, power_time: 100 }));
    // The wrong kind, cut off, without ports, or with too many.
    assert_eq!((hub::hub(&two, 3), hub::hub(&three, 2)), (None, None));
    assert_eq!((hub::hub(&two[..6], 2), hub::hub(&three[..11], 3), hub::hub(&[], 2)), (None, None, None));
    let with = |ports| {
        let mut wrong = three;
        wrong[2] = ports;
        hub::hub(&wrong, 3)
    };
    assert_eq!((with(0), with(16)), (None, None));
}

#[test_case]
fn a_hubs_ports_look_like_the_controllers() {
    use ports::{CONNECTED, ENABLED, PLUGGED, POWER, RESET};
    let state = |now: u16, changed: u16, usb| {
        let ([a, b], [c, d]) = (now.to_le_bytes(), changed.to_le_bytes());
        let state = hub::as_register([a, b, c, d], usb);
        (state & !(0xF << 10), ports::speed(state))
    };
    assert_eq!(state(0x103, 1, 2), (CONNECTED | ENABLED | POWER | PLUGGED, 1));
    assert_eq!(state(0x303, 0, 2), (CONNECTED | ENABLED | POWER, 2));
    assert_eq!(state(0x503, 0, 2), (CONNECTED | ENABLED | POWER, 3));
    assert_eq!(state(0x111, 0x10, 2), (CONNECTED | RESET | POWER, 1));
    // (There, bit 9 is the power, and 5 to 8 are how the connection is.)
    assert_eq!(state(0x203, 0, 3), (CONNECTED | ENABLED | POWER, 4));
    assert_eq!(state(0x2A0, 0x40, 3), (POWER, 4));

    let changes = |changed: u8, usb| hub::changes([0, 0, changed, 0], usb).collect::<Vec<u32>>();
    assert_eq!(changes(0, 2), []);
    assert_eq!(changes(0xFF, 2), [16, 17, 18, 19, 20]);
    assert_eq!(changes(0xFF, 3), [16, 19, 20, 29, 25, 26]);
    assert_eq!(changes(0x11, 3), [16, 20]);
}

#[test_case]
fn a_hub_is_asked_as_the_specification_says() {
    // The kind of request, which, and its value.
    assert_eq!(hub::set_port(hub::POWER), 0x0008_0323);
    assert_eq!(hub::set_port(hub::RESET_ALL), 0x001C_0323);
    assert_eq!(hub::clear_port(16), 0x0010_0123);
    assert_eq!(hub::clear_hub(1), 0x0001_0120);
    assert_eq!(hub::set_depth(2), 0x0002_0C20);
    assert_eq!((hub::description(2).0, hub::description(3).0), (0x2900_06A0, 0x2A00_06A0));
    // How often: 2^n times 125 us.
    assert_eq!([(3, 12), (4, 8), (3, 0), (3, 255)].map(|(speed, given)| hub::interval(speed, given)), [11, 7, 0, 15]);
    assert_eq!([(1, 255), (1, 1), (2, 10), (1, 0)].map(|(speed, given)| hub::interval(speed, given)), [10, 3, 6, 3]);
}

#[test_case]
fn the_way_to_a_device_goes_from_hub_to_hub() {
    assert_eq!(hub::route(&[]), 0);
    assert_eq!(hub::route(&[3]), 3);
    assert_eq!(hub::route(&[3, 1, 4]), 0x413);
    assert_eq!(hub::route(&[20, 2]), 0x2F);
    assert_eq!(hub::route(&[1; 9]), 0x11111);
}

#[test_case]
fn mice_and_keyboards_are_found() {
    // A receiver: a keyboard, a mouse and something of its own, each with
    // its description's length and its endpoint.
    let part = |number: u8, kind: [u8; 3], length: u8, endpoint: u8, packet: u8| {
        [&[9, 4, number, 0, 1, kind[0], kind[1], kind[2], 0][..], &[9, 0x21, 0x11, 1, 0, 1, 0x22, length, 0], &[7, 5, endpoint, 3, packet, 0, 8]].concat()
    };
    let parts = [part(0, [3, 1, 1], 59, 0x81, 8), part(1, [3, 1, 2], 148, 0x82, 20), part(2, [3, 0, 0], 93, 0x83, 32), part(3, [8, 6, 0x50], 1, 0x84, 8)].concat();
    let whole = [&[9, 2, 9 + parts.len() as u8, 0, 4, 7, 0, 0xA0, 49][..], &parts].concat();
    let found = describe::inputs(&whole);
    let all: Vec<_> = found.iter().map(|i| (i.configuration, i.interface, i.simple, i.description, i.address, i.packet, i.interval)).collect();
    assert_eq!(all, [(7, 0, Some(true), 59, 0x81, 8, 8), (7, 1, Some(false), 148, 0x82, 20, 8), (7, 2, None, 93, 0x83, 32, 8)]);
    // Two that say they have the same endpoint: only the first.
    let twice = [part(0, [3, 1, 1], 59, 0x81, 8), part(1, [3, 1, 2], 148, 0x81, 20)].concat();
    assert_eq!(describe::inputs(&[&[9, 2, 9 + twice.len() as u8, 0, 2, 1, 0, 0xA0, 49][..], &twice].concat()).len(), 1);
    for at in 0..whole.len() {
        for value in 0..=255 {
            let mut wrong = whole.clone();
            wrong[at] = value;
            for input in describe::inputs(&wrong) {
                assert!((1..=1024).contains(&input.packet) && input.address & 0x80 != 0 && input.address & 0xF != 0);
            }
        }
        describe::inputs(&whole[..at]);
    }
}
