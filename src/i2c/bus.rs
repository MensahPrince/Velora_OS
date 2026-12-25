// ============================================================
// i2c/bus.rs
// The controller of an I2C bus: two wires, on which it asks chips on the
// board by their addresses. Intel's and AMD's laptops all have Synopsys's
// "DesignWare" controller, which queues what's to be sent and what has come.
//
// Everything here is started and then looked at now and then, without
// interrupts: reading a touchpad's report takes about a millisecond, and
// nobody should wait for that.
// ============================================================

use super::firmware::{Controller, Timing};
use crate::memory;
use crate::time::uptime_nanos;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};

// Its registers.
const CONTROL: u64 = 0x00;
const TARGET: u64 = 0x04;
const DATA: u64 = 0x10;
/// How long the clock's line is up and down, for 100 kHz and for 400 kHz.
const SLOW_UP: u64 = 0x14;
const FAST_UP: u64 = 0x1C;
const INTERRUPT_MASK: u64 = 0x30;
const HAPPENED: u64 = 0x34;
const CLEAR_ALL: u64 = 0x40;
const ENABLE: u64 = 0x6C;
const STATUS: u64 = 0x70;
const TO_SEND: u64 = 0x74;
const RECEIVED: u64 = 0x78;
const HOLD: u64 = 0x7C;
const WHY_NOT: u64 = 0x80;
const ENABLED: u64 = 0x9C;
const ABOUT: u64 = 0xF4;
const KIND: u64 = 0xFC;
const DESIGNWARE: u32 = 0x4457_0140;

// CONTROL
const MASTER: u32 = 1 | 1 << 6;
const SLOW: u32 = 1 << 1;
const FAST: u32 = 2 << 1;
const MAY_RESTART: u32 = 1 << 5;
// DATA, beside a byte
const READ: u32 = 1 << 8;
const STOP: u32 = 1 << 9;
const RESTART: u32 = 1 << 10;
// HAPPENED
const GAVE_UP: u32 = 1 << 6;
const STOPPED: u32 = 1 << 9;
// ENABLE
const ON: u32 = 1;
const BREAK_OFF: u32 = 1 << 1;

// Around it, in Intel's chips.
const RESETS: u64 = 0x204;
const OWN_ADDRESS: u64 = 0x240;

const MILLISECOND: u64 = 1_000_000;
/// The longest that anything takes.
const PATIENCE: u64 = 300 * MILLISECOND;

pub struct Bus {
    registers: u64,
    control: u32,
    /// How many bytes it queues, each way.
    room: (usize, usize),
    transfer: Option<Transfer>,
}

/// What's under way.
struct Transfer {
    send: Vec<u8>,
    /// How many of the bytes to send, and then of those to read, have been
    /// queued.
    queued: usize,
    length: usize,
    received: Vec<u8>,
    until: u64,
}

impl Bus {
    /// Switch a controller on, for a chip that can do `speed` bits a second.
    pub fn new(controller: &Controller, timing: Option<Timing>, speed: u32) -> Result<Bus, String> {
        let registers = memory::map_registers(controller.registers, 0x1000).ok_or("its registers are out of reach")?;
        let mut bus = Bus { registers, control: 0, room: (0, 0), transfer: None };
        if controller.intel {
            // Out of the reset it's in from the start, and maybe left in.
            bus.write(RESETS, 0);
            bus.write(RESETS, 7);
            bus.write(OWN_ADDRESS, controller.registers as u32);
            bus.write(OWN_ADDRESS + 4, (controller.registers >> 32) as u32);
        }
        let kind = bus.read(KIND);
        if kind != DESIGNWARE {
            return Err(format!("it's of an unknown kind ({kind:#x})"));
        }
        bus.switch_off()?;
        let fast = speed >= 400_000;
        let timing = timing.unwrap_or_else(|| usual_timing(controller.clock, fast));
        let up = if fast { FAST_UP } else { SLOW_UP };
        bus.write(up, timing.up);
        bus.write(up + 4, timing.down);
        if timing.hold != 0 {
            bus.write(HOLD, timing.hold);
        }
        bus.write(INTERRUPT_MASK, 0);
        bus.control = MASTER | MAY_RESTART | if fast { FAST } else { SLOW };
        let about = bus.read(ABOUT);
        let room = |shift: u32| if about == 0 { 16 } else { (about >> shift & 0xFF) as usize + 1 };
        bus.room = (room(16), room(8));
        Ok(bus)
    }

