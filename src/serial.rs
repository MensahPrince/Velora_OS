// ============================================================
// serial.rs
// Handles output to the serial port (0x3F8).
// Serial output goes to YOUR terminal outside QEMU —
// this is how tests report results back to you.
//
// The last messages are kept in memory too, for `dmesg` and for the crash
// screen: a real PC seldom has a serial port.
//
// VGA  → text appears inside the QEMU window (user facing)
// Serial → text appears in your terminal (developer/testing)
// ============================================================

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};
use lazy_static::lazy_static;
use spin::Mutex;

// uart_16550 is a crate that abstracts the UART serial hardware.
// UART 16550 is a very old but universal serial chip — QEMU emulates it.
use uart_16550::SerialPort;

// ------------------------------------------------------------------
// GLOBAL SERIAL PORT
// ------------------------------------------------------------------

// lazy_static! creates SERIAL1 as a global that initializes on first use.
// We can't initialize it at compile time because it requires runtime setup (init()).
lazy_static! {
    // Mutex ensures only one thing writes to serial at a time,
    // preventing garbled output if two things try to write simultaneously.
    pub static ref SERIAL1: Mutex<SerialPort> = {
        // SerialPort::new(0x3F8) — 0x3F8 is the standard I/O port address for
        // the first serial port (COM1) on x86 hardware. QEMU emulates this.
        // unsafe because we're directly accessing hardware ports.
        let mut serial_port = unsafe { SerialPort::new(0x3F8) };

        // init() sets up the serial port hardware — configures baud rate,
        // data bits, stop bits, etc. Must be called before any writing.
        serial_port.init();

        Mutex::new(serial_port)
    };
}

/// Whether there's a serial port at all: its scratch register keeps what's
/// written there. Without one, waiting for it to be ready might never end.
fn present() -> bool {
    use x86_64::instructions::port::Port;
    lazy_static! {
        static ref PRESENT: bool = {
            let mut scratch = Port::<u8>::new(0x3F8 + 7);
            [0x5A, 0xA5].into_iter().all(|value| unsafe {
                scratch.write(value);
                scratch.read() == value
            })
        };
    }
    *PRESENT
}

/// How many bytes of messages are kept.
pub const LOG_SIZE: usize = 16 * 1024;

/// The last `LOG_SIZE` bytes of messages, in a circle.
pub struct Log {
    bytes: [u8; LOG_SIZE],
    /// How many have ever been written.
    written: usize,
}

static LOG: Mutex<Log> = Mutex::new(Log { bytes: [0; LOG_SIZE], written: 0 });
/// Whether messages go to the screen as well.
static ON_SCREEN: AtomicBool = AtomicBool::new(false);

impl fmt::Write for Log {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.bytes[self.written % LOG_SIZE] = byte;
            self.written += 1;
        }
        Ok(())
    }
}

/// How many bytes of messages there have been, kept or not.
pub fn messages_end() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| LOG.lock().written)
}

/// Copy messages, from byte `from` of all there have been. It has to be one
/// of the last `LOG_SIZE`. Returns how much there was.
pub fn read_messages(from: usize, out: &mut [u8]) -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let log = LOG.lock();
        let count = out.len().min(log.written.saturating_sub(from));
        for (i, byte) in out[..count].iter_mut().enumerate() {
            *byte = log.bytes[(from + i) % LOG_SIZE];
        }
        count
    })
}

#[test_case]
fn keeps_the_last_messages() {
    use fmt::Write;
    let mut log = Log { bytes: [0; LOG_SIZE], written: LOG_SIZE - 2 };
    log.write_str("abcd").unwrap();
    assert_eq!((&log.bytes[LOG_SIZE - 2..], &log.bytes[..2], log.written), (&b"ab"[..], &b"cd"[..], LOG_SIZE + 2));
    crate::serial_println!("a message");
    let mut end = [0; 10];
    assert_eq!(read_messages(messages_end() - 10, &mut end), 10);
    assert_eq!(&end, b"a message\n");
}

/// Show messages on the screen too, or stop that.
pub fn show_on_screen(on: bool) {
    ON_SCREEN.store(on, Ordering::Relaxed);
}

/// For the panic handler: take the locks from whoever has them. Only with
/// interrupts off, and nothing else to run.
pub fn unlock_for_panic() {
    // Safety: their holder never runs again.
    unsafe {
        LOG.force_unlock();
        SERIAL1.force_unlock();
    }
}

#[doc(hidden)]
pub fn _print(args: ::core::fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    // We use interrupts::without_interrupts to avoid deadlocks.
    // If an interrupt occurred while we have the serial port locked,
    // and the handler also tried to write to serial, it would hang forever.
    interrupts::without_interrupts(|| {
        let _ = LOG.lock().write_fmt(args);
        if present() {
            SERIAL1
                .lock()
                .write_fmt(args)
                .expect("Printing to serial failed");
        }
    });
    if ON_SCREEN.load(Ordering::Relaxed) {
        crate::vga_buffer::_print(args);
    }
}

// ------------------------------------------------------------------
// MACROS
// ------------------------------------------------------------------

/// Prints to the host through the serial interface.
/// Output appears in your terminal outside QEMU, not on the QEMU screen.
#[macro_export]
macro_rules! serial_print {
    // ($($arg:tt)*) matches anything you type inside serial_print!(...)
    // format_args!() builds a formatted argument object without allocating memory.
    // $crate ensures this resolves to our crate regardless of where the macro is called.
    ($($arg:tt)*) => {
        $crate::serial::_print(core::format_args!($($arg)*));
    };
}

/// Prints to the host through the serial interface, appending a newline.
/// Three rules to handle different ways you might call it:
#[macro_export]
macro_rules! serial_println {
    // Rule 1: serial_println!() — no arguments, just print a newline
    () => ($crate::serial_print!("\n"));

    // Rule 2: serial_println!("hello") — just a string, append \n to it
    // concat! glues two strings together at compile time: "hello" + "\n" = "hello\n"
    ($fmt:expr) => ($crate::serial_print!(concat!($fmt, "\n")));

    // Rule 3: serial_println!("value is {}", x) — format string + arguments
    // concat! appends \n to the format string, then passes all args along
    ($fmt:expr, $($arg:tt)*) => ($crate::serial_print!(
        concat!($fmt, "\n"), $($arg)*));
}


