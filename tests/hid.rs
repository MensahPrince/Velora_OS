// ============================================================
// tests/hid.rs
// Mice, keyboards and tablets without any: the test plays them. See
// src/hid.rs.
// ============================================================

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(velora_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use velora_os::memory::{self, GlobalFrameAllocator};
use velora_os::hid::{Decoder, Kinds, Layout, News, FARTHEST};
use velora_os::hid::keys;
use velora_os::input::{ABS_X, ABS_Y, BTN_LEFT, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, REL_WHEEL, REL_WHEEL_HI_RES, REL_X, REL_Y};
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

/// A real one (0581:0101): five buttons, and a wheel, in report 1.
const MOUSE: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x95, 0x05,
    0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x03, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x80, 0x25, 0x7F, 0x75, 0x08,
    0x95, 0x03, 0x81, 0x06, 0xC0, 0xC0,
];
/// The keyboard in the HID specification, appendix E.6.
const KEYBOARD: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01,
    0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0,
];
/// What a wireless receiver's second part is like: a mouse with 12-bit
/// movements in report 2, media keys in report 3 and system keys in 4.
const RECEIVER: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x02, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x10, 0x15, 0x00, 0x25, 0x01, 0x95, 0x10,
    0x75, 0x01, 0x81, 0x02, 0x05, 0x01, 0x16, 0x01, 0xF8, 0x26, 0xFF, 0x07, 0x75, 0x0C, 0x95, 0x02, 0x09, 0x30, 0x09, 0x31, 0x81, 0x06, 0x15, 0x81,
    0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x09, 0x38, 0x81, 0x06, 0x05, 0x0C, 0x0A, 0x38, 0x02, 0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0, 0x05, 0x0C, 0x09,
    0x01, 0xA1, 0x01, 0x85, 0x03, 0x75, 0x10, 0x95, 0x02, 0x15, 0x01, 0x26, 0x8C, 0x02, 0x19, 0x01, 0x2A, 0x8C, 0x02, 0x81, 0x00, 0xC0, 0x05, 0x01,
    0x09, 0x80, 0xA1, 0x01, 0x85, 0x04, 0x75, 0x02, 0x95, 0x01, 0x15, 0x01, 0x25, 0x03, 0x09, 0x82, 0x09, 0x81, 0x09, 0x83, 0x81, 0x60, 0x75, 0x06,
    0x81, 0x03, 0xC0,
];
/// A virtual PC's mouse: places from 0 to 32767, and a wheel.
const TABLET: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01,
    0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x7F, 0x35, 0x00, 0x46, 0xFF, 0x7F,
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x35, 0x00, 0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
    0xC0, 0xC0,
];
/// A touch screen for two fingers: touching, 5 bits of nothing much, which
/// finger, and places up to 4095 and 2047.
fn screen() -> Vec<u8> {
    const FINGER: &[u8] = &[
        0x05, 0x0D, 0x09, 0x22, 0xA1, 0x02, 0x09, 0x42, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x95, 0x07, 0x81, 0x03, 0x09, 0x51,
        0x75, 0x08, 0x95, 0x01, 0x25, 0x7F, 0x81, 0x02, 0x05, 0x01, 0x75, 0x10, 0x26, 0xFF, 0x0F, 0x09, 0x30, 0x81, 0x02, 0x26, 0xFF, 0x07, 0x09, 0x31,
        0x81, 0x02, 0xC0,
    ];
    [&[0x05, 0x0D, 0x09, 0x04, 0xA1, 0x01, 0x85, 0x01][..], FINGER, FINGER, &[0xC0]].concat()
}

fn all() -> [Vec<u8>; 5] {
    [MOUSE.to_vec(), KEYBOARD.to_vec(), RECEIVER.to_vec(), TABLET.to_vec(), screen()]
}

fn key(number: u32) -> u32 {
    7 << 16 | number
}

