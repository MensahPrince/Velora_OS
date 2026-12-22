// ============================================================
// net/tcp.rs
// TCP (RFC 9293), behaving to programs and to other machines as Linux's
// does (net/ipv4/tcp.c, tcp_input.c, tcp_output.c, tcp_timer.c). A TCP
// socket is an inet.rs `Sock` with a `Tcb` in its state; inet.rs keeps
// what every IPv4 socket has (addresses, ports, common options) and
// passes the rest here.
//
// What there is: connections opened from either end (or both at once),
// a listener's queue, the sliding window with scaling, retransmission
// timed by the measured round trip (RFC 6298), fast retransmit and
// NewReno recovery (RFC 6582), slow start and congestion avoidance (RFC
// 5681), Nagle's algorithm and corking, delayed acknowledgements, zero
// window probes, keepalive, the closing states and TIME_WAIT, and resets.
//
// Not there: SACK, timestamps, urgent data, ECN, fast open.
//
// How it runs: segments and timers are handled by the network thread, and
// syscalls send from the program's own thread, both under the socket's
// lock. No thread holds two sockets' locks at once. A closed descriptor
// leaves its connection to finish by itself, kept alive by `ORPHANS`; a
// connection nobody has accepted is kept by its listener.
//
// Sequence numbers wrap: they're compared only with `before` and `after`.
// ============================================================

use super::inet::{self, Dest, Held, Kind, Received, Sock, State};
use super::Ip;
use crate::file::PollStatus;
use crate::scheduler::{self, with_kernel_page_table};
use crate::socket::{nonblocking, Buffers};
use crate::user_copy::{copy_from_user, copy_to_user, user_range_ok};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

const EAGAIN: i64 = 11;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const EPIPE: i64 = 32;
const ENOPROTOOPT: i64 = 92;
const EADDRNOTAVAIL: i64 = 99;
const ENETUNREACH: i64 = 101;
const ECONNABORTED: i64 = 103;
const ECONNRESET: i64 = 104;
const EISCONN: i64 = 106;
const ENOTCONN: i64 = 107;
const ETIMEDOUT: i64 = 110;
const ECONNREFUSED: i64 = 111;
const EALREADY: i64 = 114;
const EINPROGRESS: i64 = 115;

const MSG_OOB: u64 = 0x1;
const MSG_PEEK: u64 = 0x2;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const MSG_WAITALL: u64 = 0x100;
const MSG_ERRQUEUE: u64 = 0x2000;
const MSG_NOSIGNAL: u64 = 0x4000;
const MSG_MORE: u64 = 0x8000;

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = 3;

const TCP_NODELAY: u64 = 1;
const TCP_MAXSEG: u64 = 2;
const TCP_CORK: u64 = 3;
const TCP_KEEPIDLE: u64 = 4;
const TCP_KEEPINTVL: u64 = 5;
const TCP_KEEPCNT: u64 = 6;
const TCP_SYNCNT: u64 = 7;
const TCP_DEFER_ACCEPT: u64 = 9;
const TCP_INFO: u64 = 11;
const TCP_QUICKACK: u64 = 12;
const TCP_CONGESTION: u64 = 13;
const TCP_USER_TIMEOUT: u64 = 18;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const HEADER: usize = 20;
/// The IP and TCP headers, without options: the MSS is the MTU less this.
const HEADERS: usize = 40;
/// The MSS of a peer that doesn't say, and the least one taken.
const MSS_DEFAULT: usize = 536;
const MSS_MIN: usize = 88;

/// How much is held for sending and receiving, unless the program sets
/// SO_SNDBUF or SO_RCVBUF. (Linux starts smaller and grows them to
/// megabytes; the kernel's heap is 16 MiB.) What getsockopt says until
/// then is Linux's tcp_wmem and tcp_rmem.
const SEND_CAPACITY: usize = 128 * 1024;
const RECEIVE_CAPACITY: usize = 128 * 1024;
pub const SNDBUF_DEFAULT: usize = 16_384;
pub const RCVBUF_DEFAULT: usize = 131_072;
/// The window scale offered: 65535 << 3 covers the largest SO_RCVBUF.
const WINDOW_SCALE: u8 = 3;
/// The most copied between a program and a socket under one lock.
const CHUNK: usize = 32 * 1024;

/// What all connections' buffers take of the kernel's heap (as Linux's
/// tcp_mem limits them). Past the first mark each may hold less, past the
/// second only a little, and past the last what comes in is dropped, to
/// be sent again, unless its reader has nothing at all.
static BUFFERED: AtomicUsize = AtomicUsize::new(0);
const BUFFERED_SOME: usize = 2 << 20;
const BUFFERED_MUCH: usize = 4 << 20;
const BUFFERED_MAX: usize = 6 << 20;

/// How much of `capacity` a buffer may use now.
fn allowance(capacity: usize) -> usize {
    match BUFFERED.load(Ordering::Relaxed) {
        ..BUFFERED_SOME => capacity,
        BUFFERED_SOME..BUFFERED_MUCH => capacity.min(16 * 1024),
        _ => capacity.min(2 * 1024),
    }
}

const MS: u64 = 1_000_000;
const SECOND: u64 = 1_000 * MS;
const RTO_INITIAL: u64 = SECOND;
const RTO_MIN: u64 = 200 * MS;
const RTO_MAX: u64 = 120 * SECOND;
const DELAYED_ACK: u64 = 40 * MS;
const TIME_WAIT: u64 = 60 * SECOND;
/// How long a corked piece waits for more.
const CORK_WAIT: u64 = 200 * MS;
/// How many retransmissions before giving up (tcp_retries2,
/// tcp_synack_retries, and tcp_orphan_retries for one nobody has open).
const RETRIES: u32 = 15;
const SYNACK_RETRIES: u32 = 5;
const ORPHAN_RETRIES: u32 = 8;
/// The first segments are acknowledged at once, so the sender's slow
/// start isn't held up (Linux's quick acknowledgements).
const QUICK_ACKS: u32 = 16;
/// The most connections kept in TIME_WAIT; past it the oldest go.
const TIME_WAIT_MAX: usize = 1024;

/// Linux's numbering (TCP_ESTABLISHED and the rest), which TCP_INFO gives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Established = 1,
    SynSent = 2,
    SynReceived = 3,
    FinWait1 = 4,
    FinWait2 = 5,
    TimeWait = 6,
    Closed = 7,
    CloseWait = 8,
    LastAck = 9,
    Listen = 10,
    Closing = 11,
}

/// What `connect` has done to the socket (Linux's SS_ states).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Connect {
    Not,
    Under,
    Done,
}

/// A piece received ahead of what's missing before it.
struct Early {
    seq: u32,
    data: Vec<u8>,
    fin: bool,
}

/// One connection's state (or a listener's).
pub struct Tcb {
    pub phase: Phase,
    connect: Connect,
    /// No descriptor has it any more.
    orphan: bool,

    // Sending. `send` holds the bytes from `buffer_seq` on: sent and not
    // yet acknowledged, then not yet sent.
    iss: u32,
    send: VecDeque<u8>,
    buffer_seq: u32,
    una: u32,
    /// The next to send; behind `max` while retransmitting.
    nxt: u32,
    max: u32,
    /// What the buffers here count for in `BUFFERED`.
    charged: usize,
    /// Somebody found no room to write, and is to be told of some.
    wants_room: bool,
    /// The program is done sending: a FIN follows the last byte.
    fin_queued: bool,
    /// The end of the last segment sent that was less than full.
    small: u32,
    window: u32,
    window_max: u32,
    window_seq: u32,
    window_ack: u32,
    window_shift: u8,
    /// The most the peer takes in one segment, and the path carries.
    mss: usize,
    cwnd: usize,
    ssthresh: usize,
    duplicates: u32,
    /// Recovering from a loss until this is acknowledged.
    recover: Option<u32>,

    // Timing.
    srtt: u64,
    rttvar: u64,
    rto: u64,
    /// The segment being timed: acknowledged past this, sent then.
    timed: Option<(u32, u64)>,
    retransmit_at: Option<u64>,
    /// Since when nothing sent has been acknowledged.
    stalled_since: u64,
    retries: u32,
    retransmitted: u32,
    probe_at: Option<u64>,
    probe_backoff: u32,
    cork_at: Option<u64>,
    ack_at: Option<u64>,
    /// When TIME_WAIT (or an orphan's FIN_WAIT2) ends.
    end_at: Option<u64>,
    heard_at: u64,
    keep_probes: u32,
    /// When an out of place segment may be answered again.
    repeat_at: u64,

    // Receiving.
    receive: VecDeque<u8>,
    early: Vec<Early>,
    rcv_nxt: u32,
    /// The right edge of the window offered so far.
    offered: u32,
    acked: u32,
    scale: u8,
    /// The largest MSS this end takes, as its SYN says.
    own_mss: usize,
    largest: usize,
    quick: u32,
    /// The peer's FIN has been received.
    ended: bool,

    // Options.
    nodelay: bool,
    cork: bool,
    more: bool,
    user_mss: usize,
    keep_idle: u32,
    keep_interval: u32,
    keep_count: u32,
    syn_retries: u32,
    user_timeout: u32,
    defer_accept: i32,
    send_capacity: usize,
    receive_capacity: usize,
    pub linger: Option<u32>,
    soft_error: i64,

    // Listening.
    backlog: usize,
    /// Connections being opened, and those waiting for `accept`.
    opening: Vec<Arc<Sock>>,
    ready: VecDeque<Arc<Sock>>,
    /// The listener a connection is for, until it's accepted.
    parent: Option<Weak<Sock>>,
}

fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn after(a: u32, b: u32) -> bool {
    before(b, a)
}

fn now() -> u64 {
    crate::time::uptime_nanos()
}

