// ============================================================
// net/wifi/mod.rs
// Wi-Fi cards: which ones Velora knows, and the thread that runs one.
//
// Each card is a line in `CARDS`: its PCI number, the family whose driver
// runs it, and the firmware file it needs, which build.rs puts in
// /lib/firmware. A card that isn't there is left alone, and its numbers
// are logged for whoever has one.
//
// A Wi-Fi card is a computer of its own: it does nothing until it's given
// a program, its firmware. That takes a while, so it's done beside the
// rest of the start, in a thread. So far a card is started, asked for its
// settings, calibrated and stopped again; joining a network is still to come (wifi.md).
// ============================================================

pub mod firmware;
pub mod intel;
pub mod settings;
mod switch;

use super::Mac;
use crate::pci;
use crate::scheduler;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use firmware::Firmware;
use spin::Mutex;

/// Where firmware files are, as on Linux.
const DIRECTORY: &str = "/lib/firmware";

/// The drivers there are.
#[derive(Clone, Copy)]
enum Family {
    /// Intel's 8000 series.
    Intel8000,
}

struct Model {
    vendor: u16,
    device: u16,
    name: &'static str,
    family: Family,
    firmware: &'static str,
}

const fn intel(device: u16, name: &'static str, firmware: &'static str) -> Model {
    Model { vendor: 0x8086, device, name, family: Family::Intel8000, firmware }
}

/// The cards this drives. (A new firmware file goes in build.rs's
/// `FIRMWARE` too.)
const CARDS: &[Model] = &[
    intel(0x24FD, "Intel 8265", "intel/iwlwifi/iwlwifi-8265-36.ucode"),
    intel(0x24F3, "Intel 8260", "intel/iwlwifi/iwlwifi-8000C-36.ucode"),
    intel(0x24F4, "Intel 8260", "intel/iwlwifi/iwlwifi-8000C-36.ucode"),
    intel(0x24F5, "Intel 4165", "intel/iwlwifi/iwlwifi-8000C-36.ucode"),
    intel(0x24F6, "Intel 4165", "intel/iwlwifi/iwlwifi-8000C-36.ucode"),
];

/// The card `run` is to start.
static FOUND: Mutex<Option<(pci::Device, &'static Model)>> = Mutex::new(None);

/// Whether `device` is a Wi-Fi card, or another kind of radio.
pub(super) fn is_radio(device: &pci::Device) -> bool {
    device.class == 2 && device.subclass == 0x80 || device.class == 0x0D
}

/// Look for a card, and have a thread start it.
pub(super) fn init(devices: Vec<pci::Device>) {
    for device in devices {
        let model = CARDS.iter().find(|m| (m.vendor, m.device) == (device.vendor, device.device));
        match model {
            Some(model) if FOUND.lock().is_none() => {
                *FOUND.lock() = Some((device, model));
                scheduler::spawn(run);
            }
            Some(model) => { crate::serial_println!("[wifi]  {}: not used, there's another card", model.name); }
            None if is_radio(&device) => {
                crate::serial_println!(
                    "[wifi]  {:04x}:{:04x} (subsystem {:04x}) has no driver yet: left alone",
                    device.vendor, device.device, device.subsystem
                );
            }
            None => {}
        }
    }
}

fn run() -> ! {
    scheduler::set_current_name(b"wifi");
    if let Some((device, model)) = FOUND.lock().take() {
        match start(&device, model) {
            Ok(mac) => {
                let mac = mac.map(|byte| format!("{byte:02x}")).join(":");
                crate::serial_println!("[wifi]  {}: address {}", model.name, mac);
            }
            Err(why) => { crate::serial_println!("[wifi]  {}: {}", model.name, why); }
        }
    }
    loop {
        scheduler::Wait::new(&[], None).sleep();
    }
}

fn start(device: &pci::Device, model: &Model) -> Result<Mac, String> {
    crate::serial_println!("[wifi]  {} ({:04x}:{:04x}, subsystem {:04x})", model.name, device.vendor, device.device, device.subsystem);
    let path = format!("{DIRECTORY}/{}", model.firmware);
    let file = crate::fs::read_file(&path).ok_or_else(|| format!("needs its firmware, {path}, which isn't there"))?;
    let firmware = Firmware::parse(file).map_err(|why| format!("{path} can't be used: {why}"))?;
    crate::serial_println!("[wifi]  {}: firmware {}", model.name, firmware.version);
    switch::turn_on();
    match model.family {
        Family::Intel8000 => intel::start(device, model.name, &firmware),
    }
}