#[test_case]
fn a_real_mouse() {
    let layout = Layout::read(MOUSE).unwrap();
    assert_eq!(layout.longest, 5);
    assert_eq!(layout.kinds(), Kinds { mouse: true, ..Kinds::default() });
    let mut mouse = Decoder::new(layout);
    assert_eq!(mouse.read(&[1, 0x01, 5, 0xFD, 0]).mouse, [(EV_KEY, BTN_LEFT, 1), (EV_REL, REL_X, 5), (EV_REL, REL_Y, -3)]);
    assert_eq!(mouse.read(&[1, 0x03, 0, 0, 1]).mouse, [(EV_KEY, BTN_RIGHT, 1), (EV_REL, REL_WHEEL, 1), (EV_REL, REL_WHEEL_HI_RES, 120)]);
    // Another report's number, nothing, and only a number.
    for report in [&[2, 0, 1, 1, 0][..], &[]] {
        assert_eq!(mouse.read(report), News::default());
    }
    // Pulled out with both buttons down.
    assert_eq!(mouse.release().mouse, [(EV_KEY, BTN_LEFT, 0), (EV_KEY, BTN_RIGHT, 0)]);
    assert_eq!(mouse.release(), News::default());
}

#[test_case]
fn a_keyboard() {
    for layout in [Layout::read(KEYBOARD).unwrap(), Layout::simple(true)] {
        assert!(layout.kinds().keyboard && !layout.kinds().mouse && layout.longest == 8);
        let mut keyboard = Decoder::new(layout);
        // Shift, then A, then B as well; A goes up as C goes down.
        assert_eq!(keyboard.read(&[2, 0, 0, 0, 0, 0, 0, 0]).keys, [(key(0xE1), true)]);
        assert_eq!(keyboard.read(&[2, 0, 4, 0, 0, 0, 0, 0]).keys, [(key(4), true)]);
        assert_eq!(keyboard.read(&[2, 0, 5, 4, 0, 0, 0, 0]).keys, [(key(5), true)]);
        assert_eq!(keyboard.read(&[2, 0, 5, 6, 0, 0, 0, 0]).keys, [(key(4), false), (key(6), true)]);
        // Too many at once: nothing changes. The same again: nothing either.
        assert_eq!(keyboard.read(&[2, 0, 1, 1, 1, 1, 1, 1]), News::default());
        assert_eq!(keyboard.read(&[2, 0, 6, 5, 0, 0, 0, 0]), News::default());
        assert_eq!(keyboard.read(&[0; 8]).keys, [(key(0xE1), false), (key(6), false), (key(5), false)]);
    }
}

#[test_case]
fn a_receiver_with_several_reports() {
    let layout = Layout::read(RECEIVER).unwrap();
    assert_eq!(layout.kinds(), Kinds { mouse: true, more_keys: true, ..Kinds::default() });
    let mut receiver = Decoder::new(layout);
    // 12 bits each: 300 right and 2 up.
    let (x, y) = (300u32, (-2i32 as u32) & 0xFFF);
    let packed = (x | y << 12).to_le_bytes();
    let report = [2, 1, 0, packed[0], packed[1], packed[2], 0xFF, 0];
    assert_eq!(receiver.read(&report).mouse, [(EV_KEY, BTN_LEFT, 1), (EV_REL, REL_X, 300), (EV_REL, REL_Y, -2), (EV_REL, REL_WHEEL, -1), (EV_REL, REL_WHEEL_HI_RES, -120)]);
    // Louder, while the button stays down.
    let louder = 0xC << 16 | 0xE9;
    assert_eq!(receiver.read(&[3, 0xE9, 0, 0, 0]), News { keys: [(louder, true)].to_vec(), ..News::default() });
    assert_eq!(receiver.read(&[3, 0, 0, 0, 0]).keys, [(louder, false)]);
    // Its first system key is "sleep", and 0 is none.
    assert_eq!(receiver.read(&[4, 1]).keys, [(1 << 16 | 0x82, true)]);
    assert_eq!(receiver.read(&[4, 0]).keys, [(1 << 16 | 0x82, false)]);
    assert_eq!(receiver.release().mouse, [(EV_KEY, BTN_LEFT, 0)]);
}