fn random_u32() -> u32 {
    let mut raw = [0u8; 4];
    crate::random::fill(&mut raw);
    u32::from_le_bytes(raw)
}

/// Append bytes [at, at + len) of `from` to `to`.
fn copy_range(from: &VecDeque<u8>, at: usize, len: usize, to: &mut Vec<u8>) {
    let (first, second) = from.as_slices();
    let end = at + len;
    if at < first.len() {
        to.extend_from_slice(&first[at..end.min(first.len())]);
    }
    if end > first.len() {
        to.extend_from_slice(&second[at.saturating_sub(first.len())..end - first.len()]);
    }
}

impl Drop for Tcb {
    fn drop(&mut self) {
        BUFFERED.fetch_sub(self.charged, Ordering::Relaxed);
    }
}

impl Tcb {
    /// Count what the buffers take now. After anything that changes them.
    fn charge(&mut self) {
        let early: usize = self.early.iter().map(|early| early.data.len() + 64).sum();
        let holds = self.send.capacity() + self.receive.capacity() + early;
        BUFFERED.fetch_add(holds, Ordering::Relaxed);
        BUFFERED.fetch_sub(self.charged, Ordering::Relaxed);
        self.charged = holds;
    }

    /// How many more bytes the program may write.
    fn room(&self) -> usize {
        allowance(self.send_capacity).saturating_sub(self.send.len())
    }

    pub fn new() -> Box<Tcb> {
        Box::new(Tcb {
            phase: Phase::Closed,
            connect: Connect::Not,
            orphan: false,
            iss: 0,
            send: VecDeque::new(),
            buffer_seq: 0,
            una: 0,
            nxt: 0,
            max: 0,
            fin_queued: false,
            small: 0,
            window: 0,
            window_max: 0,
            window_seq: 0,
            window_ack: 0,
            window_shift: 0,
            mss: MSS_DEFAULT,
            cwnd: 0,
            ssthresh: usize::MAX,
            duplicates: 0,
            recover: None,
            srtt: 0,
            rttvar: 0,
            rto: RTO_INITIAL,
            timed: None,
            retransmit_at: None,
            stalled_since: 0,
            retries: 0,
            retransmitted: 0,
            probe_at: None,
            probe_backoff: 0,
            cork_at: None,
            ack_at: None,
            end_at: None,
            heard_at: 0,
            keep_probes: 0,
            repeat_at: 0,
            charged: 0,
            wants_room: false,
            receive: VecDeque::new(),
            early: Vec::new(),
            rcv_nxt: 0,
            offered: 0,
            acked: 0,
            scale: 0,
            own_mss: MSS_DEFAULT,
            largest: 0,
            quick: 0,
            ended: false,
            nodelay: false,
            cork: false,
            more: false,
            user_mss: 0,
            keep_idle: 7200,
            keep_interval: 75,
            keep_count: 9,
            syn_retries: 6,
            user_timeout: 0,
            defer_accept: 0,
            send_capacity: SEND_CAPACITY,
            receive_capacity: RECEIVE_CAPACITY,
            linger: None,
            soft_error: 0,
            backlog: 0,
            opening: Vec::new(),
            ready: VecDeque::new(),
            parent: None,
        })
    }

    /// A fresh one with `self`'s options: what a listener's connections
    /// start from, and a socket that's been disconnected.
    fn with_options(&self) -> Box<Tcb> {
        let mut new = Tcb::new();
        new.nodelay = self.nodelay;
        new.cork = self.cork;
        new.user_mss = self.user_mss;
        new.keep_idle = self.keep_idle;
        new.keep_interval = self.keep_interval;
        new.keep_count = self.keep_count;
        new.syn_retries = self.syn_retries;
        new.user_timeout = self.user_timeout;
        new.defer_accept = self.defer_accept;
        new.send_capacity = self.send_capacity;
        new.receive_capacity = self.receive_capacity;
        new.linger = self.linger;
        new
    }

    /// SO_SNDBUF and SO_RCVBUF, as set (already doubled). Half of a
    /// receive buffer is offered as window, as Linux leaves room for its
    /// overhead.
    pub fn set_send_capacity(&mut self, bytes: usize) {
        self.send_capacity = bytes;
    }

    pub fn set_receive_capacity(&mut self, bytes: usize) {
        self.receive_capacity = (bytes / 2) & !((1 << WINDOW_SCALE) - 1);
    }

    /// Whether data can go (or has yet to be acknowledged) in this state.
    fn sending(&self) -> bool {
        matches!(self.phase, Phase::Established | Phase::CloseWait | Phase::FinWait1 | Phase::Closing | Phase::LastAck)
    }

    /// Whether the peer may still send: its FIN hasn't come.
    fn receiving(&self) -> bool {
        matches!(self.phase, Phase::Established | Phase::FinWait1 | Phase::FinWait2)
    }

    fn opening_phase(&self) -> bool {
        matches!(self.phase, Phase::SynSent | Phase::SynReceived)
    }

    /// The most to put in one segment: no more than half the largest
    /// window the peer has offered.
    fn segment_size(&self) -> usize {
        self.mss.min((self.window_max as usize / 2).max(MSS_DEFAULT)).max(1)
    }

    /// Sent and not acknowledged.
    fn flight(&self) -> usize {
        self.nxt.wrapping_sub(self.una) as usize
    }

    fn writable(&self) -> bool {
        self.send.len() <= allowance(self.send_capacity) / 3 * 2
    }

    /// The sequence number after everything, the FIN too if there's one.
    fn end(&self) -> u32 {
        self.buffer_seq.wrapping_add(self.send.len() as u32).wrapping_add(self.fin_queued as u32)
    }

    fn free(&self) -> u32 {
        allowance(self.receive_capacity).saturating_sub(self.receive.len()) as u32
    }

    /// How much the window's right edge has to move before it's worth
    /// telling (so the peer isn't invited to send crumbs).
    fn window_step(&self) -> u32 {
        (allowance(self.receive_capacity) / 2).min(self.own_mss) as u32
    }

    /// The window field for a segment going out now: the edge offered
    /// only ever moves right.
    fn offer(&mut self, scaled: bool) -> u16 {
        let old = if after(self.offered, self.rcv_nxt) { self.offered.wrapping_sub(self.rcv_nxt) } else { 0 };
        let free = self.free();
        let window = if free >= old.saturating_add(self.window_step()) { free } else { old };
        let shift = if scaled { self.scale } else { 0 };
        let field = (window >> shift).min(0xFFFF);
        let edge = self.rcv_nxt.wrapping_add(field << shift);
        if after(edge, self.offered) {
            self.offered = edge;
        }
        field as u16
    }

    /// A round trip measured (RFC 6298).
    fn measured(&mut self, rtt: u64) {
        let rtt = rtt.max(1);
        if self.srtt == 0 {
            self.srtt = rtt;
            self.rttvar = rtt / 2;
        } else {
            self.rttvar = (3 * self.rttvar + self.srtt.abs_diff(rtt)) / 4;
            self.srtt = (7 * self.srtt + rtt) / 8;
        }
        self.reset_rto();
    }

    /// The timeout the round trips call for, without any backing off.
    fn reset_rto(&mut self) {
        if self.srtt != 0 {
            self.rto = (self.srtt + (4 * self.rttvar).max(RTO_MIN)).min(RTO_MAX);
        }
    }

    fn stop_timers(&mut self) {
        self.retransmit_at = None;
        self.probe_at = None;
        self.cork_at = None;
        self.ack_at = None;
        self.end_at = None;
        self.timed = None;
    }

    /// The numbers to start from: a random sequence number, and the
    /// window and MSS this end offers on a path with this MTU.
    fn start(&mut self, mtu: usize) {
        self.iss = random_u32();
        self.una = self.iss;
        self.nxt = self.iss.wrapping_add(1);
        self.max = self.nxt;
        self.small = self.iss;
        self.buffer_seq = self.nxt;
        self.own_mss = mtu - HEADERS;
        if self.user_mss != 0 {
            self.own_mss = self.own_mss.min(self.user_mss);
        }
        self.mss = self.own_mss.min(MSS_DEFAULT);
        self.scale = WINDOW_SCALE;
        self.quick = QUICK_ACKS;
        let now = now();
        self.heard_at = now;
        self.stalled_since = now;
        self.timed = Some((self.nxt, now));
        self.retransmit_at = Some(now + self.rto);
    }

    /// The peer's SYN: where its data starts, and what it can take.
    fn heard_syn(&mut self, segment: &Segment) {
        self.rcv_nxt = segment.seq.wrapping_add(1);
        self.offered = self.rcv_nxt;
        self.acked = self.rcv_nxt;
        self.mss = self.own_mss.min(segment.mss.unwrap_or(MSS_DEFAULT).max(MSS_MIN));
        match segment.scale {
            Some(shift) => self.window_shift = shift.min(14),
            None => {
                self.window_shift = 0;
                self.scale = 0;
            }
        }
        // The window in a SYN is never scaled.
        self.window = segment.window as u32;
        self.window_max = self.window;
        self.window_seq = segment.seq;
        self.window_ack = segment.ack;
        self.cwnd = 10 * self.mss;
    }
}

/// A segment's addresses and the IP header's fields.
#[derive(Clone, Copy)]
struct Path {
    src: (Ip, u16),
    dst: (Ip, u16),
    ttl: u8,
    tos: u8,
    df: bool,
    /// The interface the socket is bound to (0: none).
    device: u32,
}

