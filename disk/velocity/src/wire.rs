//! Wayland's messages as bytes: an object's number, what's said to it or by
//! it, and the arguments, all in 32-bit words. Files go beside the bytes.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::sys;

/// The longest message there can be: its length has 16 bits.
const LONGEST: usize = 0xFFFF;
/// Whoever doesn't read this much isn't going to.
const PATIENCE: usize = 1 << 20;

/// One end of a connection.
pub struct Wire {
    socket: UnixStream,
    received: Vec<u8>,
    files: VecDeque<OwnedFd>,
    sending: Vec<u8>,
    /// Files to go, and before which byte of `sending` each has to have gone.
    sending_files: Vec<(usize, OwnedFd)>,
}

pub struct Message {
    pub object: u32,
    pub code: u16,
    pub body: Vec<u8>,
}

impl Wire {
    pub fn new(socket: UnixStream) -> io::Result<Wire> {
        socket.set_nonblocking(true)?;
        Ok(Wire { socket, received: Vec::new(), files: VecDeque::new(), sending: Vec::new(), sending_files: Vec::new() })
    }

    pub fn descriptor(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    /// Take in what has come. False if the other side has gone.
    pub fn receive(&mut self) -> io::Result<bool> {
        let mut bytes = [0; 16384];
        // (Not for ever, if somebody sends without end.)
        for _ in 0..16 {
            match sys::receive(&self.socket, &mut bytes, &mut self.files) {
                Ok(0) => return Ok(false),
                Ok(count) => self.received.extend_from_slice(&bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        if self.files.len() > 256 {
            return Err(io::Error::other("too many files that nobody asked for"));
        }
        Ok(true)
    }

    /// The messages that are there whole.
    pub fn messages(&mut self) -> io::Result<Vec<Message>> {
        let mut messages = Vec::new();
        let mut at = 0;
        while let Some(head) = self.received.get(at..at + 8) {
            let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
            let (object, size) = (word(0), (word(4) >> 16) as usize);
            if size < 8 || size % 4 != 0 {
                return Err(io::Error::other("a message of a length that can't be"));
            }
            let Some(body) = self.received.get(at + 8..at + size) else { break };
            messages.push(Message { object, code: word(4) as u16, body: body.to_vec() });
            at += size;
        }
        self.received.drain(..at);
        Ok(messages)
    }

    pub fn file(&mut self) -> Option<OwnedFd> {
        self.files.pop_front()
    }

    /// Queue a message.
    pub fn say(&mut self, object: u32, code: u16, arguments: Arguments) {
        let size = 8 + arguments.bytes.len();
        assert!(size <= LONGEST);
        self.sending_files.extend(arguments.files.into_iter().map(|file| (self.sending.len(), file)));
        self.sending.extend_from_slice(&object.to_le_bytes());
        self.sending.extend_from_slice(&((size as u32) << 16 | code as u32).to_le_bytes());
        self.sending.extend_from_slice(&arguments.bytes);
    }

    /// Whether there's something that couldn't be sent yet.
    pub fn is_full(&self) -> bool {
        !self.sending.is_empty()
    }

    /// Send what's queued, as far as it goes without waiting.
    pub fn send(&mut self) -> io::Result<()> {
        while !self.sending.is_empty() {
            let count = self.sending_files.len().min(sys::MOST_FILES);
            let files: Vec<RawFd> = self.sending_files[..count].iter().map(|(_, file)| file.as_raw_fd()).collect();
            // Those that don't fit go with the bytes from theirs on.
            let end = self.sending_files.get(count).map_or(self.sending.len(), |(at, _)| (*at).max(1));
            match sys::send(&self.socket, &self.sending[..end], &files) {
                Ok(sent) => {
                    self.sending.drain(..sent);
                    self.sending_files.drain(..count);
                    self.sending_files.iter_mut().for_each(|(at, _)| *at = at.saturating_sub(sent));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return if self.sending.len() > PATIENCE { Err(io::Error::other("it doesn't listen")) } else { Ok(()) };
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// What goes with a message that's to be sent.
#[derive(Default)]
pub struct Arguments {
    bytes: Vec<u8>,
    files: Vec<OwnedFd>,
}

impl Arguments {
    pub fn new() -> Arguments {
        Arguments::default()
    }

    pub fn number(mut self, value: u32) -> Arguments {
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn signed(self, value: i32) -> Arguments {
        self.number(value as u32)
    }

    /// With eight bits after the point.
    pub fn fraction(self, value: f64) -> Arguments {
        self.signed((value * 256.0).round() as i32)
    }

    pub fn array(mut self, bytes: &[u8]) -> Arguments {
        self = self.number(bytes.len() as u32);
        self.bytes.extend_from_slice(bytes);
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
        self
    }

    pub fn text(self, text: &str) -> Arguments {
        self.array(&[text.as_bytes(), &[0]].concat())
    }

    pub fn file(mut self, file: OwnedFd) -> Arguments {
        self.files.push(file);
        self
    }
}

/// Reads a message's arguments. None if it's too short, or not as it should
/// be.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn number(&mut self) -> Option<u32> {
        let (word, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*word))
    }

    pub fn signed(&mut self) -> Option<i32> {
        self.number().map(|value| value as i32)
    }

    pub fn fraction(&mut self) -> Option<f64> {
        self.signed().map(|value| value as f64 / 256.0)
    }

    pub fn array(&mut self) -> Option<&'a [u8]> {
        let length = self.number()? as usize;
        let padded = length.checked_next_multiple_of(4)?;
        let (bytes, rest) = self.0.split_at_checked(padded)?;
        self.0 = rest;
        Some(&bytes[..length])
    }

    pub fn text(&mut self) -> Option<String> {
        let bytes = self.array()?;
        Some(String::from_utf8_lossy(bytes.strip_suffix(&[0])?).into_owned())
    }
}
