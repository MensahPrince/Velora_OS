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
use velora_os::net::wifi::crypto;
use velora_os::net::wifi::daily::{self, Rules};
use velora_os::net::wifi::firmware::{
    Firmware, FETCHED, HEADER, KIND_ABILITIES, KIND_CALIBRATE, KIND_CHANNELS, KIND_DAILY, KIND_FORMATS, KIND_RADIO, KIND_SETUP, MAGIC, NEXT_PROCESSOR,
};
use velora_os::net::wifi::handshake::{self, GroupKey, Handshake, MasterKey, Secret};
use velora_os::net::wifi::join::{self, Act, Frame, Kind, Member};
use velora_os::net::wifi::membership;
use velora_os::net::wifi::intel::{read_messages, NO_MESSAGE};
use velora_os::net::wifi::networks::{self, Heard, Network, Networks, Security};
use velora_os::net::wifi::tkip::{self, Refused, Tkip};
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
        section(&mut file, kind, 0x100_0000, b"five");
    }
    file
}

#[test_case]
fn firmware_is_read() {
    let firmware = Firmware::parse(whole()).unwrap();
    assert_eq!(firmware.version, "test/1");
    assert_eq!(firmware.radio, 0x0033_0018);
    assert_eq!((firmware.calibrate, firmware.calibrate_daily), ([6, 9], [5, 9]));
    assert_eq!(firmware.fetched().unwrap().map(|s| firmware.data(s)), [&b"four"[..], b"five"]);
    assert!(!firmware.is_understood());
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
    assert_eq!(settings::command((0, 0x98), 0x0102, &[3, 0, 0, 0]), [0x98, 0, 2, 1, 3, 0, 0, 0]);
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

#[test_case]
fn firmware_formats_are_checked() {
    let with = |formats: [u32; 2], abilities: u32, channels: u32| {
        let mut file = whole();
        for (kind, place, flags) in [(KIND_FORMATS, 0, formats[0]), (KIND_FORMATS, 1, formats[1]), (KIND_ABILITIES, 0, abilities), (KIND_ABILITIES, 7, 0)] {
            item(&mut file, kind, &[place, flags].map(u32::to_le_bytes).concat());
        }
        item(&mut file, KIND_CHANNELS, &channels.to_le_bytes());
        Firmware::parse(file).unwrap().is_understood()
    };
    // The 8265's own, and with a later kind of search.
    assert!(with([0xDD9A_FFFB, 0x1CF], 0x9DDF_133F, 52));
    assert!(!with([0xDD9A_FFFB, 0x5CF], 0x9DDF_133F, 52));
    assert!(!with([0xDD9A_FFFB, 0x1CF], 0x9DDF_133B, 52));
    assert!(!with([0xDD9A_FFFB, 0x1CF], 0x9DDF_133F, 0));
}

#[test_case]
fn long_commands_are_written() {
    assert_eq!(settings::command((1, 0x77), 5, &[7; 3]), [0x77, 1, 5, 0, 3, 0, 0, 0, 7, 7, 7]);
    assert_eq!(settings::pieces(0x1000, 8), [(0x1000, 8)]);
    assert_eq!(settings::pieces(0x1000, 20), [(0x1000, 20)]);
    assert_eq!(settings::pieces(0x1000, 21), [(0x1000, 20), (0x1014, 1)]);
    assert_eq!(settings::pieces(0x1000, 4096), [(0x1000, 20), (0x1014, 2048), (0x1814, 2028)]);
}

#[test_case]
fn fetched_part_is_described() {
    let step = daily::fetched(0x5000, 0x10_0000, 159_744).unwrap();
    let words: Vec<u32> = step.data.chunks_exact(4).map(|four| u32::from_le_bytes(four.try_into().unwrap())).collect();
    assert_eq!(words[..9], [0x307, 15, 5, 5, 0x100, 0x108, 0x110, 0x118, 0x120]);
    assert!(words.len() == 36 && words[9..].iter().all(|word| *word == 0));
    assert!(daily::fetched(0, 0, 32 << 15).is_ok());
    for length in [0, 5000, 33 << 15] {
        assert!(daily::fetched(0, 0, length).is_err());
    }
}

#[test_case]
fn calibration_is_sorted() {
    let results: [&[u8]; 7] = [
        &[1, 0, 1, 0, 9], &[4, 0, 2, 0, 1, 0], &[2, 0, 1, 0, 8, 0xEE], &[4, 0, 2, 0, 0, 0],
        &[3, 0, 0, 0], &[5, 0, 3, 0, 0, 0, 1], &[4, 0, 3, 0, 1, 0, 7],
    ];
    let sorted = daily::calibration(results.into_iter()).unwrap();
    assert_eq!(sorted, [&[1, 0, 1, 0, 9][..], &[2, 0, 1, 0, 8], &[4, 0, 2, 0, 0, 0], &[4, 0, 3, 0, 1, 0, 7], &[5, 0, 3, 0, 0, 0, 1]]);
    assert!(daily::calibration(results[..2].iter().copied()).is_err());
    for bad in [&[1u8, 0, 5, 0, 9][..], &[1, 0], &[]] {
        assert!(daily::calibration([results[0], results[2], bad].into_iter()).is_err());
    }
}

const RADIO: Radio = Radio { send: 3, receive: 3, low_band: true, high_band: true };

/// The channels a search asks for.
fn searched(rules: &Rules, radio: &Radio, most: usize) -> Vec<u8> {
    let Some(search) = daily::search([2; 6], radio, rules, most) else { return Vec::new() };
    let count = search.data[45] as usize;
    search.data[48..48 + 8 * count].chunks_exact(8).map(|channel| channel[4]).collect()
}

#[test_case]
fn rules_are_read() {
    // Channels 1, 14, 36 and 181 may be used.
    let flags = |index: usize| matches!(index, 0 | 13 | 14 | 50) as u32 | 0x100;
    let mut answer = [0u32, u32::from_le_bytes([b'E', b'D', 0, 0]), 0, 51].map(u32::to_le_bytes).concat();
    answer.extend((0..51).flat_map(|index| flags(index).to_le_bytes()));
    let rules = Rules::from_answer(&answer).unwrap();
    assert_eq!(rules.country, Some(*b"DE"));
    assert_eq!(searched(&rules, &RADIO, 52), [1, 14, 36, 181]);
    assert_eq!(searched(&rules, &RADIO, 2), [1, 14]);
    assert_eq!(searched(&rules, &Radio { high_band: false, ..RADIO }, 52), [1, 14]);
    assert_eq!(searched(&rules, &Radio { low_band: false, ..RADIO }, 52), [36, 181]);
    assert!(Rules::from_answer(&answer[..answer.len() - 1]).is_none());
    assert!(Rules::from_answer(&answer[..14]).is_none());
    answer[4..6].copy_from_slice(&[0x1B, b'A']);
    assert_eq!(Rules::from_answer(&answer).unwrap().country, None);

    // In the settings, if the firmware doesn't keep them.
    let mut section: Vec<u8> = (0..51).flat_map(|index| (flags(index) as u16).to_le_bytes()).collect();
    assert_eq!(searched(&Rules::from_settings(&section, 0x101B).unwrap(), &RADIO, 52), [1, 14, 36, 181]);
    section.resize(3000, 0);
    section[2 * 0x507] = 7;
    assert!(Rules::from_settings(&section, 0x101B).is_none());
    assert!(Rules::from_settings(&section, 0xE38).is_some());
    assert!(daily::search([2; 6], &RADIO, &Rules::from_settings(&[], 0x101B).unwrap(), 52).is_none());
}

const HEARD: Heard = Heard { channel: 10, strength: -50, time: 7 };

fn beacon(ability: u8, items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut frame = alloc::vec![0; 36];
    frame[0] = 0x80;
    frame[16..22].copy_from_slice(&[2, 4, 6, 8, 10, 12]);
    frame[34] = ability;
    for (kind, data) in items {
        frame.extend([*kind, data.len() as u8]);
        frame.extend(*data);
    }
    frame
}

#[test_case]
fn networks_are_read() {
    let mut how = [0u8; 68];
    how[22] = 36;
    how[28..30].copy_from_slice(&[60, 55]);
    assert_eq!(Heard::read(&how), Some(Heard { channel: 36, strength: -55, time: 0 }));
    how[28..30].copy_from_slice(&[0, 200]);
    assert_eq!(Heard::read(&how).unwrap().strength, -200);
    assert!(Heard::read(&how[..67]).is_none());

    assert_eq!(networks::frame(&[2, 0, 0, 0, 8, 9, 3, 0, 0, 0]), Some((&[8u8, 9][..], false)));
    // Decrypted with AES by the card, and genuine; or not.
    assert_eq!(networks::frame(&[2, 0, 0, 0, 8, 9, 0x43, 2, 0, 0]), Some((&[8u8, 9][..], true)));
    assert_eq!(networks::frame(&[2, 0, 0, 0, 8, 9, 0x03, 2, 0, 0]), Some((&[8u8, 9][..], false)));
    assert_eq!(networks::frame(&[2, 0, 0, 0, 8, 9, 1, 0, 0, 0]), None);
    assert_eq!(networks::frame(&[3, 0, 0, 0, 8, 9, 3, 0, 0, 0]), None);

    let wpa2 = [1, 0, 0, 15, 0xAC, 4, 1, 0, 0, 15, 0xAC, 4, 1, 0, 0, 15, 0xAC, 2];
    let frame = beacon(0x11, &[(0, b"home"), (3, &[11]), (48, &wpa2)]);
    let network = Network::read(&frame, HEARD).unwrap();
    assert_eq!(network, Network { access_point: [2, 4, 6, 8, 10, 12], name: b"home".to_vec(), channel: 11, strength: -50, security: Security::Wpa2, terms: network.terms.clone() });
    // Cut anywhere, it's nothing or what's there.
    for length in 0..frame.len() {
        if let Some(network) = Network::read(&frame[..length], HEARD) {
            assert!(length >= 36 && (network.name.is_empty() || network.name == b"home"));
        }
    }
    for (last, security) in [(8, Security::Wpa3), (1, Security::Company), (99, Security::Other)] {
        let mut item = wpa2;
        item[17] = last;
        assert_eq!(Network::read(&beacon(0x11, &[(48, &item)]), HEARD).unwrap().security, security);
    }
    let read = |ability, items: &[(u8, &[u8])]| Network::read(&beacon(ability, items), HEARD).unwrap();
    assert_eq!(read(1, &[]).security, Security::Open);
    assert_eq!(read(0x11, &[]).security, Security::Wep);
    assert_eq!(read(0x11, &[(221, &[0, 0x50, 0xF2, 1, 1, 0])]).security, Security::Wpa);
    assert_eq!(read(0x11, &[(48, &[1, 0, 0, 15, 0xAC, 4, 0xFF, 0xFF])]).security, Security::Other);
    assert_eq!((read(1, &[]).channel, read(1, &[(3, &[])]).channel, read(1, &[(61, &[36, 5])]).channel), (10, 10, 36));
    // Something else than a beacon.
    let mut other = frame;
    other[0] = 0x40;
    assert!(Network::read(&other, HEARD).is_none());
}

#[test_case]
fn names_cannot_harm() {
    let named = |name: &[u8]| Network::read(&beacon(1, &[(0, name)]), HEARD).unwrap().shown_name();
    assert_eq!(named(b""), "(hidden)");
    assert_eq!(named(&[0; 8]), "(hidden)");
    assert_eq!(named(&[b'x'; 33]), "(hidden)");
    assert_eq!(named(b"\x1b[2J\r\nx\x7f"), "?[2J??x?");
    assert_eq!(named("\u{9b}1mé".as_bytes()), "?1mé");
    assert_eq!(named(b"a\xffb"), "a\u{FFFD}b");
}

#[test_case]
fn networks_are_kept_once() {
    let mut networks = Networks::default();
    let one = Network::read(&beacon(1, &[]), HEARD).unwrap();
    let mut other = one.clone();
    other.access_point[5] = 1;
    other.strength = -40;
    networks.add(one.clone());
    networks.add(other.clone());
    networks.add(Network { name: b"late".to_vec(), strength: -45, ..one.clone() });
    networks.add(Network { name: b"later".to_vec(), strength: -70, ..one.clone() });
    let sorted = networks.sorted();
    assert_eq!(sorted, [other, Network { name: b"late".to_vec(), strength: -45, ..one.clone() }]);

    let mut many = Networks::default();
    for number in 0..Networks::MOST as u16 + 9 {
        let [a, b] = number.to_le_bytes();
        many.add(Network { access_point: [0, 0, 0, 0, a, b], ..one.clone() });
    }
    assert_eq!(many.sorted().len(), Networks::MOST);
}

fn hex(text: &str) -> Vec<u8> {
    let digit = |byte: u8| (byte as char).to_digit(16).unwrap() as u8;
    text.as_bytes().chunks_exact(2).map(|pair| digit(pair[0]) << 4 | digit(pair[1])).collect()
}

/// Published values: FIPS 180-4, RFC 2202, RFC 6070, 802.11 (the PRF and the
/// password), RFC 3394.
#[test_case]
fn mathematics_is_right() {
    assert_eq!(crypto::sha1(b"abc")[..], hex("a9993e364706816aba3e25717850c26c9cd0d89d"));
    assert_eq!(crypto::sha1(b"")[..], hex("da39a3ee5e6b4b0d3255bfef95601890afd80709"));
    let two_blocks = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(crypto::sha1(two_blocks)[..], hex("84983e441c3bd26ebaae4aa1f95129e5e54670f1"));

    let sum = |key: &[u8], parts: &[&[u8]]| crypto::Hmac::new(key).of(parts);
    assert_eq!(sum(&[0x0B; 20], &[b"Hi ", b"There"])[..], hex("b617318655057264e28bc0b6fb378c8ef146be00"));
    let long = b"Test Using Larger Than Block-Size Key - Hash Key First";
    assert_eq!(sum(&[0xAA; 80], &[long])[..], hex("aa4ae5e15272d00e95705637ce8a3b55ed402112"));

    let mut key = [0; 25];
    crypto::stretch(b"passwordPASSWORDpassword", b"saltSALTsaltSALTsaltSALTsaltSALTsalt", 4096, &mut key);
    assert_eq!(key[..], hex("3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038"));
    let mut out = [0; 64];
    crypto::expand(&[0x0B; 20], b"prefix", b"Hi There", &mut out);
    assert_eq!(out[..], hex("bcd4c650b30b9684951829e0d75f9d54b862175ed9f00606e17d8da35402ffee75df78c3d31e0f889f012120c0862beb67753e7439ae242edb8373698356cf5a"));

    let key = core::array::from_fn(|at| at as u8);
    let wrapped = hex("1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5");
    assert_eq!(crypto::unwrap(&key, &wrapped), Some(hex("00112233445566778899aabbccddeeff")));
    for at in 0..wrapped.len() {
        let mut changed = wrapped.clone();
        changed[at] ^= 1;
        assert_eq!(crypto::unwrap(&key, &changed), None);
    }
    for length in 0..wrapped.len() {
        assert_eq!(crypto::unwrap(&key, &wrapped[..length]), None);
    }
    assert!(crypto::same(b"ab", b"ab") && !crypto::same(b"ab", b"aa") && !crypto::same(b"ab", b"a"));
}

#[test_case]
fn passwords_become_keys() {
    let key = |password: &[u8]| MasterKey::new(password, b"IEEE").map(|key| key.bytes().to_vec());
    let right = "f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e";
    assert_eq!(key(b"password"), Ok(hex(right)));
    assert_eq!(key(right.as_bytes()), Ok(hex(right)));
    for bad in [&b"1234567"[..], &[b'a'; 65], &[b'x'; 64], "pässword".as_bytes(), b"pass\nword"] {
        assert!(key(bad).is_err());
    }
}

#[test_case]
fn security_is_chosen() {
    let ours = hex("30140100000fac040100000fac040100000fac020000");
    let offer = hex(THEIR_ITEM);
    assert_eq!(handshake::choose(&offer), Ok(ours.clone()));
    assert_eq!(handshake::choose(&offer[..offer.len() - 2]), Ok(ours));
    for length in 0..offer.len() - 2 {
        assert!(handshake::choose(&offer[..length]).is_err());
    }
    for bad in [
        "0100000fac010200000fac04000fac020100000fac020000", // WEP for the group
        "0100000fac020100000fac020100000fac020000",         // TKIP for all
        "0100000fac040100000fac040100000fac080000",         // WPA3 only
        "0100000fac040100000fac040100000fac010000",         // a company's
        "0100000fac040100000fac040100000fac02c000",         // protected frames only
        "0200000fac040100000fac040100000fac020000",
        "0100000fac04ffff000fac040100000fac020000",
    ] {
        assert!(handshake::choose(&hex(bad)).is_err(), "{}", bad);
    }
}

/// Published values: 802.11's annex for the frame key and Michael, and
/// everybody's for RC4 (its key repeated) and CRC-32.
#[test_case]
fn tkip_is_right() {
    let key = core::array::from_fn(|at| at as u8);
    let sender = [0x10, 0x22, 0x33, 0x44, 0x55, 0x66];
    assert_eq!(tkip::frame_key(&key, sender, 0)[..], hex("00200033ea8d2f60ca6d1374234a660b"));
    let mut sum = [0; 8];
    for (text, right) in [
        ("", "82925c1ca1d130b8"), ("M", "434721ca40639b3f"), ("Mi", "e8f9becae97e5d29"),
        ("Mic", "90038fc6cf13c1db"), ("Mich", "d55e100510128986"), ("Michael", "0a942b124ecaa546"),
    ] {
        sum = tkip::checksum(&sum, &[text.as_bytes()]);
        assert_eq!(sum[..], hex(right), "{}", text);
    }
    assert_eq!(tkip::crc(b"123456789"), 0xCBF4_3926);
    let mut text = *b"pedia";
    tkip::rc4(b"WikiWikiWikiWiki", &mut text);
    assert_eq!(text[..], hex("1021bf0420"));
}

/// A "WPA/WPA2 mixed" network: our traffic in AES, everybody's in TKIP.
#[test_case]
fn mixed_networks_work() {
    let offer = hex(MIXED_ITEM);
    let item = handshake::choose(&offer).unwrap();
    assert_eq!(item, hex("30140100000fac020100000fac040100000fac020000"));
    let master = MasterKey::new(b"correct horse", b"home").unwrap();
    let mut ours = Handshake::new(master, [2, 0, 0, 0, 0, 2], [2, 0, 0, 0, 0, 1], item, offer);
    ours.hear(&hex(FIRST), || [0x22; 32]).unwrap();
    // (An AES key isn't what was agreed on.)
    assert!(ours.hear(&hex(MIXED_THIRD_AES), NOBODY).is_err());
    let answer = ours.hear(&hex(MIXED_THIRD), NOBODY).unwrap();
    assert_eq!(answer.own.unwrap()[..], hex(TRAFFIC));
    let group = answer.group.unwrap();
    let Secret::Tkip(key) = group.key else { panic!("not TKIP") };

    let new = || Tkip::new(group.index, &key, group.counter);
    let mut tkip = new();
    let frame = hex(TKIP_FRAME);
    assert_eq!(tkip.open(&frame), Ok(b"\xaa\xaa\x03\0\0\0\x08\x06who has it?".to_vec()));
    assert_eq!(tkip.open(&frame), Err(Refused::Old));
    assert_eq!(new().open(&hex(TKIP_PRIORITY)), Ok(b"urgent".to_vec()));
    assert_eq!(new().open(&hex(TKIP_FORGED)), Err(Refused::Forged));
    assert_eq!(new().open(&hex(TKIP_OLD)), Err(Refused::Old));
    for length in 0..frame.len() {
        assert!(new().open(&frame[..length]).is_err());
    }
    for at in 0..frame.len() {
        for bit in 0..8 {
            let mut changed = frame.clone();
            changed[at] ^= 1 << bit;
            // What nothing protects: how long it takes, that it's sent
            // again, sleeping, the sequence number, and the number's copy.
            let open = matches!(at, 2 | 3 | 23 | 25) || at == 1 && matches!(bit, 3..=5 | 7) || at == 22 && bit > 3 || at == 27 && bit < 5;
            assert_eq!(new().open(&changed).is_ok(), open, "byte {} bit {}", at, bit);
        }
    }
}

const NOBODY: fn() -> [u8; 32] = || panic!("no number needed");

fn start(password: &[u8]) -> Handshake {
    let master = MasterKey::new(password, b"home").unwrap();
    let item = handshake::choose(&hex(THEIR_ITEM)).unwrap();
    Handshake::new(master, [2, 0, 0, 0, 0, 2], [2, 0, 0, 0, 0, 1], item, hex(THEIR_ITEM))
}

/// Against frames that tests/access_point.py made.
#[test_case]
fn handshake_is_done() {
    let mut ours = start(b"correct horse");
    let answer = ours.hear(&hex(FIRST), || [0x22; 32]).unwrap();
    assert_eq!(answer.reply, hex(SECOND));
    assert!(answer.own.is_none() && answer.group.is_none() && !ours.is_done());
    // Sent again: the same answer, with the same number.
    assert_eq!(ours.hear(&hex(FIRST), NOBODY).unwrap().reply, hex(SECOND));

    // What a carrier may add at the end doesn't matter.
    let answer = ours.hear(&[hex(THIRD), [9; 5].to_vec()].concat(), NOBODY).unwrap();
    assert_eq!(answer.reply, hex(FOURTH));
    assert_eq!(answer.own.unwrap()[..], hex(TRAFFIC));
    assert!(answer.group == Some(GroupKey { index: 1, key: Secret::Aes([0xA1; 16]), counter: [7, 1, 0, 0, 0, 0] }) && ours.is_done());

    // The same frame isn't believed twice. Sent anew, it's answered, but no
    // key is installed again.
    assert!(ours.hear(&hex(THIRD), NOBODY).is_err());
    let answer = ours.hear(&hex(THIRD_AGAIN), NOBODY).unwrap();
    assert_eq!(answer.reply, hex(FOURTH_AGAIN));
    assert!(answer.own.is_none() && answer.group.is_none());

    let answer = ours.hear(&hex(GROUP), NOBODY).unwrap();
    assert_eq!(answer.reply, hex(GROUP_ANSWER));
    assert!(answer.own.is_none() && answer.group.is_some_and(|group| group.index == 2 && group.key == Secret::Aes([0xA2; 16])));
    assert!(ours.hear(&hex(GROUP), NOBODY).is_err());

    // All over again, with new numbers: a new key, and the group's stays.
    ours.hear(&hex(NEW_FIRST), || [0x33; 32]).unwrap();
    let answer = ours.hear(&hex(NEW_THIRD), NOBODY).unwrap();
    assert_eq!(answer.reply, hex(NEW_FOURTH));
    assert_eq!(answer.own.unwrap()[..], hex(NEW_TRAFFIC));
    assert!(answer.group.is_none());
}

#[test_case]
fn false_frames_are_refused() {
    let mut ours = start(b"correct horse");
    assert!(ours.hear(&hex(THIRD), NOBODY).is_err());
    assert!(ours.hear(&hex(GROUP), NOBODY).is_err());
    ours.hear(&hex(FIRST), || [0x22; 32]).unwrap();
    assert!(ours.hear(&hex(THIRD_OTHER_ITEM), NOBODY).is_err());
    assert!(ours.hear(&hex(THIRD_NO_GROUP), NOBODY).is_err());
    let third = hex(THIRD);
    for length in 0..third.len() {
        assert!(ours.hear(&third[..length], NOBODY).is_err());
    }
    // (The first byte, 802.1X's edition, is under the checksum as well.)
    for at in 0..third.len() {
        for bit in 0..8 {
            let mut changed = third.clone();
            changed[at] ^= 1 << bit;
            // Without the "checked" bit it's a first message, which anybody
            // can send: then it gets a number, and no keys.
            if let Ok(answer) = ours.hear(&changed, || [0x22; 32]) {
                assert!(at == 5 && bit == 0 && answer.own.is_none() && answer.group.is_none());
            }
        }
    }
    assert!(!ours.is_done());
    // After all that, the right one still works.
    assert_eq!(ours.hear(&third, NOBODY).unwrap().reply, hex(FOURTH));

    // Another password: neither side believes the other.
    let mut wrong = start(b"incorrect horse");
    assert!(wrong.hear(&hex(FIRST), || [0x22; 32]).unwrap().reply != hex(SECOND));
    assert_eq!(wrong.hear(&third, NOBODY).err(), Some("a wrong checksum"));
}

const US: [u8; 6] = [2, 0, 0, 0, 0, 2];
const THEM: [u8; 6] = [2, 0, 0, 0, 0, 1];
const VENDOR: [u8; 6] = [0xAA, 0xAA, 3, 0, 0, 0];

/// The network "home" of THEM, with WPA2 or nothing.
fn home(secure: bool) -> Network {
    let item = hex(THEIR_ITEM);
    let speeds = [0x82, 0x84, 0x8B, 0x96, 12, 18, 24, 36];
    let mut items: Vec<(u8, &[u8])> = [(0, &b"home"[..]), (1, &speeds), (3, &[6])].to_vec();
    if secure {
        items.push((48, &item));
    }
    let mut frame = beacon(if secure { 0x11 } else { 1 }, &items);
    frame[16..22].copy_from_slice(&THEM);
    frame[32] = 100;
    Network::read(&frame, HEARD).unwrap()
}

fn from_them(kind: u8, flags: u8, to: [u8; 6], body: &[&[u8]]) -> Vec<u8> {
    [&[kind, flags, 0, 0][..], &to, &THEM, &THEM, &[0, 0], &body.concat()].concat()
}

/// A frame that the card has decrypted.
fn numbered(number: u8, index: u8, to: [u8; 6], text: &[u8]) -> Vec<u8> {
    from_them(8, 0x42, to, &[&[number, 0, 0, 0x20 | index << 6, 0, 0, 0, 0], &VENDOR, text, &[0; 8]])
}

fn frame(act: &Act) -> &Frame {
    match act {
        Act::Send(frame) => frame,
        _ => panic!("nothing to send"),
    }
}

/// Up to being taken as a member.
fn taken(secure: bool) -> Member {
    let network = home(secure);
    let item = join::check(&network).unwrap();
    assert_eq!(item.is_empty(), !secure);
    let mut member = Member::new(US, network, item, secure.then(|| MasterKey::new(b"correct horse", b"home").unwrap()));
    assert_eq!(frame(&member.start(0)).bytes, [&[0xB0, 0, 0, 0][..], &THEM, &US, &THEM, &[0, 0], &[0, 0, 1, 0, 0, 0]].concat());
    let acts = member.hear(&from_them(0xB0, 0, US, &[&[0, 0, 2, 0, 0, 0]]), false, 1, NOBODY).ok().unwrap();
    assert!(acts.len() == 1 && frame(&acts[0]).kind == Kind::Request && !member.is_in());
    let acts = member.hear(&from_them(0x10, 0, US, &[&[1, 0, 0, 0, 5, 0xC0]]), false, 2, NOBODY).ok().unwrap();
    assert!(matches!(acts[0], Act::Taken(5)));
    assert_eq!((acts.len(), member.is_in()), if secure { (1, false) } else { (2, true) });
    member
}

fn proof(text: &str) -> Vec<u8> {
    from_them(8, 2, US, &[&VENDOR, &[0x88, 0x8E], &hex(text)])
}

const ETHERNET: [u8; 16] = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 2, 0, 0, 0, 0, 2, 8, 0, 1, 2];