impl Path {
    /// Send one segment. Losing it (no route, say) is what
    /// retransmission is for.
    fn send(&self, flags: u8, seq: u32, ack: u32, window: u16, options: &[u8], data: &[u8]) -> Result<(), i64> {
        let route = super::route(self.dst.0, self.src.0, self.device)?;
        let header = HEADER + options.len();
        let mut segment = Vec::with_capacity(header + data.len());
        segment.extend_from_slice(&self.src.1.to_be_bytes());
        segment.extend_from_slice(&self.dst.1.to_be_bytes());
        segment.extend_from_slice(&seq.to_be_bytes());
        segment.extend_from_slice(&ack.to_be_bytes());
        segment.extend_from_slice(&[(header as u8 / 4) << 4, flags]);
        segment.extend_from_slice(&window.to_be_bytes());
        segment.extend_from_slice(&[0; 4]);
        segment.extend_from_slice(options);
        segment.extend_from_slice(data);
        let sum = super::transport_checksum(super::PROTO_TCP, &segment, self.src.0, self.dst.0);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());
        super::send(&route, self.src.0, super::PROTO_TCP, self.ttl, self.tos, self.df, &segment)
    }
}

/// A segment that came in.
struct Segment<'a> {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<usize>,
    scale: Option<u8>,
    data: &'a [u8],
}

impl Segment<'_> {
    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// How much of the sequence it covers: SYN and FIN count as one each.
    fn len(&self) -> u32 {
        self.data.len() as u32 + self.has(SYN) as u32 + self.has(FIN) as u32
    }
}

/// What handling a segment leaves to be done once the socket's lock is
/// let go of.
#[derive(Default)]
struct Outcome {
    /// Answer it with a reset.
    reset: bool,
    /// A listener's connection is open: it goes to `accept`.
    opened: bool,
    /// A new SYN for a port in TIME_WAIT: to be looked up again.
    again: bool,
}

impl State {
    fn tcb(&mut self) -> &mut Tcb {
        self.tcp.as_mut().unwrap()
    }

    fn path(&self) -> Path {
        let (ip, port) = self.peer.unwrap_or((super::ANY, 0));
        Path { src: (self.saddr, self.port), dst: (ip, port), ttl: self.ttl_for(ip), tos: self.tos, df: self.pmtu_discover != 0, device: self.device }
    }

    /// Something changed for whoever's waiting: `input` is something to
    /// read (or the end, or an error), otherwise room to write.
    fn changed(&mut self, input: bool, output: bool) {
        self.events.input += input as u64;
        self.events.output += output as u64;
    }

    fn send_syn(&mut self) -> Result<(), i64> {
        let path = self.path();
        let t = self.tcb();
        let answering = t.phase == Phase::SynReceived;
        let mut options = [2, 4, 0, 0, 1, 3, 3, t.scale];
        options[2..4].copy_from_slice(&(t.own_mss as u16).to_be_bytes());
        // An answer offers scaling only if the SYN did.
        let options = if answering && t.scale == 0 { &options[..4] } else { &options[..] };
        let window = t.offer(false);
        t.acked = t.rcv_nxt;
        t.ack_at = None;
        path.send(if answering { SYN | ACK } else { SYN }, t.iss, if answering { t.rcv_nxt } else { 0 }, window, options, &[])
    }

    /// Acknowledge what's been received, now.
    fn send_ack(&mut self) {
        let path = self.path();
        let t = self.tcb();
        let window = t.offer(true);
        t.acked = t.rcv_nxt;
        t.ack_at = None;
        let _ = path.send(ACK, t.max, t.rcv_nxt, window, &[], &[]);
    }

    /// A segment the peer has already, so that it answers: for a window
    /// that's shut, and for keepalive.
    fn send_probe(&mut self) {
        let path = self.path();
        let t = self.tcb();
        let window = t.offer(true);
        let _ = path.send(ACK, t.una.wrapping_sub(1), t.rcv_nxt, window, &[], &[]);
    }

    fn send_reset(&mut self) {
        let path = self.path();
        let t = self.tcb();
        let _ = path.send(RST | ACK, t.max, t.rcv_nxt, 0, &[], &[]);
    }

    /// Send `len` bytes from sequence number `seq`, and the FIN if that's
    /// where it goes.
    fn send_data(&mut self, seq: u32, len: usize) {
        let path = self.path();
        let t = self.tcb();
        let at = seq.wrapping_sub(t.buffer_seq) as usize;
        let last = at + len == t.send.len();
        let fin = last && t.fin_queued;
        let mut data = Vec::with_capacity(len);
        copy_range(&t.send, at, len, &mut data);
        let window = t.offer(true);
        let flags = ACK | if last && len > 0 { PSH } else { 0 } | if fin { FIN } else { 0 };
        let end = seq.wrapping_add(len as u32 + fin as u32);
        let now = now();
        if after(end, t.max) {
            if t.timed.is_none() && seq == t.max {
                t.timed = Some((end, now));
            }
            if len < t.segment_size() {
                t.small = end;
            }
            t.max = end;
        } else {
            t.retransmitted += 1;
            t.timed = None; // which of the two was acknowledged can't be told
        }
        if after(end, t.nxt) {
            t.nxt = end;
        }
        if t.retransmit_at.is_none() {
            t.retransmit_at = Some(now + t.rto);
            t.stalled_since = now;
        }
        t.acked = t.rcv_nxt;
        t.ack_at = None;
        t.probe_at = None;
        let _ = path.send(flags, seq, t.rcv_nxt, window, &[], &data);
    }

    /// Send what may go now: as far as the peer's window and the
    /// congestion window allow, in full segments, a last smaller one only
    /// if nothing says to wait for more to go with it (`force`: whatever
    /// says so).
    fn output(&mut self, force: bool) {
        loop {
            let t = self.tcb();
            if !t.sending() {
                return;
            }
            let at = t.nxt.wrapping_sub(t.buffer_seq) as usize;
            if at > t.send.len() {
                return; // the FIN is sent too
            }
            let left = t.send.len() - at;
            let flight = t.flight();
            let usable = (t.window as usize).min(t.cwnd).saturating_sub(flight);
            let mss = t.segment_size();
            let len = left.min(mss).min(usable);
            let last = len == left;
            if left == 0 && !t.fin_queued {
                return;
            }
            if left > 0 && (len == 0 || (!last && len < mss && len < t.window_max as usize / 2 && (flight > 0 || len < MSS_DEFAULT))) && !(force && len > 0) {
                // The window's too small. An acknowledgement will come if
                // anything's under way; if nothing is, ask in a while.
                if flight == 0 && t.probe_at.is_none() {
                    t.probe_at = Some(now() + t.rto);
                }
                return;
            }
            if last && len < mss && !t.fin_queued && !force && t.nxt == t.max {
                if t.cork || t.more {
                    if t.cork_at.is_none() {
                        t.cork_at = Some(now() + CORK_WAIT);
                    }
                    return;
                }
                // Nagle's algorithm: one small segment under way at once.
                if !t.nodelay && after(t.small, t.una) {
                    return;
                }
            }
            if last {
                t.cork_at = None;
            }
            let seq = t.nxt;
            self.send_data(seq, len);
        }
    }

    /// Send the first segment not acknowledged again.
    fn retransmit(&mut self) {
        let t = self.tcb();
        let len = t.send.len().min(t.segment_size());
        let seq = t.una;
        self.send_data(seq, len);
    }

    /// The connection is over: `errno` (if not 0) is what the program is
    /// told.
    fn finish(&mut self, errno: i64) {
        if errno != 0 {
            self.error = errno;
        }
        self.shutdown = SHUTDOWN_MASK;
        let t = self.tcb();
        t.phase = Phase::Closed;
        t.stop_timers();
        t.send = VecDeque::new();
        t.early = Vec::new();
        t.charge();
        self.changed(true, true);
    }

    fn time_wait(&mut self) {
        self.shutdown = SHUTDOWN_MASK;
        let t = self.tcb();
        t.phase = Phase::TimeWait;
        t.stop_timers();
        t.send = VecDeque::new();
        t.early = Vec::new();
        t.end_at = Some(now() + TIME_WAIT);
        t.charge();
        self.changed(true, true);
    }

    /// The program is done sending: a FIN after what's left. (Before the
    /// peer has accepted this end's SYN, `segment` does it when it does.)
    fn queue_fin(&mut self) {
        let t = self.tcb();
        t.phase = match t.phase {
            Phase::Established => Phase::FinWait1,
            Phase::CloseWait => Phase::LastAck,
            _ => return,
        };
        t.fin_queued = true;
        self.output(false);
    }

    /// The peer accepted this end's SYN (`segment` acknowledges it).
    fn established(&mut self, segment: &Segment) {
        let t = self.tcb();
        t.phase = Phase::Established;
        t.una = t.iss.wrapping_add(1);
        t.window = (segment.window as u32) << if segment.has(SYN) { 0 } else { t.window_shift };
        t.window_max = t.window_max.max(t.window);
        t.window_seq = segment.seq;
        t.window_ack = segment.ack;
        if let Some((_, at)) = t.timed.take() {
            if t.retries == 0 {
                t.measured(now().saturating_sub(at));
            }
        }
        if t.retries > 0 {
            t.cwnd = t.mss;
            t.rto = 3 * SECOND;
        }
        t.retries = 0;
        t.retransmit_at = None;
        self.changed(true, true);
    }

