// ============================================================
// msvcrt
// Velora's msvcrt.dll: the C library of programs built with MinGW. It has
// what C programs need to start, print and use files, and not yet the rest:
// see notes.md at the top of the repository.
//
//   descriptor.rs  open files by number, with Windows' line endings made C's
//   errors.rs      errno, and its messages
//   files.rs       deleting, renaming, stat, and what's in a directory
//   float.rs       numbers with a fraction, as text
//   format.rs      printf
//   locale.rs      how the user's language writes numbers: always as in C
//   locks.rs       what keeps threads out of each other's way
//   memory.rs      malloc
//   signals.rs     signal and raise
//   start.rs       arguments, and starting and ending
//   stream.rs      FILE
//   text.rs        strings
//   threads.rs     starting threads, and setjmp
//
// What C leaves open is done as Microsoft's does it, which programs come to
// rely on. That's known from its documentation and from Wine's tests, which
// were tried on Windows. No code is theirs.
// ============================================================

#![no_std]

extern crate alloc;

mod descriptor;
mod errors;
mod files;
mod float;
mod format;
mod kernel32;
mod locale;
mod locks;
mod memory;
mod signals;
mod start;
mod stream;
mod text;
mod threads;

/// A mistake in here.
#[panic_handler]
fn panicked(_: &core::panic::PanicInfo) -> ! {
    descriptor::say(b"msvcrt.dll: went wrong, and can't go on\n");
    start::end_now(255)
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(_base: *mut u8, reason: u32, _reserved: *mut u8) -> i32 {
    match reason {
        0 => start::process_ends(),
        1 => {
            errors::set_up();
            threads::set_up();
            descriptor::set_up();
            start::set_up();
        }
        _ => {}
    }
    1
}