#[test_case]
fn a_network_is_joined() {
    let mut member = taken(true);
    assert!(member.wrap(&ETHERNET).is_none());
    let clear = from_them(8, 2, US, &[&VENDOR, &[8, 0, 1, 2]]);
    assert!(member.hear(&clear, false, 3, NOBODY).ok().unwrap().is_empty());
    let acts = member.hear(&proof(FIRST), false, 3, || [0x22; 32]).ok().unwrap();
    assert!(acts.len() == 1 && frame(&acts[0]).kind == Kind::Proof && frame(&acts[0]).bytes.ends_with(&hex(SECOND)));
    let acts = member.hear(&proof(THIRD), false, 4, NOBODY).ok().unwrap();
    // The answer goes before the key is in use, and in the clear.
    assert!(frame(&acts[0]).key.is_none() && frame(&acts[0]).bytes.ends_with(&hex(FOURTH)));
    assert!(matches!(&acts[1], Act::Install(key, None) if key[..] == hex(TRAFFIC)));
    assert!(matches!(&acts[2], Act::Install(_, Some(_))) && matches!(acts[3], Act::In) && member.is_in());

    // To everybody: it goes to the access point, encrypted, numbered.
    for number in 1..3 {
        let sent = member.wrap(&ETHERNET).unwrap();
        assert_eq!(sent.key.unwrap()[..], hex(TRAFFIC));
        assert_eq!(sent.bytes, [&[8, 0x41, 0, 0][..], &THEM, &US, &[0xFF; 6], &[0, 0], &[number, 0, 0, 0x20, 0, 0, 0, 0], &VENDOR, &[8, 0, 1, 2]].concat());
    }
    assert!(member.wrap(&ETHERNET[..13]).is_none());

    let mut hear = |frame: &[u8], decrypted| member.hear(frame, decrypted, 5, NOBODY).ok().unwrap();
    let heard = hear(&numbered(1, 0, US, &[8, 0, 7]), true);
    assert!(matches!(&heard[..], [Act::Deliver(frame)] if frame[..] == [&US[..], &THEM, &[8, 0, 7]].concat()));
    // Again, an older one, one the card couldn't decrypt, one in the clear.
    assert!(hear(&numbered(1, 0, US, &[8, 0, 7]), true).is_empty());
    assert!(hear(&numbered(0, 0, US, &[8, 0, 7]), true).is_empty());
    assert!(hear(&numbered(2, 0, US, &[8, 0, 7]), false).is_empty());
    assert!(hear(&clear, false).is_empty());
    assert_eq!(hear(&numbered(2, 0, US, &[8, 0, 7]), true).len(), 1);
    // The third message again: it's answered, but no key starts anew.
    let acts = hear(&proof(THIRD_AGAIN), false);
    assert!(acts.len() == 1 && frame(&acts[0]).bytes.ends_with(&hex(FOURTH_AGAIN)));
    assert!(hear(&numbered(2, 0, US, &[8, 0, 7]), true).is_empty());
    assert_eq!(member.wrap(&ETHERNET).unwrap().bytes[24], 3);
    // Cut anywhere, nothing breaks.
    for whole in [numbered(9, 0, US, &[8, 0, 7]), numbered(9, 1, [0xFF; 6], &[8, 0, 7]), proof(THIRD), from_them(0x88, 0x42, US, &[&[0; 40]])] {
        for length in 0..whole.len() {
            let _ = member.hear(&whole[..length], length % 2 == 0, 6, NOBODY);
        }
    }
    assert!(member.hear(&from_them(0xC0, 0, US, &[&[7, 0]]), false, 7, NOBODY).err().unwrap().again);
}