    /// An acknowledgement: what it covers is done with, the windows move,
    /// and a loss shows as the same one coming again and again.
    fn acknowledged(&mut self, segment: &Segment) {
        let now = now();
        let t = self.tcb();
        if before(segment.ack, t.una) {
            return;
        }
        let window = (segment.window as u32) << t.window_shift;
        let same_window = window == t.window;
        if before(t.window_seq, segment.seq) || (t.window_seq == segment.seq && !before(segment.ack, t.window_ack)) {
            t.window = window;
            t.window_max = t.window_max.max(window);
            t.window_seq = segment.seq;
            t.window_ack = segment.ack;
            if window > 0 {
                t.probe_at = None;
                t.probe_backoff = 0;
            }
        }
        let mss = t.segment_size();
        if segment.ack == t.una {
            if segment.len() == 0 && same_window && t.max != t.una && t.window > 0 {
                t.duplicates += 1;
                if t.recover.is_some() {
                    t.cwnd += mss; // another segment has left the network
                } else if t.duplicates == 3 {
                    t.ssthresh = (t.flight() / 2).max(2 * mss);
                    t.cwnd = t.ssthresh + 3 * mss;
                    t.recover = Some(t.max);
                    self.retransmit();
                }
            }
            return;
        }
        // Something new.
        let covered = segment.ack.wrapping_sub(t.una) as usize;
        let drop = (segment.ack.wrapping_sub(t.buffer_seq) as usize).min(t.send.len());
        t.send.drain(..drop);
        t.buffer_seq = t.buffer_seq.wrapping_add(drop as u32);
        t.una = segment.ack;
        if before(t.nxt, t.una) {
            t.nxt = t.una;
        }
        if t.send.is_empty() && t.send.capacity() > CHUNK {
            t.send = VecDeque::new();
        }
        t.duplicates = 0;
        t.retries = 0;
        t.soft_error = 0;
        t.stalled_since = now;
        match t.timed {
            Some((end, at)) if !before(t.una, end) => {
                t.timed = None;
                t.measured(now.saturating_sub(at));
            }
            _ => t.reset_rto(),
        }
        let mut again = false;
        match t.recover {
            Some(until) if before(t.una, until) => {
                // Part of it: the next one is missing as well.
                t.cwnd = t.cwnd.saturating_sub(covered).max(mss) + mss;
                again = true;
            }
            Some(_) => {
                t.recover = None;
                t.cwnd = t.ssthresh;
            }
            None if t.cwnd < t.ssthresh => t.cwnd += covered.min(2 * mss),
            None => t.cwnd += (mss * mss / t.cwnd).max(1),
        }
        // No more than the buffers could ever fill.
        t.cwnd = t.cwnd.min(1 << 20).max(mss);
        t.retransmit_at = (t.una != t.max).then_some(now + t.rto);
        t.charge();
        // (`writable` can also change with what other connections hold.)
        let room = t.wants_room && t.writable();
        t.wants_room &= !room;
        if again {
            self.retransmit();
        }
        if room {
            self.changed(false, true);
        }
    }

    /// The data in a segment that's in the window, and its FIN: what's
    /// next goes to the program, what's ahead waits.
    fn receive_data(&mut self, segment: &Segment) {
        let t = self.tcb();
        let mut data = segment.data;
        let mut seq = segment.seq.wrapping_add(segment.has(SYN) as u32);
        let mut fin = segment.has(FIN);
        // Cut off what's been received, and what's past the window.
        if before(seq, t.rcv_nxt) {
            let old = t.rcv_nxt.wrapping_sub(seq) as usize;
            if old > data.len() {
                fin = false;
            }
            data = &data[old.min(data.len())..];
            seq = t.rcv_nxt;
        }
        let room = t.offered.wrapping_sub(seq) as usize;
        if data.len() > room {
            data = &data[..room];
            fin = false;
        }
        if data.is_empty() && !fin {
            // Nothing new: the acknowledgement of it must have been lost.
            self.send_ack();
            return;
        }
        if BUFFERED.load(Ordering::Relaxed) >= BUFFERED_MAX && (!t.receive.is_empty() || seq != t.rcv_nxt) {
            return; // no memory: as good as lost
        }
        t.largest = t.largest.max(data.len());
        if seq != t.rcv_nxt {
            // Ahead of something missing. Each one is acknowledged, so the
            // sender sees what is. (Only what fits the window is kept, so
            // the buffer's size bounds it, but for pieces that overlap.)
            let kept: usize = t.early.iter().map(|early| early.data.len() + 64).sum();
            let known = t.early.iter().any(|early| early.seq == seq && early.data.len() >= data.len() && (early.fin || !fin));
            if !known && kept < 2 * t.receive_capacity {
                let place = t.early.iter().position(|early| before(seq, early.seq)).unwrap_or(t.early.len());
                t.early.insert(place, Early { seq, data: data.to_vec(), fin });
                t.charge();
            }
            self.send_ack();
            return;
        }
        t.receive.extend(data);
        t.rcv_nxt = t.rcv_nxt.wrapping_add(data.len() as u32);
        let filled = !t.early.is_empty();
        while !fin && t.early.first().is_some_and(|early| !after(early.seq, t.rcv_nxt)) {
            let early = t.early.remove(0);
            let old = t.rcv_nxt.wrapping_sub(early.seq) as usize;
            if old <= early.data.len() {
                t.receive.extend(&early.data[old..]);
                t.rcv_nxt = t.rcv_nxt.wrapping_add((early.data.len() - old) as u32);
                fin = early.fin;
            }
        }
        if fin {
            self.receive_fin();
            return;
        }
        t.charge();
        let waiting = t.rcv_nxt.wrapping_sub(t.acked) as usize;
        if filled || t.quick > 0 || waiting >= 2 * t.largest || waiting as u32 >= t.window_step() {
            t.quick = t.quick.saturating_sub(1);
            self.send_ack();
        } else if t.ack_at.is_none() {
            t.ack_at = Some(now() + DELAYED_ACK);
        }
        self.changed(true, false);
    }

    fn receive_fin(&mut self) {
        self.shutdown |= RCV_SHUTDOWN;
        let t = self.tcb();
        t.rcv_nxt = t.rcv_nxt.wrapping_add(1);
        t.ended = true;
        t.early = Vec::new();
        t.charge();
        let phase = t.phase;
        self.send_ack();
        match phase {
            Phase::Established => self.tcb().phase = Phase::CloseWait,
            Phase::FinWait1 => self.tcb().phase = Phase::Closing,
            Phase::FinWait2 => self.time_wait(),
            _ => {}
        }
        self.changed(true, false);
    }

    /// Whether to answer an empty segment that's out of place: twice a
    /// second at most, or two confused ends would answer each other for
    /// ever (Linux's tcp_invalid_ratelimit).
    fn may_repeat(&mut self) -> bool {
        let now = now();
        let t = self.tcb();
        let may = now >= t.repeat_at;
        if may {
            t.repeat_at = now + SECOND / 2;
        }
        may
    }

    /// A segment for this connection, in the order RFC 9293 (3.10.7) and
    /// `tcp_rcv_state_process` look at it.
    fn segment(&mut self, segment: &Segment) -> Outcome {
        let mut outcome = Outcome::default();
        match self.tcb().phase {
            Phase::Closed | Phase::Listen => return outcome,
            Phase::SynSent => return self.segment_syn_sent(segment),
            Phase::TimeWait => return self.segment_time_wait(segment),
            _ => {}
        }
        let t = self.tcb();
        t.heard_at = now();
        t.keep_probes = 0;
        // Is it in the window? With one that's shut, only what's exactly
        // next, empty.
        let window = if after(t.offered, t.rcv_nxt) { t.offered.wrapping_sub(t.rcv_nxt) } else { 0 };
        let end = segment.seq.wrapping_add(segment.len());
        let acceptable = !before(end, t.rcv_nxt) && !after(segment.seq, t.rcv_nxt.wrapping_add(window));
        if !acceptable {
            if segment.has(RST) {
                return outcome;
            }
            // Its SYN again: the answer was lost.
            if segment.has(SYN) && t.phase == Phase::SynReceived && end == t.rcv_nxt {
                let _ = self.send_syn();
            } else if segment.len() > 0 || self.may_repeat() {
                self.send_ack();
            }
            return outcome;
        }
        if segment.has(RST) {
            // Only at exactly the next number, or it may be forged: ask
            // (RFC 5961).
            if segment.seq == t.rcv_nxt {
                let errno = match t.phase {
                    Phase::CloseWait => EPIPE,
                    _ => ECONNRESET,
                };
                self.finish(errno);
            } else {
                self.send_ack();
            }
            return outcome;
        }
        if segment.has(SYN) {
            let crossing = t.phase == Phase::SynReceived && end == t.rcv_nxt;
            if crossing && !segment.has(ACK) {
                let _ = self.send_syn();
                return outcome;
            }
            if !(crossing && segment.ack == t.max) {
                self.send_ack();
                return outcome;
            }
        }
        if !segment.has(ACK) {
            return outcome;
        }
        if after(segment.ack, t.max) {
            // For something never sent.
            if t.phase == Phase::SynReceived {
                outcome.reset = true;
            } else if self.may_repeat() {
                self.send_ack();
            }
            return outcome;
        }
        if t.phase == Phase::SynReceived {
            if !after(segment.ack, t.iss) {
                outcome.reset = true;
                return outcome;
            }
            self.established(segment);
            outcome.opened = true;
            if self.shutdown & SEND_SHUTDOWN != 0 {
                self.queue_fin();
            }
        }
        self.acknowledged(segment);
        // The FIN acknowledged?
        let t = self.tcb();
        if t.fin_queued && t.una == t.end() {
            match t.phase {
                Phase::FinWait1 => {
                    t.phase = Phase::FinWait2;
                    if t.orphan {
                        t.end_at = Some(now() + TIME_WAIT);
                    }
                    self.changed(true, true);
                }
                Phase::Closing => {
                    self.time_wait();
                    return outcome;
                }
                Phase::LastAck => {
                    self.finish(0);
                    return outcome;
                }
                _ => {}
            }
        }
        if segment.len() > segment.has(SYN) as u32 {
            let t = self.tcb();
            if t.receiving() {
                let new = after(segment.seq.wrapping_add(segment.data.len() as u32), t.rcv_nxt);
                if t.orphan && new {
                    // Data for a socket nobody has: they're told.
                    self.finish(0);
                    outcome.reset = true;
                    return outcome;
                }
                self.receive_data(segment);
            } else {
                self.send_ack(); // it's had everything already
            }
        }
        self.output(false);
        outcome
    }

