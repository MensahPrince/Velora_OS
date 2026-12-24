// ============================================================
// net/wifi/switch.rs
// Laptops have a line that keeps their radios off, for a key or a switch,
// and some leave it at "off" until the system says it's running. How to do
// that is in a program in the firmware's ACPI tables, for an interpreter
// this kernel doesn't have. So what the program does is written down here,
// for the machines whose tables were read. For others, a card that says
// that its radio is off is logged, and is worth a new line in `SWITCHES`.
//
// So far it's always a pin of the PC's chipset. Its register says what the
// pin is used for; it's only changed if that's to put out a level.
// ============================================================

use crate::memory;

struct Switch {
    /// The maker and the model, as in the machine's ACPI tables.
    maker: &'static [u8],
    model: &'static [u8],
    name: &'static str,
    /// The register of the pin that, when high, lets the radio be on.
    pin: u64,
}

const SWITCHES: &[Switch] = &[
    // GPP_E4, "GE04" in its method WGIN, which runs once the system says it
    // can use the embedded controller.
    Switch { maker: b"LENOVO", model: b"TP-R0J", name: "ThinkPad 13, 2nd generation", pin: 0xFDAE_05A0 },
];

const PIN_HIGH: u32 = 1 << 0;
const PIN_NO_OUTPUT: u32 = 1 << 8;
/// What it's used for: 0 if for what software says.
const PIN_USE: u32 = 0xF << 10;

/// Whether a table's `name`, filled up with spaces or zeros, is `wanted`.
fn is(name: &[u8], wanted: &[u8]) -> bool {
    name.strip_prefix(wanted).is_some_and(|rest| rest.iter().all(|byte| matches!(byte, 0 | b' ')))
}

/// Let the radio be on, if it's known how on this machine.
pub fn turn_on() {
    let Some(switch) = crate::acpi::model().and_then(|(maker, model)| SWITCHES.iter().find(|s| is(&maker, s.maker) && is(&model, s.model))) else {
        return;
    };
    let Some(at) = memory::map_registers(switch.pin, 4) else { return };
    let register = at as *mut u32;
    let was = unsafe { register.read_volatile() };
    if was & (PIN_NO_OUTPUT | PIN_USE) != 0 {
        crate::serial_println!("[wifi]  {}: its radio's pin isn't as expected ({:08x}): left alone", switch.name, was);
        return;
    }
    unsafe { register.write_volatile(was | PIN_HIGH) };
    let is = unsafe { register.read_volatile() };
    crate::serial_println!("[wifi]  {}: its radio's pin was {:08x}, is {:08x}", switch.name, was, is);
    // For the card to notice.
    super::super::e1000::pause(20);
}

#[test_case]
fn machines_are_told_apart() {
    assert!(is(b"TP-R0J  ", b"TP-R0J") && is(b"TP-R0J\0\0", b"TP-R0J") && is(b"LENOVO", b"LENOVO"));
    assert!(!is(b"TP-R0JX ", b"TP-R0J") && !is(b"TP-R0   ", b"TP-R0J"));
}