#[test_case]
fn places() {
    let layout = Layout::read(TABLET).unwrap();
    assert_eq!(layout.kinds(), Kinds { places: true, ..Kinds::default() });
    let mut tablet = Decoder::new(layout);
    let news = tablet.read(&[1, 0xFF, 0x7F, 0x00, 0x40, 1]);
    assert!(news.mouse.is_empty());
    assert_eq!(news.places, [(EV_ABS, ABS_X, FARTHEST), (EV_ABS, ABS_Y, 0x4000), (EV_KEY, BTN_LEFT, 1), (EV_REL, REL_WHEEL, 1), (EV_REL, REL_WHEEL_HI_RES, 120)]);
    // Out of its range, and cut short: no place.
    assert_eq!(tablet.read(&[1, 0xFF, 0xFF, 0, 0, 0]), News::default());
    assert_eq!(tablet.read(&[1, 1, 0]), News::default());

    let layout = Layout::read(&screen()).unwrap();
    assert_eq!((layout.longest, layout.kinds()), (13, Kinds { places: true, ..Kinds::default() }));
    let mut screen = Decoder::new(layout);
    // The first finger's place counts.
    assert_eq!(screen.read(&[1, 1, 0, 0xFF, 0x0F, 0, 0, 1, 1, 5, 0, 5, 0]).places, [(EV_ABS, ABS_X, FARTHEST), (EV_ABS, ABS_Y, 0), (EV_KEY, BTN_LEFT, 1)]);
}

#[test_case]
fn a_touchpads_fingers_are_no_screen() {
    let mut description = screen();
    description[3] = 0x05;
    assert_eq!(Layout::read(&description), None);
    // With a mouse beside it, it's that.
    description.extend_from_slice(MOUSE);
    assert_eq!(Layout::read(&description).unwrap().kinds(), Kinds { mouse: true, ..Kinds::default() });
}

#[test_case]
fn wrong_descriptions_do_no_harm() {
    // Every byte changed in a few ways, and cut short at every place: what
    // comes of it doesn't matter, but reading reports by it has to end well.
    for description in all() {
        for at in 0..description.len() {
            let mut wrong = description.clone();
            for value in [0, 1, 0x7F, 0x80, 0xFE, 0xFF, description[at] ^ 1, description[at] ^ 0x10] {
                wrong[at] = value;
                try_out(&wrong);
            }
            try_out(&description[..at]);
        }
    }
    for wrong in [
        &[0xFE][..], &[0xFE, 0xFF], &[0xA4; 100], &[0xB4; 100], &[0xA1; 100], &[0xC0; 9],
        // Reports without end, and with elements of 4 billion bits.
        &[0x05, 1, 0x09, 0x30, 0x75, 0x20, 0x97, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x02],
        &[0x05, 1, 0x09, 0x30, 0x95, 1, 0x77, 0xFF, 0xFF, 0xFF, 0xFF, 0x81, 0x02],
    ] {
        try_out(wrong);
    }
}

fn try_out(description: &[u8]) {
    let Some(layout) = Layout::read(description) else { return };
    assert!(layout.longest <= 1025);
    let mut decoder = Decoder::new(layout);
    for number in [0, 1, 2, 3, 0xFF] {
        for fill in [0xFF, 0, 0x55] {
            let mut report = [fill; 24];
            report[0] = number;
            decoder.read(&report);
            decoder.read(&report[..3]);
        }
    }
    decoder.release();
}

#[test_case]
fn keys_have_their_old_codes() {
    // One from each row, and the ends of the table.
    for (number, code) in [(4, 0x1E), (0x1D, 0x2C), (0x1E, 0x02), (0x27, 0x0B), (0x28, 0x1C), (0x2C, 0x39), (0x31, 0x2B), (0x38, 0x35), (0x39, 0x3A), (0x3A, 0x3B), (0x45, 0x58), (0x47, 0x46), (0x53, 0x45), (0x57, 0x4E), (0x59, 0x4F), (0x61, 0x49), (0x63, 0x53), (0x64, 0x56), (0xE0, 0x1D), (0xE5, 0x36)] {
        assert_eq!(keys::code(key(number)), Some((code, false)), "{number:x}");
    }
    for (number, code) in [(0x4F, 0x4D), (0x52, 0x48), (0x4C, 0x53), (0x58, 0x1C), (0xE4, 0x1D)] {
        assert_eq!(keys::code(key(number)), Some((code, true)), "{number:x}");
    }
    for none in [0, 3, key(0), key(3), key(0x48), key(0x67), key(0xE8), key(0xFFFF), 0xC << 16, !0] {
        assert_eq!(keys::code(none), None, "{none:x}");
    }
}