    fn segment_syn_sent(&mut self, segment: &Segment) -> Outcome {
        let mut outcome = Outcome::default();
        let t = self.tcb();
        if segment.has(ACK) && segment.ack != t.nxt {
            outcome.reset = !segment.has(RST);
            return outcome;
        }
        if segment.has(RST) {
            if segment.has(ACK) {
                self.finish(ECONNREFUSED);
            }
            return outcome;
        }
        if !segment.has(SYN) {
            return outcome;
        }
        t.heard_syn(segment);
        t.heard_at = now();
        if segment.has(ACK) {
            self.established(segment);
            self.send_ack();
            self.output(false);
        } else {
            // Both ends opened at once (or it's its own peer).
            t.phase = Phase::SynReceived;
            let _ = self.send_syn();
        }
        outcome
    }

    fn segment_time_wait(&mut self, segment: &Segment) -> Outcome {
        let mut outcome = Outcome::default();
        let t = self.tcb();
        if segment.has(RST) {
            if segment.seq == t.rcv_nxt {
                self.finish(0);
            }
        } else if segment.has(SYN) && !segment.has(ACK) && after(segment.seq, t.rcv_nxt) {
            // A new connection between the same ports.
            self.finish(0);
            outcome.again = true;
        } else if segment.len() > 0 || segment.seq != t.rcv_nxt {
            t.end_at = Some(now() + TIME_WAIT);
            self.send_ack();
        }
        outcome
    }

    /// Whatever is due by now. True if there's something to tell waiters.
    fn timers(&mut self, now: u64) -> bool {
        let keepalive = self.keepalive();
        let due = |at: Option<u64>| at.is_some_and(|at| at <= now);
        let events = (self.events.input, self.events.output);
        let t = self.tcb();
        if due(t.end_at) {
            self.finish(0);
            return true;
        }
        if due(t.ack_at) {
            self.send_ack();
        }
        let t = self.tcb();
        if due(t.cork_at) {
            t.cork_at = None;
            self.output(true);
        }
        let t = self.tcb();
        let limit = match t.phase {
            Phase::SynSent => t.syn_retries,
            Phase::SynReceived => SYNACK_RETRIES,
            _ if t.orphan => ORPHAN_RETRIES,
            _ => RETRIES,
        };
        let too_long = t.user_timeout != 0 && now.saturating_sub(t.stalled_since) >= t.user_timeout as u64 * MS;
        if due(t.retransmit_at) {
            if t.retries >= limit || too_long {
                let errno = if t.soft_error != 0 { t.soft_error } else { ETIMEDOUT };
                self.finish(errno);
                return true;
            }
            t.retries += 1;
            t.rto = (t.rto * 2).min(RTO_MAX);
            t.retransmit_at = Some(now + t.rto);
            t.timed = None;
            if t.opening_phase() {
                let _ = self.send_syn();
            } else {
                // Start over from what's missing, slowly.
                let mss = t.segment_size();
                if t.retries == 1 {
                    t.ssthresh = (t.flight() / 2).max(2 * mss);
                }
                t.cwnd = mss;
                t.recover = None;
                t.duplicates = 0;
                t.nxt = t.una;
                self.retransmit();
            }
        }
        let t = self.tcb();
        if due(t.probe_at) {
            t.probe_at = None;
            if t.sending() && t.flight() == 0 && !t.send.is_empty() {
                if t.probe_backoff >= limit && now.saturating_sub(t.heard_at) > RTO_MAX || (t.orphan && t.probe_backoff >= limit) {
                    self.finish(ETIMEDOUT);
                    return true;
                }
                t.probe_backoff += 1;
                t.probe_at = Some(now + (t.rto << t.probe_backoff.min(10)).min(RTO_MAX));
                if t.window == 0 {
                    self.send_probe();
                } else {
                    self.output(true); // small, but it's all there's room for
                }
            }
        }
        let t = self.tcb();
        if keepalive && matches!(t.phase, Phase::Established | Phase::CloseWait | Phase::FinWait2) && t.una == t.max && t.send.is_empty() {
            let quiet = now.saturating_sub(t.heard_at);
            if quiet >= (t.keep_idle as u64 + t.keep_probes as u64 * t.keep_interval as u64) * SECOND {
                if t.keep_probes >= t.keep_count {
                    self.send_reset();
                    self.finish(ETIMEDOUT);
                    return true;
                }
                t.keep_probes += 1;
                self.send_probe();
            }
        }
        events != (self.events.input, self.events.output)
    }

    /// Give the connection up (`tcp_disconnect`): a reset if the peer
    /// needs to know. Returns what a listener had waiting, for `abandon`.
    fn abort(&mut self) -> Vec<Arc<Sock>> {
        let t = self.tcb();
        let phase = t.phase;
        let mut waiting = core::mem::take(&mut t.opening);
        waiting.extend(core::mem::take(&mut t.ready));
        let told = matches!(phase, Phase::Established | Phase::CloseWait | Phase::FinWait1 | Phase::FinWait2 | Phase::SynReceived)
            || (matches!(phase, Phase::Closing | Phase::LastAck) && t.nxt != t.end());
        if told {
            self.send_reset();
        }
        let errno = if told || phase == Phase::SynSent { ECONNRESET } else { 0 };
        self.finish(errno);
        waiting
    }
}

// ------------------------------------------------------------------
// Segments and timers, from the network thread.
// ------------------------------------------------------------------

/// Connections whose descriptors are all closed, until they're over.
static ORPHANS: Mutex<Vec<Arc<Sock>>> = Mutex::new(Vec::new());

fn parse(raw: &[u8]) -> Option<(u16, u16, Segment<'_>)> {
    let word = |at: usize| u32::from_be_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
    let half = |at: usize| u16::from_be_bytes([raw[at], raw[at + 1]]);
    if raw.len() < HEADER {
        return None;
    }
    let header = (raw[12] >> 4) as usize * 4;
    if header < HEADER || header > raw.len() {
        return None;
    }
    let (mut mss, mut scale) = (None, None);
    let mut options = &raw[HEADER..header];
    while let [kind, rest @ ..] = options {
        match kind {
            0 => break,
            1 => options = rest,
            _ => {
                let Some(&len) = rest.first() else { break };
                let len = len as usize;
                if len < 2 || len > options.len() {
                    break;
                }
                match (kind, len) {
                    (2, 4) => mss = Some(u16::from_be_bytes([options[2], options[3]]) as usize),
                    (3, 3) => scale = Some(options[2]),
                    _ => {}
                }
                options = &options[len..];
            }
        }
    }
    let segment = Segment { seq: word(4), ack: word(8), flags: raw[13], window: half(14), mss, scale, data: &raw[header..] };
    Some((half(0), half(2), segment))
}

/// The connection between these two ends, or else the listener for `dst`:
/// the one on that very address before one on 0.0.0.0, the latest bound,
/// or one of those sharing by SO_REUSEPORT.
fn lookup(src: (Ip, u16), dst: (Ip, u16), device: u32) -> Option<Arc<Sock>> {
    let mut listeners: Vec<(bool, u64, bool, Arc<Sock>)> = Vec::new();
    for sock in inet::all_sockets() {
        if sock.kind != Kind::Tcp {
            continue;
        }
        let state = sock.state.lock();
        let Some(tcb) = &state.tcp else { continue };
        if state.port != dst.1 || (state.device != 0 && state.device != device) {
            continue;
        }
        match tcb.phase {
            Phase::Closed => {}
            Phase::Listen => {
                if state.rcv_saddr == super::ANY || state.rcv_saddr == dst.0 {
                    let found = (state.rcv_saddr == dst.0, state.bound_at, state.reuse_port);
                    drop(state);
                    listeners.push((found.0, found.1, found.2, sock));
                }
            }
            _ if state.saddr == dst.0 && state.peer == Some(src) => {
                drop(state);
                return Some(sock);
            }
            _ => {}
        }
    }
    let best = listeners.iter().map(|&(exact, at, shares, _)| (exact, at, shares)).max()?;
    listeners.retain(|&(exact, at, shares, _)| if best.2 { shares && exact == best.0 } else { at == best.1 });
    listeners.sort_unstable_by_key(|&(_, at, _, _)| at);
    let index = (inet::flow_hash(src, dst) as u64 * listeners.len() as u64) >> 32;
    Some(listeners.swap_remove(index as usize).3)
}

/// A TCP segment for Velora, its IP header taken off (`tcp_v4_rcv`).
pub fn input(raw: &[u8], src: Ip, dst: Ip, device: u32) {
    if super::transport_checksum(super::PROTO_TCP, raw, src, dst) != 0 {
        return;
    }
    let Some((src_port, dst_port, segment)) = parse(raw) else { return };
    let (src, dst) = ((src, src_port), (dst, dst_port));
    // Twice at most: a SYN can end a TIME_WAIT and then open anew.
    for _ in 0..2 {
        let Some(sock) = lookup(src, dst, device) else { break };
        let (outcome, listening, changed) = {
            let mut state = sock.state.lock();
            let events = (state.events.input, state.events.output);
            let listening = state.tcb().phase == Phase::Listen;
            let outcome = if listening { Outcome::default() } else { state.segment(&segment) };
            (outcome, listening, events != (state.events.input, state.events.output))
        };
        if listening {
            if segment.has(RST) {
                return;
            }
            if segment.has(ACK) {
                break; // for no connection there is
            }
            if segment.has(SYN) && !segment.has(FIN) {
                open(&sock, &segment, src, dst);
            }
            return;
        }
        if outcome.opened {
            hand_over(&sock);
        }
        if changed {
            scheduler::wake(sock.channel());
        }
        if outcome.again {
            continue;
        }
        if outcome.reset {
            break;
        }
        return;
    }
    refuse(&segment, src, dst);
}

