// ============================================================
// net/wifi/control.rs
// Between the Wi-Fi card's thread and the rest: what's wanted of it, how it
// is, and the frames that come and go.
//
// Programs reach it by /dev/wifi (`wifi`, a script, does it for people).
// Reading it gives a line on the connection and one for each network
// found. Writing to it, all in one go, asks for something:
//
//   search | leave | join NEWLINE name NEWLINE password NEWLINE
//
// (No password: the network has none.) The first line then says "searching"
// or "joining" until it's done. Only root may write (its
// permissions say so). The password is only
// kept as the key made from it.
// ============================================================

use super::networks::Network;
use crate::error::Error;
use crate::scheduler::{self, Channel};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

pub enum Wish {
    Search,
    Join { name: Vec<u8>, password: Option<Vec<u8>> },
    Leave,
}

#[derive(Clone, PartialEq)]
pub enum State {
    /// There's no card, or it can't be used.
    Unusable(String),
    Starting,
    Idle,
    Searching,
    Joining(String),
    /// Its name, its channel, and how strong it was when it was joined, in
    /// dBm.
    In(String, u16, i16),
    Failed(String),
}

struct Shared {
    state: State,
    wish: Option<Wish>,
    networks: Vec<Network>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { state: State::Unusable(String::new()), wish: None, networks: Vec::new() });
/// To be sent, and received: Ethernet frames.
static OUT: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static IN: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
/// More than this are dropped, as a card with a full ring drops them.
const MOST: usize = 256;

static WAKE: u8 = 0;

/// What the card's thread sleeps on.
pub fn channel() -> Channel {
    &WAKE as *const u8 as Channel
}

pub fn set(state: State) {
    SHARED.lock().state = state;
}

/// Unless it says why something failed.
pub fn set_idle() {
    let mut shared = SHARED.lock();
    if !matches!(shared.state, State::Failed(_)) {
        shared.state = State::Idle;
    }
}

pub fn found(networks: Vec<Network>) {
    SHARED.lock().networks = networks;
}

pub fn has_wish() -> bool {
    is_stopping() || SHARED.lock().wish.is_some()
}

pub fn take_wish() -> Option<Wish> {
    SHARED.lock().wish.take()
}

/// /dev/wifi's contents.
pub fn text() -> Vec<u8> {
    let shared = SHARED.lock();
    let mut out = String::new();
    let _ = match &shared.state {
        State::Unusable(why) if why.is_empty() => writeln!(out, "no Wi-Fi card that Velora knows"),
        State::Unusable(why) => writeln!(out, "the card can't be used: {why}"),
        State::Starting => writeln!(out, "starting"),
        State::Idle => writeln!(out, "not connected"),
        State::Searching => writeln!(out, "searching"),
        State::Joining(name) => writeln!(out, "joining {name}"),
        State::In(name, channel, strength) => writeln!(out, "connected to {name} (channel {channel}, {strength} dBm)"),
        State::Failed(why) => writeln!(out, "not connected: {why}"),
    };
    for network in &shared.networks {
        let _ = writeln!(out, "{:4} dBm  channel {:3}  {:9}  {}", network.strength, network.channel, network.security, network.shown_name());
    }
    out.into_bytes()
}

/// Something written to /dev/wifi.
pub fn write(bytes: &[u8]) -> Result<(), Error> {
    const LONGEST: usize = 200;
    if bytes.len() > LONGEST {
        return Err(Error::InvalidArgument);
    }
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut parts = bytes.splitn(3, |byte| *byte == b'\n');
    let wish = match (parts.next(), parts.next(), parts.next()) {
        (Some(b"search"), None, None) => Wish::Search,
        (Some(b"leave"), None, None) => Wish::Leave,
        (Some(b"join"), Some(name), password) if !name.is_empty() => {
            Wish::Join { name: name.to_vec(), password: password.filter(|password| !password.is_empty()).map(<[u8]>::to_vec) }
        }
        _ => return Err(Error::InvalidArgument),
    };
    let mut shared = SHARED.lock();
    if matches!(shared.state, State::Unusable(_)) {
        return Err(Error::NoSuchDevice);
    }
    // (A search would interrupt the connection: the last one's results stay.)
    if matches!(wish, Wish::Search) && matches!(shared.state, State::In(..) | State::Joining(_)) {
        return Ok(());
    }
    // (Said here, so that whoever reads it next sees that it's not done.)
    match &wish {
        Wish::Join { name, .. } => shared.state = State::Joining(super::networks::shown(name)),
        Wish::Search => shared.state = State::Searching,
        Wish::Leave => {}
    }
    shared.wish = Some(wish);
    drop(shared);
    scheduler::wake(channel());
    Ok(())
}

// ---- Shutting down ----

/// Velora stops: the card has to as well, or it would go on writing to
/// memory that the next system uses.
static STOPPING: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);

pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

pub fn stopped() {
    STOPPED.store(true, Ordering::Relaxed);
}

/// Have the card stopped (it says goodbye first), and wait for that, though
/// not for long.
pub fn shut_down() {
    const LONGEST: u64 = 2_000_000_000;
    if matches!(SHARED.lock().state, State::Unusable(_)) {
        return;
    }
    STOPPING.store(true, Ordering::Relaxed);
    scheduler::wake(channel());
    let until = crate::time::uptime_nanos() + LONGEST;
    while !STOPPED.load(Ordering::Relaxed) && crate::time::uptime_nanos() < until {
        scheduler::yield_now();
    }
}

// ---- Frames ----

pub fn link_up() -> bool {
    matches!(SHARED.lock().state, State::In(..))
}

/// Of what it's connected to, in dBm.
pub fn strength() -> Option<i16> {
    match SHARED.lock().state {
        State::In(_, _, strength) => Some(strength),
        _ => None,
    }
}

/// Send an Ethernet frame, if there's a connection.
pub fn send(frame: Vec<u8>) {
    if !link_up() {
        return;
    }
    let mut out = OUT.lock();
    if out.len() < MOST {
        out.push_back(frame);
        drop(out);
        scheduler::wake(channel());
    }
}

/// The frames that have come.
pub fn receive() -> VecDeque<Vec<u8>> {
    core::mem::take(&mut *IN.lock())
}

pub fn next_to_send() -> Option<Vec<u8>> {
    OUT.lock().pop_front()
}

pub fn deliver(frame: Vec<u8>) {
    let mut frames = IN.lock();
    if frames.len() < MOST {
        frames.push_back(frame);
        drop(frames);
        super::super::wake();
    }
}

/// The connection is gone, and with it what was to be sent.
pub fn forget_frames() {
    OUT.lock().clear();
}