    fn read(&self, at: u64) -> u32 {
        unsafe { ((self.registers + at) as *const u32).read_volatile() }
    }

    fn write(&self, at: u64, value: u32) {
        unsafe { ((self.registers + at) as *mut u32).write_volatile(value) }
    }

    fn switch_off(&self) -> Result<(), String> {
        // (While it holds the wires, it has to be told to let go first.)
        if self.read(ENABLED) & ON != 0 && self.read(STATUS) & 1 << 5 != 0 {
            self.write(ENABLE, ON | BREAK_OFF);
            let until = uptime_nanos() + MILLISECOND;
            while self.read(ENABLE) & BREAK_OFF != 0 && uptime_nanos() < until {
                core::hint::spin_loop();
            }
        }
        self.write(ENABLE, 0);
        let until = uptime_nanos() + 5 * MILLISECOND;
        while self.read(ENABLED) & ON != 0 {
            if uptime_nanos() > until {
                return Err(String::from("the controller can't be switched off"));
            }
            core::hint::spin_loop();
        }
        Ok(())
    }

    /// Send some bytes to the chip at `address`, and then read `length` from
    /// it. One of the two may be nothing. `look` tells when it's done.
    pub fn begin(&mut self, address: u16, send: &[u8], length: usize) -> Result<(), String> {
        self.transfer = None;
        self.switch_off()?;
        self.write(CONTROL, self.control);
        self.write(TARGET, address as u32 & 0x3FF);
        self.write(ENABLE, ON);
        self.read(CLEAR_ALL);
        self.transfer = Some(Transfer { send: send.to_vec(), queued: 0, length, received: Vec::with_capacity(length), until: uptime_nanos() + PATIENCE });
        self.look();
        Ok(())
    }

    pub fn busy(&self) -> bool {
        self.transfer.is_some()
    }

    /// Go on with what was begun. What was read, once it's done.
    pub fn look(&mut self) -> Option<Result<Vec<u8>, String>> {
        let mut transfer = self.transfer.take()?;
        let result = self.go_on(&mut transfer);
        match result {
            Ok(false) if uptime_nanos() < transfer.until => {
                self.transfer = Some(transfer);
                None
            }
            Ok(false) => {
                let _ = self.switch_off();
                Some(Err(format!("no end after {} of {} bytes", transfer.received.len(), transfer.length)))
            }
            Ok(true) => Some(Ok(transfer.received)),
            Err(why) => Some(Err(why)),
        }
    }

    /// Whether it's done.
    fn go_on(&self, transfer: &mut Transfer) -> Result<bool, String> {
        let happened = self.read(HAPPENED);
        fence(Ordering::SeqCst);
        if happened & GAVE_UP != 0 {
            let why = self.read(WHY_NOT);
            self.read(CLEAR_ALL);
            return Err(if why & 1 != 0 { String::from("nothing answers at its address") } else { format!("the transfer failed ({why:#x})") });
        }
        for _ in 0..self.read(RECEIVED) {
            transfer.received.push(self.read(DATA) as u8);
        }
        let (send, all) = (transfer.send.len(), transfer.send.len() + transfer.length);
        let mut room = self.room.0.saturating_sub(self.read(TO_SEND) as usize);
        while transfer.queued < all && room > 0 {
            let at = transfer.queued;
            // No more is asked for than there's room for when it comes.
            if at >= send && at - send - transfer.received.len() >= self.room.1 {
                break;
            }
            let mut what = match transfer.send.get(at) {
                Some(byte) => *byte as u32,
                None if at == send && send > 0 => READ | RESTART,
                None => READ,
            };
            if at + 1 == all {
                what |= STOP;
            }
            self.write(DATA, what);
            transfer.queued += 1;
            room -= 1;
        }
        Ok(transfer.queued == all && transfer.received.len() >= transfer.length && happened & STOPPED != 0)
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.switch_off();
    }
}

/// What the I2C specification asks for, for a controller that counts `clock`
/// million times a second. It adds a few counts itself.
fn usual_timing(clock: u32, fast: bool) -> Timing {
    // In nanoseconds: the least that the line has to be up and down, how long
    // it takes to go down, and how long data stays after that.
    let (up, down) = if fast { (600, 1300) } else { (4000, 4700) };
    const FALL: u32 = 300;
    const HOLD: u32 = 230;
    let counts = |time: u32| (clock * time).div_ceil(1000);
    Timing { up: counts(up + FALL) - 3, down: counts(down + FALL) - 1, hold: counts(HOLD) }
}