#[test_case]
fn an_open_network_is_joined() {
    let mut member = taken(false);
    let sent = member.wrap(&ETHERNET).unwrap();
    assert!(sent.key.is_none() && sent.bytes[1] == 1 && sent.bytes[24..30] == VENDOR);
    assert_eq!(member.hear(&from_them(8, 2, US, &[&VENDOR, &[8, 0, 1]]), false, 3, NOBODY).ok().unwrap().len(), 1);
    // Somebody else's frames.
    assert!(member.hear(&from_them(8, 2, [2; 6], &[&VENDOR, &[8, 0, 1]]), false, 3, NOBODY).ok().unwrap().is_empty());
}

#[test_case]
fn joining_ends() {
    let network = home(true);
    let mut member = Member::new(US, network.clone(), join::check(&network).unwrap(), MasterKey::new(b"correct horse", b"home").ok());
    member.start(0);
    let (mut asked, mut now) = (1, 0);
    let end = loop {
        now += 10;
        match member.tick(now) {
            Ok(act) => asked += act.is_some() as u32,
            Err(end) => break end,
        }
    };
    assert!(asked == 3 && now < 1000 && end.again);

    // A wrong password: it never sends the third message, or throws us out.
    let mut member = taken(true);
    assert!(member.tick(5000).ok().unwrap().is_none());
    assert!(!member.tick(20_000).err().unwrap().again);
    assert!(!taken(true).hear(&from_them(0xC0, 0, US, &[&[15, 0]]), false, 1000, NOBODY).err().unwrap().again);

    let mut hidden = home(true);
    hidden.name.clear();
    assert!(join::check(&hidden).is_err());
    let mut newer = home(true);
    newer.terms.speeds.push(0xFF);
    assert!(join::check(&newer).is_err());
}

