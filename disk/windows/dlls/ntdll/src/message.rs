// ============================================================
// message.rs
// Saying what's wrong. A program that can't start should say why.
// ============================================================

use crate::calls::{NtTerminateProcess, NtWriteFile};
use core::fmt::{self, Write};
use nt::{IoStatus, Status, THIS_PROCESS};

/// As much of a message as fits. It mustn't need the heap, which may be
/// what's wrong.
struct Message {
    bytes: [u8; 1024],
    length: usize,
}

impl Write for Message {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = &mut self.bytes[self.length..];
        let count = text.len().min(room.len());
        room[..count].copy_from_slice(&text.as_bytes()[..count]);
        self.length += count;
        Ok(())
    }
}

/// End the process with `status`, and `why` as a line on standard error.
pub fn give_up(status: Status, why: fmt::Arguments) -> ! {
    let mut message = Message { bytes: [0; 1024], length: 0 };
    let _ = message.write_fmt(why);
    let length = message.length.min(message.bytes.len() - 1);
    message.bytes[length] = b'\n';
    let mut done = IoStatus { status: 0, information: 0 };
    let (none, nowhere) = (core::ptr::null_mut(), core::ptr::null_mut());
    // SAFETY: the buffers are as long as they're said to be.
    unsafe {
        let error = (*nt::parameters()).standard_error;
        NtWriteFile(
            error,
            none,
            nowhere,
            nowhere,
            &mut done,
            message.bytes.as_ptr(),
            length as u32 + 1,
            core::ptr::null(),
            core::ptr::null(),
        );
    }
    end(status)
}

/// End the process, now.
pub fn end(status: Status) -> ! {
    loop {
        // SAFETY: nothing here is used again.
        unsafe { NtTerminateProcess(THIS_PROCESS, status) };
    }
}

/// Text from a program's file, which may be anything.
pub struct Text<'a>(pub &'a [u8]);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for part in self.0.utf8_chunks() {
            f.write_str(part.valid())?;
            if !part.invalid().is_empty() {
                f.write_char('?')?;
            }
        }
        Ok(())
    }
}