/// Answer a segment that belongs to nothing with a reset.
fn refuse(segment: &Segment, src: (Ip, u16), dst: (Ip, u16)) {
    if segment.has(RST) {
        return;
    }
    let path = Path { src: dst, dst: src, ttl: super::DEFAULT_TTL, tos: 0, df: true, device: 0 };
    let _ = if segment.has(ACK) {
        path.send(RST, segment.ack, 0, 0, &[], &[])
    } else {
        path.send(RST | ACK, 0, segment.seq.wrapping_add(segment.len()), 0, &[], &[])
    };
}

/// A SYN for a listener: a new socket answers it, with the listener's
/// options. Dropped if as many as the backlog allows are waiting (the
/// peer tries again).
fn open(listener: &Arc<Sock>, segment: &Segment, src: (Ip, u16), dst: (Ip, u16)) {
    let bound_to = listener.state.lock().device;
    let Ok(route) = super::route(src.0, dst.0, bound_to) else { return };
    let child = Arc::new(Sock::new(Kind::Tcp, super::PROTO_TCP as u16));
    {
        let mut child_state = child.state.lock();
        let mut state = listener.state.lock();
        // Two locks, but nobody else can have the new one's.
        child_state.inherit(&state);
        let t = state.tcb();
        if t.phase != Phase::Listen || t.ready.len() + t.opening.len() > t.backlog {
            return;
        }
        let mut new = t.with_options();
        new.phase = Phase::SynReceived;
        new.connect = Connect::Done;
        new.parent = Some(Arc::downgrade(listener));
        new.start(route.mtu);
        new.heard_syn(segment);
        t.opening.push(child.clone());
        child_state.tcp = Some(new);
        child_state.saddr = dst.0;
        child_state.rcv_saddr = dst.0;
        child_state.port = dst.1;
        child_state.peer = Some(src);
    }
    inet::register(&child);
    let _ = child.state.lock().send_syn();
}

/// A listener's connection is open: it's `accept`'s now. If the listener
/// has gone, so does it. (A socket with no listener is let be.)
fn hand_over(sock: &Arc<Sock>) {
    let Some(parent) = sock.state.lock().tcb().parent.take() else { return };
    if let Some(listener) = parent.upgrade() {
        let taken = {
            let mut state = listener.state.lock();
            let t = state.tcb();
            match t.opening.iter().position(|child| Arc::ptr_eq(child, sock)) {
                Some(at) => {
                    let child = t.opening.remove(at);
                    t.ready.push_back(child);
                    state.changed(true, false);
                    true
                }
                None => false,
            }
        };
        if taken {
            scheduler::wake(listener.channel());
            return;
        }
    }
    abandon(Vec::from([sock.clone()]));
}

/// Reset connections nobody will accept.
fn abandon(waiting: Vec<Arc<Sock>>) {
    for sock in waiting {
        let mut state = sock.state.lock();
        if state.tcb().phase != Phase::Closed {
            state.abort();
        }
    }
}

/// Every connection's timers; and forget the ones that are over.
pub fn timers() {
    let now = now();
    for sock in inet::all_sockets() {
        if sock.kind != Kind::Tcp {
            continue;
        }
        let (changed, failed) = {
            let mut state = sock.state.lock();
            let opening = state.tcb().phase == Phase::SynReceived;
            let changed = !matches!(state.tcb().phase, Phase::Closed | Phase::Listen) && state.timers(now);
            let t = state.tcb();
            (changed, if opening && t.phase == Phase::Closed { t.parent.take() } else { None })
        };
        if changed {
            scheduler::wake(sock.channel());
        }
        if let Some(listener) = failed.and_then(|parent| parent.upgrade()) {
            listener.state.lock().tcb().opening.retain(|child| !Arc::ptr_eq(child, &sock));
        }
    }
    // Taken out first, so none is freed (or locked) under the list's lock.
    let orphans = core::mem::take(&mut *ORPHANS.lock());
    if orphans.is_empty() {
        return;
    }
    let waiting = orphans.iter().filter(|sock| sock.state.lock().tcb().phase == Phase::TimeWait).count();
    let mut excess = waiting.saturating_sub(TIME_WAIT_MAX);
    let mut kept: Vec<Arc<Sock>> = Vec::with_capacity(orphans.len());
    for sock in orphans {
        let phase = sock.state.lock().tcb().phase;
        if phase == Phase::TimeWait && excess > 0 {
            excess -= 1;
        } else if phase != Phase::Closed {
            kept.push(sock);
        }
    }
    let mut list = ORPHANS.lock();
    kept.append(&mut list);
    *list = kept;
}

/// An ICMP error about a segment sent from `src` to `dst` with sequence
/// number `seq`, as `tcp_v4_err`: it ends a connection being opened, and
/// is remembered in case one that's open times out. `mtu` is what a
/// router said fits (0: nothing).
pub fn error(errno: i64, src: (Ip, u16), dst: (Ip, u16), device: u32, seq: u32, mtu: usize) {
    let Some(sock) = lookup(dst, src, device) else { return };
    {
        let mut state = sock.state.lock();
        let receive_errors = state.receive_errors;
        let t = state.tcb();
        if matches!(t.phase, Phase::Closed | Phase::Listen | Phase::TimeWait) || before(seq, t.una) || after(seq, t.max) {
            return;
        }
        if mtu != 0 {
            let mss = mtu.max(576) - HEADERS;
            // Only about something still under way: a late one is nothing.
            if mss < t.mss && !t.opening_phase() && before(seq, t.max) {
                t.mss = mss;
                t.nxt = t.una;
                state.retransmit();
            }
            return;
        }
        if t.opening_phase() {
            state.finish(errno);
        } else if receive_errors {
            state.error = errno;
            state.changed(true, true);
        } else {
            t.soft_error = errno;
            return;
        }
    }
    scheduler::wake(sock.channel());
}

// ------------------------------------------------------------------
// The syscalls.
// ------------------------------------------------------------------

/// listen: on an unbound socket, at a port of its own choosing. Listening
/// already, only the backlog changes. EADDRINUSE if another socket got to
/// listen on the port first.
pub(super) fn listen(held: &Held, backlog: u64) -> Result<i64, i64> {
    let backlog = (backlog as u32).min(4096) as usize;
    with_kernel_page_table(|| {
        let sock = held.sock();
        let (port, ip, saddr) = {
            let mut state = sock.state.lock();
            let found = (state.port, state.rcv_saddr, state.saddr);
            let t = state.tcb();
            match t.phase {
                Phase::Listen => {
                    t.backlog = backlog;
                    return Ok(0);
                }
                Phase::Closed if t.connect == Connect::Not => {}
                _ => return Err(EINVAL),
            }
            found
        };
        inet::take_port(sock, ip, saddr, port)?;
        let mut state = sock.state.lock();
        state.shutdown = 0;
        let t = state.tcb();
        t.phase = Phase::Listen;
        t.backlog = backlog;
        Ok(0)
    })
}

/// accept: the next connection waiting. EINVAL if it isn't listening, or
/// stops while this waits.
pub(super) fn accept(held: &Held, fd: u64, flags: u64) -> Result<(u64, (Ip, u16)), i64> {
    if held.with(|state| state.tcb().phase != Phase::Listen) {
        return Err(EINVAL);
    }
    let timeout = held.with(|state| state.receive_timeout);
    let child = held.wait(nonblocking(fd), timeout, || {
        held.with(|state| {
            let t = state.tcb();
            if t.phase != Phase::Listen {
                return Some(Err(EINVAL));
            }
            t.ready.pop_front().map(Ok)
        })
    })?;
    with_kernel_page_table(|| {
        let peer = child.state.lock().peer.unwrap_or((super::ANY, 0));
        let handle = crate::file::inet_socket(child, flags);
        // If there's no descriptor for it, it's closed, as on Linux.
        let fd = scheduler::fd_install(handle, flags & crate::file::O_CLOEXEC != 0, 0).ok_or(EMFILE)?;
        Ok((fd, peer))
    })
}

/// connect, as `__inet_stream_connect` and `tcp_v4_connect`.
pub(super) fn connect(held: &Held, fd: u64, dest: impl FnOnce() -> Result<(Ip, u16), i64>) -> Result<i64, i64> {
    let nonblock = nonblocking(fd);
    let (stage, phase) = held.with(|state| (state.tcb().connect, state.tcb().phase));
    let mut errno = EALREADY;
    match stage {
        Connect::Done => return Err(EISCONN),
        Connect::Under => {}
        Connect::Not => {
            if phase != Phase::Closed {
                return Err(EISCONN);
            }
            let (ip, port) = dest()?;
            with_kernel_page_table(|| begin(held.sock(), ip, port))?;
            errno = EINPROGRESS;
        }
    }
    let timeout = held.with(|state| state.send_timeout);
    // Even if the answer's here already (the network thread may have run
    // since): on Linux the socket is locked until this returns.
    if errno == EINPROGRESS && (nonblock || timeout == Some(0)) {
        return Err(EINPROGRESS);
    }
    let done = held.wait(nonblock, timeout, || held.with(|state| (!state.tcb().opening_phase()).then_some(Ok(()))));
    match done {
        Ok(()) => {}
        Err(EAGAIN) => return Err(errno),
        Err(other) => return Err(other),
    }
    held.with(|state| {
        if state.tcb().phase != Phase::Closed {
            state.tcb().connect = Connect::Done;
            return Ok(0);
        }
        // It failed: why, once, and the socket can be used again.
        let errno = core::mem::take(&mut state.error);
        reset_socket(state);
        Err(if errno != 0 { errno } else { ECONNABORTED })
    })
}