#[test_case]
fn frames_are_handed_over() {
    let network = home(true);
    for (key, bytes) in [(None, 24), (Some([7; 16]), 24), (Some([7; 16]), 1540)] {
        let frame = Frame { kind: Kind::Data, bytes: alloc::vec![9; bytes], key };
        let command = membership::send(&network, &RADIO, &frame, 0x0A03, 0x1_0000_0000);
        assert_eq!(command[..4], [0x1C, 0, 3, 10]);
        assert_eq!(command[command.len() - bytes..], frame.bytes);
        let pieces = membership::send_pieces(0x1_0000_0000, command.len());
        assert_eq!(pieces.iter().map(|piece| piece.1).sum::<usize>(), command.len());
        assert!(pieces.windows(2).all(|two| two[0].0 + two[0].1 as u64 == two[1].0));
        let whole = bytes + 8 + if key.is_some() { 8 } else { 0 };
        assert_eq!(membership::length_entry(&frame) as usize, whole.div_ceil(4));
    }
    assert!(!membership::arrived(&[0; 10]));
}

const THEIR_ITEM: &str = "0100000fac040100000fac040200000fac02000fac060000";
const FIRST: &str = "0203005f02008a0010000000000000000111111111111111111111111111111111111111111111111111111111111111110000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
const SECOND: &str = "0103007502010a0000000000000000000122222222222222222222222222222222222222222222222222222222222222220000000000000000000000000000000000000000000000000000000000000000b73866d9eb04daf384797e3c4e0f191b001630140100000fac040100000fac040100000fac020000";
const THIRD: &str = "0203009f0213ca00100000000000000002111111111111111111111111111111111111111111111111111111111111111100000000000000000000000000000000070100000000000000000000000000009f528652b4c6024e67764cb905f941810040a41d674709eab8b36e337f9e69dd7313de21528cf1d6bfdedb69168914a33a54b765349aa9aa30a1356858e8a011e776a58ff8053233ab882fd13c6f087463e0";
const FOURTH: &str = "0103005f02030a000000000000000000020000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080f1d10a852ab4a04f933ec83c2954f30000";
const THIRD_AGAIN: &str = "0203009f0213ca0010000000000000000311111111111111111111111111111111111111111111111111111111111111110000000000000000000000000000000007010000000000000000000000000000fb4cd65b79472a22e432fb54889ae2420040a41d674709eab8b36e337f9e69dd7313de21528cf1d6bfdedb69168914a33a54b765349aa9aa30a1356858e8a011e776a58ff8053233ab882fd13c6f087463e0";
const FOURTH_AGAIN: &str = "0103005f02030a0000000000000000000300000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000327b576934dd57a5dbfffddf8c7d969c0000";
const THIRD_OTHER_ITEM: &str = "0203009f0213ca001000000000000000021111111111111111111111111111111111111111111111111111111111111111000000000000000000000000000000000701000000000000000000000000000075d807b7eca4bca25424ed426703c6cc00402ca3b94dc63ea06014779e78d5cf7c3fcf31ded9a65907d93dde08e2a9db89d01e371ed3294a196330da2bb51b8b2f675754775527b2c9bb9dff24f590de359a";
const THIRD_NO_GROUP: &str = "020300870213ca00100000000000000002111111111111111111111111111111111111111111111111111111111111111100000000000000000000000000000000070100000000000000000000000000000f4ac69a3ad2e5f29875bb66b545857f002864bb2f19c84a7f52f1d4446ec2696b4808cc660da8e826f8270393aeb7353365c05e65d7e18963e7";
const GROUP: &str = "0203007f021382001000000000000000040000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000701000000000000000000000000000026680487be4c34e35cbaad54a48c5b8000207d0d85dd3449661661318d2d7fc29b8caee436f3a3c194e23301f4e1d995adad";
const GROUP_ANSWER: &str = "0103005f0203020000000000000000000400000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000eb9677a834b73f56e7152c99bde61df00000";
const NEW_FIRST: &str = "0203005f02008a0010000000000000000544444444444444444444444444444444444444444444444444444444444444440000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
const NEW_THIRD: &str = "0203009f0213ca0010000000000000000644444444444444444444444444444444444444444444444444444444444444440000000000000000000000000000000007010000000000000000000000000000bad0a5c508389656e3e83f65a478f0a90040e08150af54e27dadfb576f1ad08964185834a8355860ff7fee79266ef17e904ab8fb883f4065410edaadec08201afb5dbee175aafd32d321a9e6d7b2f253bd05";
const NEW_FOURTH: &str = "0103005f02030a0000000000000000000600000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000ec4a5242e4045a01c29ebd888147dde80000";
const TRAFFIC: &str = "d4d6cdf71da75fbfab2cba7a5b73f9f3";
const NEW_TRAFFIC: &str = "1bb6f4dc8235cbf11e31a274b5d66c91";
const MIXED_ITEM: &str = "0100000fac020200000fac04000fac020100000fac020000";
const MIXED_THIRD: &str = "020300b70213ca00100000000000000002111111111111111111111111111111111111111111111111111111111111111100000000000000000000000000000000070100000000000000000000000000000eaab2a3d8d67d7c1f12fb2ac99c891d0058e1e929a844809c7168b2f61e19c9cf6dd1db7351e0edb89d69421bedb3e091c458136b7fb9a16526598252f87f7bff302aa2d7220924053331b60ca33b735e969a664df40a4c8105bd104761edbbb88437ac760a50df2234";
const MIXED_THIRD_AES: &str = "0203009f0213ca0010000000000000000211111111111111111111111111111111111111111111111111111111111111110000000000000000000000000000000007010000000000000000000000000000973061ee53e3d5727021be64287ee1500040dff73cccf89ed9c9677fe894ab7e7d39fe4cb7dac8de99ebeced7d2005a0685947d08e0832ce2e177d233042c685b066bda649cf6177ef23582eed9ed49c26bc";
const TKIP_FRAME: &str = "08420000ffffffffffff02000000000102000000000910000121086000000000979421f4c21ed3f49b2713af7a6e5446961f58263b84d88cbdb8dfea20fae5";
const TKIP_PRIORITY: &str = "88420000ffffffffffff0200000000010200000000091000050068689060452301008951e78f37651a715d1aff9bef4977bd3e84";
const TKIP_FORGED: &str = "08420000ffffffffffff020000000001020000000009100001210860000000005b515093a77ae8d0be06096f17642c74d675";
const TKIP_OLD: &str = "08420000ffffffffffff02000000000102000000000910000121076000000000d1b80bece5836c4e74714fd1ebdc5d";
