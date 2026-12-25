// ============================================================
// power.rs
// Restarting, powering off and halting the machine, and the shutdown
// that comes before them.
//
// Two ways in, as on Linux:
//
// - The `reboot` syscall (`linux_reboot` in src/personality/linux/mod.rs) acts at once,
//   once the disk is up to date: that's `reboot -f`.
// - Signals to init, pid 1 (`signal_init`), which is how BusyBox's
//   `reboot`, `poweroff` and `halt` ask, and what Ctrl+Alt+Del sends.
//   Velora's init is a kernel thread (`init_loop` in src/main.rs), not a
//   process numbered 1, so `kill(1, ...)` is routed here. It takes the
//   signals BusyBox's own init does (SIGTERM: restart, SIGUSR2: power
//   off, SIGUSR1: halt, SIGINT: Ctrl+Alt+Del, which restarts) and, as
//   init, ignores the rest. Then `shut_down` asks every process to
//   finish (SIGTERM), gives them a second, ends what's left (SIGKILL),
//   writes the page cache back, and acts.
//
// The hardware side is what QEMU (and Bochs and VirtualBox) emulate, with
// no ACPI tables read: a restart through the reset-control register, the
// keyboard controller, or failing those a triple fault; a power-off
// through the ACPI PM1a control port those machines put at a fixed
// address. Where none answers, the machine halts instead.
// ============================================================

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use x86_64::instructions::port::Port;

use crate::scheduler::{self, Channel, Pid};
use crate::signal::{self, SigInfo};
use crate::{println, serial_println};

/// What to do to the machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Restart,
    PowerOff,
    Halt,
}

/// The init thread's pid, once it's running; 0 before.
static INIT_PID: AtomicU64 = AtomicU64::new(0);

/// The signal init was last sent and hasn't acted on yet; 0 for none.
static REQUEST: AtomicU8 = AtomicU8::new(0);

/// Ctrl+Alt+Del restarts at once (`reboot(LINUX_REBOOT_CMD_CAD_ON)`)
/// rather than being passed to init as SIGINT. Off, as BusyBox's init
/// leaves it, so it goes through an orderly shutdown.
static CTRL_ALT_DEL_RESTARTS: AtomicBool = AtomicBool::new(false);

/// What init sleeps on besides its shell: woken when it's sent a signal.
/// Not an address, so it can't be any buffer's key.
const INIT_CHANNEL: Channel = 0x1417 << 48;

/// Record the running thread as init: `kill(1, ...)` reaches it from now
/// on.
pub fn become_init() {
    INIT_PID.store(scheduler::current_pid(), Ordering::Relaxed);
}

/// Whether `pid` is how programs name init: 1, once there is one.
pub fn is_init(pid: u64) -> bool {
    pid == 1 && INIT_PID.load(Ordering::Relaxed) != 0
}

/// `kill(1, signal)`: what init does with it. Signal 0 (does it exist?)
/// and the ones init doesn't act on are accepted and ignored, as Linux's
/// init ignores any signal it has no handler for, SIGKILL included.
pub fn signal_init(signal: u8) {
    if matches!(signal, signal::SIGTERM | signal::SIGUSR1 | signal::SIGUSR2 | signal::SIGINT) {
        REQUEST.store(signal, Ordering::Relaxed);
        scheduler::wake(INIT_CHANNEL);
    }
}

/// The channels init waits on for its shell `shell` to exit, and for a
/// signal.
pub fn init_channels(shell: Pid) -> [Channel; 2] {
    [scheduler::exit_channel(shell), INIT_CHANNEL]
}

/// What init has been asked to do, if anything (taking the request).
pub fn take_request() -> Option<Action> {
    match REQUEST.swap(0, Ordering::Relaxed) {
        signal::SIGTERM | signal::SIGINT => Some(Action::Restart),
        signal::SIGUSR2 => Some(Action::PowerOff),
        signal::SIGUSR1 => Some(Action::Halt),
        _ => None,
    }
}

/// Whether init has a request waiting (without taking it).
pub fn request_pending() -> bool {
    REQUEST.load(Ordering::Relaxed) != 0
}

/// Ctrl+Alt+Del, from the keyboard: to init as SIGINT (an orderly
/// restart), or a restart at once if `reboot(CAD_ON)` asked for that or
/// there's no init.
pub fn ctrl_alt_del() {
    if CTRL_ALT_DEL_RESTARTS.load(Ordering::Relaxed) || INIT_PID.load(Ordering::Relaxed) == 0 {
        perform(Action::Restart);
    }
    signal_init(signal::SIGINT);
}

/// `reboot(LINUX_REBOOT_CMD_CAD_ON / CAD_OFF)`.
pub fn set_ctrl_alt_del_restarts(on: bool) {
    CTRL_ALT_DEL_RESTARTS.store(on, Ordering::Relaxed);
}

