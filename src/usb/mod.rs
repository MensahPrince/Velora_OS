// ============================================================
// usb/mod.rs
// USB: the controllers, and what's plugged in (see usb.md).
//
//   ring.rs       the lists in memory by which the controller is talked to
//   ports.rs      the controller's ports
//   describe.rs   what a device says about itself
//   hub.rs        what hubs say, and how they're asked
//   storage.rs    sticks: their commands, and reading them
//   files.rs      the files on them, in /usb
//   xhci.rs       the controller itself, and the devices' addresses
//
// Each controller has a thread of its own, which does everything in order;
// the interrupt handler only wakes it.
//
// Taking a controller stops the firmware from using it, and with that from
// passing a USB keyboard off as an old one. Velora has a driver of its own
// for those (xhci/inputs.rs). Should that fail on a PC with no other
// keyboard, a file /etc/no-usb (or `make-stick.sh -n`) has the controllers
// left alone.
// ============================================================

pub mod describe;
pub mod files;
pub mod hub;
pub mod ports;
pub mod ring;
pub mod storage;
mod xhci;

use crate::{pci, scheduler};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::interrupts::without_interrupts;

pub use xhci::{interrupt, shut_down};

const LEAVE_ALONE: &str = "/etc/no-usb";

/// The controllers that threads are to start, and which number each is.
static FOUND: Mutex<Vec<(usize, pci::Device)>> = Mutex::new(Vec::new());

/// What's plugged in. Only with interrupts off: whoever has it mustn't be
/// put aside for another who waits for it.
static LIST: Mutex<Vec<Listed>> = Mutex::new(Vec::new());

/// A device, on the bus that's a controller, with the number that it has
/// there.
struct Listed {
    bus: usize,
    number: u32,
    text: String,
}

/// For /proc/usb: a line for each device.
pub fn list() -> String {
    without_interrupts(|| LIST.lock().iter().map(|d| format!("Bus {:03} Device {:03}: {}\n", d.bus + 1, d.number, d.text)).collect())
}

fn add_to_list(bus: usize, number: u32, text: String) {
    without_interrupts(|| {
        let mut list = LIST.lock();
        list.push(Listed { bus, number, text });
        list.sort_by_key(|d| (d.bus, d.number));
    });
}

/// It has been pulled out. Without a number, everything on that bus has.
fn take_off_list(bus: usize, number: Option<u32>) {
    without_interrupts(|| LIST.lock().retain(|d| d.bus != bus || number.is_some_and(|number| d.number != number)));
}

/// Look for controllers, and have a thread start each. Once, at boot, when
/// the files are there.
pub fn init() {
    let controllers = pci::scan().into_iter().filter(|d| d.class == 0x0C && d.subclass == 3);
    let mut count = 0;
    for device in controllers {
        let place = format!("{:02x}:{:02x}.{}", device.bus, device.slot, device.function);
        // The standard interface that all of the last ten years have.
        if device.interface != 0x30 {
            crate::serial_println!("[usb]   {}: {:04x}:{:04x} is of an older kind, with no driver", place, device.vendor, device.device);
        } else if crate::fs::read_file(LEAVE_ALONE).is_some() {
            crate::serial_println!("[usb]   {}: left alone, because there's {}", place, LEAVE_ALONE);
        } else if count == xhci::MOST {
            crate::serial_println!("[usb]   {}: not used, there are {} others", place, count);
        } else {
            FOUND.lock().push((count, device));
            if count == 0 {
                scheduler::spawn(files::flusher);
            }
            count += 1;
            scheduler::spawn(run);
        }
    }
}

fn run() -> ! {
    scheduler::set_current_name(b"usb");
    let found = FOUND.lock().pop();
    if let Some((index, device)) = found {
        xhci::run(index, &device);
    }
    loop {
        scheduler::Wait::new(&[], None).sleep();
    }
}