/// Back to a socket that isn't connected, keeping its options.
fn reset_socket(state: &mut State) {
    let fresh = state.tcb().with_options();
    state.tcp = Some(fresh);
    state.shutdown = 0;
    state.disconnect();
}

/// Choose the addresses and the port, and send the SYN.
fn begin(sock: &Arc<Sock>, ip: Ip, port: u16) -> Result<(), i64> {
    let (source, device) = {
        let state = sock.state.lock();
        (state.saddr, state.device)
    };
    let route = super::route(ip, source, device)?;
    if route.broadcast || super::is_multicast(route.dst) {
        return Err(ENETUNREACH);
    }
    let source = if source != super::ANY { source } else { route.src };
    let bound = sock.state.lock().port;
    if bound == 0 {
        inet::take_port(sock, source, source, 0).map_err(|_| EADDRNOTAVAIL)?;
    }
    let peer = (route.dst, port);
    let own_port = sock.state.lock().port;
    let taken = inet::all_sockets().iter().any(|other| {
        !Arc::ptr_eq(other, sock) && other.kind == Kind::Tcp && {
            let mut state = other.state.lock();
            state.port == own_port && state.saddr == source && state.peer == Some(peer) && state.tcb().phase != Phase::Closed
        }
    });
    let mut state = sock.state.lock();
    if taken {
        return Err(EADDRNOTAVAIL);
    }
    state.saddr = source;
    state.rcv_saddr = source;
    state.peer = Some(peer);
    state.error = 0;
    let t = state.tcb();
    t.phase = Phase::SynSent;
    t.connect = Connect::Under;
    t.start(route.mtu);
    if let Err(errno) = state.send_syn() {
        reset_socket(&mut state);
        return Err(errno);
    }
    Ok(())
}

/// connect to AF_UNSPEC.
pub(super) fn disconnect(held: &Held) {
    with_kernel_page_table(|| {
        let waiting = {
            let mut state = held.sock().state.lock();
            let waiting = state.abort();
            reset_socket(&mut state);
            waiting
        };
        abandon(waiting);
        scheduler::wake(held.sock().channel());
    });
}

/// shutdown, as `inet_shutdown`: a listener stops listening, a connection
/// being opened is given up, and the sending side ends with a FIN.
pub(super) fn shutdown(held: &Held, flags: u8) -> Result<i64, i64> {
    let done = with_kernel_page_table(|| {
        let mut waiting = Vec::new();
        let done = {
            let mut state = held.sock().state.lock();
            match state.tcb().phase {
                Phase::Listen => {
                    if flags & RCV_SHUTDOWN != 0 {
                        waiting = state.abort();
                        reset_socket(&mut state);
                    }
                    Ok(0)
                }
                Phase::SynSent => {
                    state.abort();
                    let errno = state.error;
                    reset_socket(&mut state);
                    state.error = errno;
                    Ok(0)
                }
                phase => {
                    state.shutdown |= flags;
                    if flags & SEND_SHUTDOWN != 0 && matches!(phase, Phase::Established | Phase::CloseWait) {
                        state.queue_fin();
                    }
                    state.changed(true, true);
                    if matches!(phase, Phase::Closed | Phase::TimeWait) { Err(ENOTCONN) } else { Ok(0) }
                }
            }
        };
        abandon(waiting);
        done
    });
    held.wake();
    done
}

/// The last descriptor is closed (`tcp_close`), under the kernel's page
/// table. With data unread, or SO_LINGER of 0, the peer gets a reset;
/// otherwise what's left is sent, then a FIN, with nobody waiting.
pub fn close(sock: &Arc<Sock>) {
    let (waiting, over) = {
        let mut state = sock.state.lock();
        let t = state.tcb();
        t.orphan = true;
        let abrupt = !t.receive.is_empty() || t.linger == Some(0);
        let mut waiting = Vec::new();
        match t.phase {
            Phase::Closed | Phase::TimeWait => {}
            Phase::Listen | Phase::SynSent => waiting = state.abort(),
            _ if abrupt => {
                state.abort();
            }
            _ => {
                if t.phase == Phase::FinWait2 {
                    t.end_at = Some(now() + TIME_WAIT);
                }
                state.queue_fin();
            }
        }
        state.shutdown = SHUTDOWN_MASK;
        let t = state.tcb();
        t.receive = VecDeque::new();
        t.charge();
        (waiting, t.phase == Phase::Closed)
    };
    abandon(waiting);
    if !over {
        ORPHANS.lock().push(sock.clone());
    }
}

/// Why nothing can be sent: the connection's error, told once, or EPIPE.
fn send_failure(state: &mut State) -> i64 {
    match core::mem::take(&mut state.error) {
        0 => EPIPE,
        errno => errno,
    }
}

fn can_send(state: &mut State) -> bool {
    state.error == 0 && state.shutdown & SEND_SHUTDOWN == 0 && matches!(state.tcb().phase, Phase::Established | Phase::CloseWait)
}

/// tcp_sendmsg. The address is ignored.
pub(super) fn send(held: &Held, fd: u64, buffers: Buffers, flags: u64, dest: Result<Dest, i64>) -> Result<i64, i64> {
    dest?;
    match send_all(held, fd, buffers, flags) {
        Err(EPIPE) => {
            if flags & MSG_NOSIGNAL == 0 {
                crate::socket::raise_sigpipe();
            }
            Err(EPIPE)
        }
        other => other,
    }
}

fn send_all(held: &Held, fd: u64, buffers: Buffers, flags: u64) -> Result<i64, i64> {
    let total = buffers.total()?;
    let nonblock = flags & MSG_DONTWAIT != 0 || nonblocking(fd);
    let timeout = held.with(|state| state.send_timeout);
    let mut sent = 0;
    loop {
        // Connected, and with room.
        let room = held.wait(nonblock, timeout, || {
            held.with(|state| {
                if state.tcb().opening_phase() {
                    return None;
                }
                if !can_send(state) {
                    return Some(Err(send_failure(state)));
                }
                let t = state.tcb();
                let room = t.room();
                t.wants_room |= room == 0;
                (room > 0 || sent == total).then_some(Ok(room))
            })
        });
        let room = match room {
            Ok(_) if sent == total => return Ok(sent as i64),
            Ok(room) => room,
            Err(_) if sent > 0 => return Ok(sent as i64),
            Err(errno) => return Err(errno),
        };
        let data = match buffers.gather(sent, room.min(CHUNK).min(total - sent)) {
            Ok(data) => data,
            Err(_) if sent > 0 => return Ok(sent as i64),
            Err(errno) => return Err(errno),
        };
        let more = flags & MSG_MORE != 0;
        let count = with_kernel_page_table(|| {
            let mut state = held.sock().state.lock();
            put(&mut state, &data, more || sent + data.len() < total);
            let count = data.len();
            drop(state);
            drop(data);
            count
        });
        sent += count;
        if sent == total {
            return Ok(sent as i64);
        }
    }
}

/// Add `data` to what's to be sent, and send what may go; `more`: a last
/// small piece can wait. (If the connection ended meanwhile, the next
/// call tells.)
fn put(state: &mut State, data: &[u8], more: bool) {
    if !can_send(state) {
        return;
    }
    let t = state.tcb();
    t.send.extend(data);
    t.charge();
    // Edge-triggered epoll hears of room after it's been used up.
    t.wants_room |= !t.writable();
    t.more = more;
    state.output(false);
}

/// Data from the kernel (sendfile), under its page table: how much was
/// taken, or `None` if there's no room now.
pub fn write(sock: &Sock, data: &[u8]) -> Result<Option<usize>, i64> {
    let mut state = sock.state.lock();
    if state.tcb().opening_phase() {
        return Ok(None);
    }
    if !can_send(&mut state) {
        return Err(send_failure(&mut state));
    }
    let t = state.tcb();
    let count = t.room().min(data.len());
    t.wants_room |= count < data.len();
    if count == 0 && !data.is_empty() {
        return Ok(None);
    }
    put(&mut state, &data[..count], false);
    Ok(Some(count))
}

enum Step {
    Data(Vec<u8>),
    Stop,
}

