// The network card, whichever kind the machine has: a virtual machine's
// virtio-net, or one of Intel's or Realtek's (some of which virtual machines
// imitate too). The rest of the network code only sees this.

use super::e1000::{self, E1000};
use super::rtl8168::{self, Realtek};
use super::virtio_net::{self, VirtioNet};
use crate::pci;
use alloc::vec::Vec;

/// A cable's state: whether there's a link, its speed in Mb/s, and whether
/// both ends can send at once.
#[derive(Clone, Copy, PartialEq)]
pub struct Link {
    pub up: bool,
    pub speed: u32,
    pub full: bool,
}

impl Link {
    pub const DOWN: Link = Link { up: false, speed: 0, full: false };

    /// Take note of the link as it is `now`, and say so if it has changed.
    /// Whether it came up, or changed its speed.
    pub fn watch(&mut self, now: Link) -> bool {
        if now == *self || !now.up && !self.up {
            return false;
        }
        *self = now;
        if now.up {
            crate::serial_println!("[net]   the link is up: {} Mb/s, {} duplex", now.speed, if now.full { "full" } else { "half" });
        } else {
            crate::serial_println!("[net]   the link is down");
        }
        now.up
    }
}

pub enum Card {
    Virtio(VirtioNet),
    Intel(E1000),
    Realtek(Realtek),
}

/// `$body` with `$card` as whichever it is.
macro_rules! either {
    ($self:expr, $card:ident => $body:expr) => {
        match $self {
            Card::Virtio($card) => $body,
            Card::Intel($card) => $body,
            Card::Realtek($card) => $body,
        }
    };
}

impl Card {
    /// The first card there's a driver for, started.
    pub fn probe(devices: &[pci::Device]) -> Option<Card> {
        VirtioNet::probe(devices).map(Card::Virtio).or_else(|| E1000::probe(devices).map(Card::Intel)).or_else(|| Realtek::probe(devices).map(Card::Realtek))
    }

    pub fn name(&self) -> &'static str {
        match self {
            Card::Virtio(_) => "virtio-net",
            Card::Intel(card) => card.model,
            Card::Realtek(card) => card.model,
        }
    }

    pub fn mac(&self) -> [u8; 6] {
        either!(self, card => card.mac)
    }
    pub fn irq_line(&self) -> u8 {
        either!(self, card => card.irq_line())
    }
    pub fn link_up(&self) -> bool {
        either!(self, card => card.link_up())
    }
    pub fn send(&mut self, frame: &[u8]) -> bool {
        either!(self, card => card.send(frame))
    }
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        either!(self, card => card.receive())
    }
}

/// From the interrupt handler for line `irq`: whether it was the card's.
pub fn interrupt(irq: u8) -> bool {
    virtio_net::interrupt(irq) || e1000::interrupt(irq) || rtl8168::interrupt(irq)
}
