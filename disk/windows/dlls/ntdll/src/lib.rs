// ============================================================
// ntdll
// Velora's ntdll.dll: the lowest of a Windows program's DLLs. It makes the
// system calls, and it's what gets a program ready to run.
//
// All this is in the program's own address space, with no more rights than
// it has. A broken file can only break its own process.
//
//   calls.rs    the system calls
//   errors.rs   the last error, and which one a status stands for
//   fls.rs      slots for values with a function to clear them up
//   heap.rs     the heaps, which malloc is made of
//   loader.rs   starting a program: its DLLs, and connecting them
//   locks.rs    critical sections, and the other locks that aren't handles
//   message.rs  saying why a program can't start
//   threads.rs  starting and ending threads
//
// Written from Microsoft's description of the PE format, and from learning
// how Wine and ReactOS go about it. No code is theirs.
// ============================================================

#![no_std]

extern crate alloc;

mod calls;
mod errors;
mod fls;
mod heap;
mod loader;
mod locks;
mod message;
mod threads;

use nt::Status;

/// A mistake in here. The program can't go on without this.
#[panic_handler]
fn panicked(info: &core::panic::PanicInfo) -> ! {
    message::give_up(Status::FATAL_APP_EXIT, format_args!("ntdll.dll: {info}"))
}