/// tcp_recvmsg: what's there, waiting for the first byte, or with
/// MSG_WAITALL for all of it. MSG_TRUNC throws the bytes away.
pub(super) fn receive(held: &Held, fd: u64, buffers: Buffers, flags: u64) -> Result<Received, i64> {
    if flags & MSG_ERRQUEUE != 0 {
        return Err(EAGAIN);
    }
    let total = buffers.total()?;
    let nonblock = flags & MSG_DONTWAIT != 0 || nonblocking(fd);
    let (listening, timeout, least) = held.with(|state| (state.tcb().phase == Phase::Listen, state.receive_timeout, state.receive_least()));
    if listening {
        return Err(ENOTCONN);
    }
    if flags & MSG_OOB != 0 {
        return Err(EINVAL); // there's never any
    }
    let peek = flags & MSG_PEEK != 0;
    let target = if flags & MSG_WAITALL != 0 { total } else { total.min(least) }.max(1);
    let mut copied = 0;
    let finish = |copied: usize| Ok(Received { count: copied, flags: 0, from: None });
    loop {
        let step = held.wait(nonblock, timeout, || {
            held.with(|state| {
                let (error, shut) = (state.error, state.shutdown & RCV_SHUTDOWN != 0);
                let t = state.tcb();
                let at = if peek { copied } else { 0 };
                let there = t.receive.len().saturating_sub(at);
                if there > 0 {
                    let len = there.min(CHUNK).min(total - copied);
                    let mut data = Vec::with_capacity(len);
                    copy_range(&t.receive, at, len, &mut data);
                    if !peek {
                        t.receive.drain(..len);
                        if t.receive.is_empty() && t.receive.capacity() > CHUNK {
                            t.receive = VecDeque::new();
                            t.charge();
                        }
                    }
                    return Some(Ok(Step::Data(data)));
                }
                let (ended, closed) = (t.ended, t.phase == Phase::Closed);
                if copied > 0 {
                    return (copied >= target || error != 0 || shut || closed).then_some(Ok(Step::Stop));
                }
                if ended {
                    return Some(Ok(Step::Stop));
                }
                if error != 0 {
                    return Some(Err(core::mem::take(&mut state.error)));
                }
                if shut {
                    return Some(Ok(Step::Stop));
                }
                closed.then_some(Err(ENOTCONN))
            })
        });
        let data = match step {
            Ok(Step::Data(data)) => data,
            Ok(Step::Stop) => return finish(copied),
            Err(_) if copied > 0 => return finish(copied),
            Err(errno) => return Err(errno),
        };
        let len = with_kernel_page_table(|| data.len());
        if flags & MSG_TRUNC == 0 {
            if !buffers.writable(copied, len) {
                // Put it back: nothing's lost to a bad pointer.
                with_kernel_page_table(|| {
                    if !peek {
                        let mut state = held.sock().state.lock();
                        let t = state.tcb();
                        for &byte in data.iter().rev() {
                            t.receive.push_front(byte);
                        }
                    }
                    drop(data);
                });
                return if copied > 0 { finish(copied) } else { Err(EFAULT) };
            }
            buffers.scatter(copied, &data);
        }
        with_kernel_page_table(|| drop(data));
        copied += len;
        if !peek {
            held.with(|state| {
                // The peer hears of the room this made, if it's enough.
                let t = state.tcb();
                let offered = if after(t.offered, t.rcv_nxt) { t.offered.wrapping_sub(t.rcv_nxt) } else { 0 };
                if t.receiving() && t.free() >= offered.saturating_add(t.window_step()) {
                    state.send_ack();
                }
            });
        }
        if copied >= total {
            return finish(copied);
        }
    }
}

// ------------------------------------------------------------------
// Options, poll.
// ------------------------------------------------------------------

/// getsockopt at level IPPROTO_TCP: `room` is how much the program has
/// space for.
pub(super) fn getsockopt(held: &Held, name: u64, value: u64, len_ptr: u64, room: usize) -> Result<i64, i64> {
    let mut out = [0u8; 104];
    let size = held.with(|state| {
        let t = state.tcb();
        let int = match name {
            TCP_NODELAY => t.nodelay as u32,
            TCP_MAXSEG => match t.phase {
                Phase::Closed | Phase::Listen => if t.user_mss != 0 { t.user_mss as u32 } else { MSS_DEFAULT as u32 },
                _ => t.segment_size() as u32,
            },
            TCP_CORK => t.cork as u32,
            TCP_KEEPIDLE => t.keep_idle,
            TCP_KEEPINTVL => t.keep_interval,
            TCP_KEEPCNT => t.keep_count,
            TCP_SYNCNT => t.syn_retries,
            TCP_DEFER_ACCEPT => t.defer_accept as u32,
            TCP_QUICKACK => (t.quick > 0) as u32,
            TCP_USER_TIMEOUT => t.user_timeout,
            TCP_CONGESTION => {
                out[..4].copy_from_slice(b"reno");
                return Ok(16);
            }
            TCP_INFO => {
                info(t, &mut out);
                return Ok(out.len());
            }
            _ => return Err(ENOPROTOOPT),
        };
        out[..4].copy_from_slice(&int.to_le_bytes());
        Ok(4)
    })?;
    let count = size.min(room);
    if count > 0 {
        if !user_range_ok(value, count, true) {
            return Err(EFAULT);
        }
        copy_to_user(value, &out[..count]);
    }
    copy_to_user(len_ptr, &(count as u32).to_le_bytes());
    Ok(0)
}

/// `struct tcp_info`, as far as tcpi_total_retrans.
fn info(t: &Tcb, out: &mut [u8; 104]) {
    // One in TIME_WAIT is closed as far as its socket's concerned.
    out[0] = if t.phase == Phase::TimeWait { Phase::Closed } else { t.phase } as u8;
    out[1] = if t.recover.is_some() { 3 } else if t.retries > 0 { 4 } else { 0 };
    out[2] = t.retries as u8;
    out[3] = t.probe_backoff as u8;
    out[5] = if t.scale != 0 { 4 } else { 0 };
    out[6] = t.window_shift | t.scale << 4;
    let mss = t.segment_size();
    let since = (now().saturating_sub(t.heard_at) / MS) as u32;
    let fields = [
        (8, (t.rto / 1000) as u32),
        (12, (DELAYED_ACK / 1000) as u32),
        (16, mss as u32),
        (20, t.largest.max(MSS_DEFAULT) as u32),
        (24, t.max.wrapping_sub(t.una).div_ceil(mss as u32)),
        (52, since),
        (56, since),
        (60, (t.mss + HEADERS) as u32),
        (68, (t.srtt / 1000) as u32),
        (72, (t.rttvar / 1000) as u32),
        (76, if t.ssthresh == usize::MAX { 0x7FFF_FFFF } else { (t.ssthresh / mss) as u32 }),
        (80, (t.cwnd / mss) as u32),
        (84, t.own_mss as u32),
        (88, 3),
        (96, t.receive_capacity as u32),
        (100, t.retransmitted),
    ];
    for (at, field) in fields {
        out[at..at + 4].copy_from_slice(&field.to_le_bytes());
    }
}

/// setsockopt at level IPPROTO_TCP, as `do_tcp_setsockopt`.
pub(super) fn setsockopt(held: &Held, name: u64, value: u64, len: usize) -> Result<i64, i64> {
    if name == TCP_CONGESTION {
        let mut raw = [0u8; 16];
        let count = len.min(15);
        if count == 0 {
            return Err(EINVAL);
        }
        if !user_range_ok(value, count, false) {
            return Err(EFAULT);
        }
        copy_from_user(value, &mut raw[..count]);
        let name = raw.split(|&b| b == 0).next().unwrap_or(&[]);
        return if name == b"reno" { Ok(0) } else { Err(2) }; // ENOENT
    }
    if len < 4 {
        return Err(EINVAL);
    }
    if !user_range_ok(value, 4, false) {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 4];
    copy_from_user(value, &mut raw);
    let int = i32::from_le_bytes(raw);
    let within = |low: i32, high: i32| if (low..=high).contains(&int) { Ok(int as u32) } else { Err(EINVAL) };
    held.with(|state| {
        let t = state.tcb();
        match name {
            TCP_NODELAY => {
                t.nodelay = int != 0;
                state.output(false);
            }
            TCP_CORK => {
                t.cork = int != 0;
                if int == 0 {
                    t.more = false;
                    state.output(false);
                }
            }
            TCP_MAXSEG => t.user_mss = if int == 0 { 0 } else { within(MSS_MIN as i32, 32767)? as usize },
            TCP_KEEPIDLE => t.keep_idle = within(1, 32767)?,
            TCP_KEEPINTVL => t.keep_interval = within(1, 32767)?,
            TCP_KEEPCNT => t.keep_count = within(1, 127)?,
            TCP_SYNCNT => t.syn_retries = within(1, 127)?,
            TCP_USER_TIMEOUT => t.user_timeout = within(0, i32::MAX)?,
            TCP_DEFER_ACCEPT => t.defer_accept = int.max(0),
            TCP_QUICKACK => {
                t.quick = if int != 0 { QUICK_ACKS } else { 0 };
                if int != 0 && t.ack_at.is_some() {
                    state.send_ack();
                }
            }
            _ => return Err(ENOPROTOOPT),
        }
        Ok(0)
    })
}

/// As `tcp_poll`.
pub(super) fn poll_status(state: &mut State) -> PollStatus {
    let mut status = PollStatus { events: state.events, ..PollStatus::default() };
    let (error, shutdown, least) = (state.error != 0, state.shutdown, state.receive_least());
    let t = state.tcb();
    if t.phase == Phase::Listen {
        status.readable = !t.ready.is_empty();
        return status;
    }
    status.error = error;
    status.hung_up = shutdown == SHUTDOWN_MASK || t.phase == Phase::Closed;
    status.read_hung_up = shutdown & RCV_SHUTDOWN != 0;
    let open = !t.opening_phase();
    status.readable = status.read_hung_up || (open && t.receive.len() >= least);
    status.writable = open && (shutdown & SEND_SHUTDOWN != 0 || t.writable());
    t.wants_room |= !status.writable;
    status
}

/// FIONREAD, EINVAL for a listener; and SIOCOUTQ, what's been written and
/// not acknowledged.
pub(super) fn bytes_ready(state: &mut State) -> Result<usize, i64> {
    let t = state.tcb();
    if t.phase == Phase::Listen { Err(EINVAL) } else { Ok(t.receive.len()) }
}

pub(super) fn bytes_unsent(state: &mut State) -> Result<usize, i64> {
    let t = state.tcb();
    match t.phase {
        Phase::Listen => Err(EINVAL),
        Phase::SynSent | Phase::SynReceived | Phase::Closed | Phase::TimeWait => Ok(0),
        _ => Ok(t.end().wrapping_sub(t.una) as usize),
    }
}

/// What /proc/net/tcp says of one: its phase, what's sent and not
/// acknowledged, and what's not read yet (for a listener, how many wait for
/// `accept`). None for one that's closed.
pub(super) fn proc_state(state: &mut State) -> Option<(Phase, usize, usize)> {
    let phase = state.tcb().phase;
    match phase {
        Phase::Closed => None,
        Phase::Listen => Some((phase, 0, state.tcb().ready.len())),
        _ => Some((phase, bytes_unsent(state).unwrap_or(0), bytes_ready(state).unwrap_or(0))),
    }
}