/// Init's shutdown, as BusyBox's init does it: every process is asked to
/// finish, then made to, the page cache is written back, and `action` is
/// performed. Runs on the init thread, a kernel thread, under the
/// kernel's page table.
pub fn shut_down(action: Action) -> ! {
    println!("\nThe system is going down NOW!");
    let me = scheduler::current_tgid();
    scheduler::send_to_all(signal::SIGTERM, SigInfo::KERNEL, me);
    println!("Sent SIGTERM to all processes");
    pause_millis(1000);
    scheduler::send_to_all(signal::SIGKILL, SigInfo::KERNEL, me);
    println!("Sent SIGKILL to all processes");
    // Long enough for them to run and exit, closing (and so writing
    // back) their files.
    pause_millis(200);
    if crate::fs::kept() == crate::fs::Kept::Yes && crate::behind::is_waiting() {
        println!("Storing your files on the stick: don't pull it out yet...");
    }
    crate::cache::sync_all();
    let _ = crate::usb::files::flush_all();
    crate::net::wifi::control::shut_down();
    crate::usb::shut_down();
    println!(
        "Requesting system {}",
        match action {
            Action::Restart => "reboot",
            Action::PowerOff => "poweroff",
            Action::Halt => "halt",
        }
    );
    perform(action)
}

/// Sleep the running thread for `millis` milliseconds.
fn pause_millis(millis: u64) {
    let deadline = crate::time::uptime_nanos() + millis * 1_000_000;
    let wait = scheduler::Wait::new(&[], Some(deadline));
    while crate::time::uptime_nanos() < deadline {
        wait.sleep();
    }
}

/// Do it, now: nothing is written back or stopped first. With interrupts
/// off, so nothing else runs in the meantime.
pub fn perform(action: Action) -> ! {
    x86_64::instructions::interrupts::disable();
    match action {
        Action::Restart => {
            println!("reboot: Restarting system");
            serial_println!("reboot: Restarting system");
            restart()
        }
        Action::PowerOff => {
            println!("reboot: Power down");
            serial_println!("reboot: Power down");
            power_off();
            println!("reboot: This machine can't be powered off from here. System halted.");
            halt_forever()
        }
        Action::Halt => {
            println!("reboot: System halted");
            serial_println!("reboot: System halted");
            halt_forever()
        }
    }
}

/// Restart the machine. Each way is tried in turn, as Linux's
/// `native_machine_emergency_restart` does: the reset-control register
/// (0xCF9, on PIIX and ICH chipsets, so QEMU's machines), the keyboard
/// controller's reset line, and a triple fault, which every x86 CPU
/// answers by resetting.
fn restart() -> ! {
    unsafe {
        // Reset control: request a hard reset (bit 1), then do it (bit 2).
        let mut reset_control: Port<u8> = Port::new(0xCF9);
        reset_control.write(0x02);
        short_delay();
        reset_control.write(0x06);
        short_delay();

        // The 8042 keyboard controller: wait for its input buffer to
        // empty, then pulse the CPU's reset line (command 0xFE).
        let mut status: Port<u8> = Port::new(0x64);
        for _ in 0..100_000 {
            if status.read() & 0x02 == 0 {
                break;
            }
        }
        status.write(0xFE);
        short_delay();

        // A triple fault: with an empty interrupt table, a breakpoint
        // can't be handled, nor can the double fault that follows.
        let empty = x86_64::structures::DescriptorTablePointer { limit: 0, base: x86_64::VirtAddr::new(0) };
        x86_64::instructions::tables::lidt(&empty);
        core::arch::asm!("int3", options(nomem, nostack));
    }
    halt_forever()
}

/// Power the machine off as its ACPI tables say to (src/acpi.rs). Without
/// them, try the ACPI PM1a control register, setting SLP_EN with the sleep
/// type for S5 (soft off), at the port each emulator puts it: QEMU's PIIX4
/// (0x604, SLP_TYP 0), Bochs and older QEMU (0xB004), VirtualBox (0x4004,
/// SLP_TYP 5). Returns if none took.
fn power_off() {
    if crate::acpi::power_off() {
        return;
    }
    unsafe {
        for (port, value) in [(0x604u16, 0x2000u16), (0xB004, 0x2000), (0x4004, 0x3400)] {
            Port::<u16>::new(port).write(value);
            short_delay();
        }
    }
}

/// A few microseconds, for a device to act on a write: port 0x80 (the
/// POST diagnostic port) is unused, and each write to it takes about 1 µs.
fn short_delay() {
    let mut post: Port<u8> = Port::new(0x80);
    for _ in 0..1000 {
        unsafe { post.write(0) };
    }
}

fn halt_forever() -> ! {
    loop {
        x86_64::instructions::interrupts::disable();
        x86_64::instructions::hlt();
    }
}
